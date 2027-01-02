//! Embedded and external subtitles: WebVTT conversion, bitmap track copies, downloads and lists.

use super::{
    Access, Q, S, access, attachment, base_name, child_urls, file_id, playlist, retry, run_bounded,
    run_capture, stream_body, text,
};
use crate::lock::Locked;
use crate::runtime::{Runtime, Session};
use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use fliks_engine_core::api::{JobKind, JobRequest, MediaInfo, MediaRef, ResolvePurpose};
use fliks_engine_core::hls::{SegUrl, subtitle_playlist, vod_playlist};
use fliks_engine_core::mp4::{cue_offset_seconds, input_seek_seconds};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Length of an embedded track's HLS segments, each readable without the whole file.
const WINDOW_SECONDS: f64 = 60.0;
/// Past this a window's read is too slow to answer in place (a file without an index).
const WINDOW_LIMIT: Duration = Duration::from_secs(20);
const HOLD_POLL: Duration = Duration::from_millis(500);
const BUSY_RETRY_S: u32 = 2;

/// `X-TIMESTAMP-MAP` after the `WEBVTT` line. [ts:modules/streaming/streaming.controller.ts:119-130]
pub fn with_timestamp_map(vtt: &str, offset: f64) -> String {
    let mpegts = (offset.max(0.0) * 90000.0).round() as u64;
    let ms = ((-offset).max(0.0) * 1000.0).round() as u64;
    let local = format!(
        "{:02}:{:02}:{:02}.{:03}",
        (ms / 3_600_000) % 24,
        (ms / 60_000) % 60,
        (ms / 1000) % 60,
        ms % 1000
    );
    let map = format!("X-TIMESTAMP-MAP=MPEGTS:{mpegts},LOCAL:{local}");
    match vtt.find('\n') {
        Some(i) if vtt.starts_with("WEBVTT") => format!("{}\n{map}\n{}", &vtt[..i], &vtt[i + 1..]),
        _ => vtt.to_string(),
    }
}

fn normalize_vtt(s: &str) -> String {
    s.trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

/// The request's session, else the latest of (file, owner).
fn session_of(rt: &Runtime, id: u32, a: &Access) -> Option<Arc<Session>> {
    a.session
        .clone()
        .or_else(|| rt.current_session(a.resolved.owner.as_deref(), id))
}

/// Cue offset of [`session_of`] on the served timeline, else 0.
fn cue_offset(rt: &Runtime, id: u32, a: &Access) -> f64 {
    session_of(rt, id, a).map_or(0.0, |s| cue_offset_seconds(&s.plan.timeline))
}

fn vtt_response(body: String, download: Option<String>) -> Response {
    let mut res = Response::builder().header(header::CONTENT_TYPE, "text/vtt; charset=utf-8");
    if let Some(name) = download {
        res = res.header(header::CONTENT_DISPOSITION, attachment(&name));
    }
    res.body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// When the asker began: its session's opening, else now. A failed extraction is tried again only
/// for one that began after it, so once per playback.
fn since(session: Option<&Session>) -> i64 {
    session.map_or_else(crate::runtime::now_ms, |s| s.opened_at_ms)
}

/// Whether the extraction of a track failed after `since`.
fn extract_failed(rt: &Runtime, id: u32, idx: u32, since: i64) -> bool {
    let failed = rt.extracts_failed.locked();
    failed.get(&(id, idx)).is_some_and(|at| since <= *at)
}

/// The file of a subtitle request: its id, its host path, the session asking.
struct Source<'a> {
    id: u32,
    path: &'a str,
    session: Option<&'a Session>,
}

/// The whole track is not there yet and playback has the disk: ask again.
struct Busy;

/// Queues the file's `SubtitleExtract` job, or joins it: a background job, held by playback.
/// `None` when `idx` is not a convertible text track.
async fn extract_job(rt: &Arc<Runtime>, src: &Source<'_>, idx: u32) -> Option<String> {
    use fliks_engine_core::jobs::subtitles::{list_args, listed_info, text_stream_indices};
    let has = |info: &MediaInfo| text_stream_indices(info).contains(&idx);
    let info = match src.session.map(|s| &s.req.decide.info).filter(|i| has(i)) {
        Some(i) => i.clone(),
        None => {
            let media = rt.map_media_path(src.path);
            let limit = Duration::from_secs(30);
            let listing = run_capture(rt, &list_args(&media), limit, &rt.ffprobe).await?;
            Some(listed_info(&String::from_utf8_lossy(&listing))).filter(has)?
        }
    };
    let job = JobRequest {
        kind: JobKind::SubtitleExtract { info },
        media: MediaRef {
            media_file_id: src.id,
            path: src.path.into(),
        },
        priority: None,
        force: false,
    };
    crate::jobs::submit(rt, job)
        .inspect_err(|e| tracing::warn!(file = src.id, "subtitle extraction: {e}"))
        .ok()
}

/// An embedded text track as WebVTT, from the cache or once its job ends.
async fn embedded_text(
    rt: &Arc<Runtime>,
    src: &Source<'_>,
    idx: u32,
) -> Result<Option<String>, Busy> {
    let cached = crate::jobs::subtitles::vtt_path(&rt.cache.subtitles_dir(src.id), idx);
    if let Ok(t) = tokio::fs::read_to_string(&cached).await {
        return Ok(Some(t));
    }
    if extract_failed(rt, src.id, idx, since(src.session)) {
        return Ok(None);
    }
    let mut events = rt.events.subscribe();
    let Some(job) = extract_job(rt, src, idx).await else {
        return Ok(None);
    };
    let done = rt.job_result(&mut events, &job);
    tokio::pin!(done);
    loop {
        if rt.slots.held() {
            return Err(Busy);
        }
        tokio::select! {
            _ = &mut done => break,
            _ = tokio::time::sleep(HOLD_POLL) => {}
        }
    }
    Ok(tokio::fs::read_to_string(cached).await.ok())
}

/// The cues of an embedded text track shown in window `n`: from the full extract once cached, else
/// from a read of the window alone, the extraction queued behind.
async fn embedded_window(
    rt: &Arc<Runtime>,
    src: &Source<'_>,
    idx: u32,
    n: u32,
    s: &Session,
) -> Result<Option<String>, Busy> {
    use crate::jobs::subtitles::{raw_to_vtt, vtt_path};
    use fliks_engine_core::jobs::subtitles::{cut_vtt, window_args};
    let t = &s.plan.timeline;
    let from = input_seek_seconds(f64::from(n) * WINDOW_SECONDS, t);
    let to = from + WINDOW_SECONDS;
    let cached = vtt_path(&rt.cache.subtitles_dir(src.id), idx);
    if let Ok(t) = tokio::fs::read_to_string(&cached).await {
        return Ok(Some(cut_vtt(&t, from, to)));
    }
    let failed = extract_failed(rt, src.id, idx, since(Some(s)));
    if !failed && extract_job(rt, src, idx).await.is_none() {
        return Ok(None);
    }
    let media = rt.map_media_path(src.path);
    let window = async {
        let args = window_args(&media, idx, from, to, t.format_start)?;
        let raw = run_capture(rt, &args, WINDOW_LIMIT, &rt.ffmpeg).await?;
        raw_to_vtt(&raw, &media).ok()
    };
    match window.await {
        Some(t) => Ok(Some(cut_vtt(&t, from, to))),
        None => match tokio::fs::read_to_string(cached).await {
            Ok(t) => Ok(Some(cut_vtt(&t, from, to))),
            Err(_) if failed => Ok(None),
            Err(_) => Err(Busy),
        },
    }
}

fn mks_path(dir: &Path, stream: u32) -> std::path::PathBuf {
    dir.join(format!("{stream}.mks"))
}

/// A bitmap track copied into a Matroska file of its own, cached beside the text extracts; `None`
/// when `idx` is not a bitmap track Matroska carries.
async fn embedded_bitmap(
    rt: &Arc<Runtime>,
    id: u32,
    idx: u32,
    media: &str,
) -> Option<std::path::PathBuf> {
    let dir = rt.cache.subtitles_dir(id);
    let path = mks_path(&dir, idx);
    if path.exists() {
        return Some(path);
    }
    // Detached: a request that gives up leaves the copy running, so its retry finds the file.
    let (rt, media, p) = (rt.clone(), media.to_string(), path.clone());
    tokio::spawn(async move {
        use fliks_engine_core::jobs::subtitles::{bitmap_args, list_args, parse_bitmap_streams};
        let lock = rt.lock_for(&format!("bitmap:{id}"));
        let _held = lock.lock().await;
        if p.exists() {
            return Some(());
        }
        let listing = run_capture(
            &rt,
            &list_args(&media),
            Duration::from_secs(30),
            &rt.ffprobe,
        )
        .await?;
        if !parse_bitmap_streams(&String::from_utf8_lossy(&listing)).contains(&idx) {
            return None;
        }
        tokio::fs::create_dir_all(&dir).await.ok()?;
        rt.check_disk(&dir).await.ok()?;
        let tmp = dir.join(format!("{idx}.mks.{}", crate::random_hex(4)));
        let args = bitmap_args(&media, idx, &tmp.to_string_lossy());
        let limit = Duration::from_millis(crate::jobs::read_limit_ms(&media, 1.0).await);
        let ran = run_bounded(&rt.extracts, &args, limit, &rt.ffmpeg).await;
        let kept = match ran {
            Ok(Some(_)) if tokio::fs::metadata(&tmp).await.is_ok_and(|m| m.len() > 0) => {
                tokio::fs::rename(&tmp, &p).await.ok()
            }
            _ => None,
        };
        let _ = tokio::fs::remove_file(&tmp).await;
        kept
    })
    .await
    .ok()??;
    Some(path)
}

async fn external_text(rt: &Runtime, path: &str, format: Option<&str>) -> Option<String> {
    let ext = format.map(str::to_lowercase).or_else(|| {
        Path::new(path)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
    });
    if ext.as_deref() == Some("vtt") {
        return tokio::fs::read_to_string(path)
            .await
            .ok()
            .map(|t| normalize_vtt(&t));
    }
    let args = fliks_engine_core::jobs::subtitles::external_ass_args(path);
    let raw = run_capture(rt, &args, Duration::from_secs(60), &rt.ffmpeg).await?;
    crate::jobs::subtitles::raw_to_vtt(&raw, path).ok()
}

async fn subtitle_access(
    rt: &Arc<Runtime>,
    id: &str,
    headers: &HeaderMap,
    q: &HashMap<String, String>,
    key: (Option<u32>, Option<u32>),
) -> Result<(u32, Access), Response> {
    let id = file_id(id)?;
    let a = access(rt, id, ResolvePurpose::Subtitle, headers, q, key).await?;
    Ok((id, a))
}

/// [ts:modules/streaming/streaming.controller.ts:1682-1712]
pub(super) async fn embedded_vtt(
    State(rt): S,
    UrlPath((id, idx)): UrlPath<(String, u32)>,
    headers: HeaderMap,
    Query(q): Q,
) -> Response {
    let (id, a) = match subtitle_access(&rt, &id, &headers, &q, (None, Some(idx))).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let window = q.get("window").and_then(|n| n.parse::<u32>().ok());
    let session = session_of(&rt, id, &a);
    let src = Source {
        id,
        path: &a.resolved.path,
        session: session.as_deref(),
    };
    let found = match window.zip(session.as_deref()) {
        Some((n, s)) => embedded_window(&rt, &src, idx, n, s).await,
        None => embedded_text(&rt, &src, idx).await,
    };
    match found {
        Ok(Some(t)) => vtt_response(with_timestamp_map(&t, cue_offset(&rt, id, &a)), None),
        Ok(None) => text(StatusCode::NOT_FOUND, "Subtitle stream not found"),
        Err(Busy) => retry(BUSY_RETRY_S),
    }
}

/// [ts:modules/streaming/streaming.controller.ts:1715-1746]
pub(super) async fn embedded_download(
    State(rt): S,
    UrlPath((id, idx)): UrlPath<(String, u32)>,
    headers: HeaderMap,
    Query(q): Q,
) -> Response {
    let (id, a) = match subtitle_access(&rt, &id, &headers, &q, (None, Some(idx))).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let media = rt.map_media_path(&a.resolved.path);
    let stem = Path::new(&media)
        .file_stem()
        .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
    let dir = rt.cache.subtitles_dir(id);
    if !mks_path(&dir, idx).exists() {
        let src = Source {
            id,
            path: &a.resolved.path,
            session: None,
        };
        match embedded_text(&rt, &src, idx).await {
            Ok(Some(t)) => {
                return vtt_response(
                    with_timestamp_map(&t, cue_offset(&rt, id, &a)),
                    Some(format!("{stem}.track-{idx}.vtt")),
                );
            }
            Ok(None) => {}
            Err(Busy) => return retry(BUSY_RETRY_S),
        }
    }
    match embedded_bitmap(&rt, id, idx, &media).await {
        Some(p) => mks_response(&p, &format!("{stem}.track-{idx}.mks")).await,
        None => text(StatusCode::NOT_FOUND, "Subtitle stream not found"),
    }
}

async fn mks_response(path: &Path, name: &str) -> Response {
    let Ok(f) = tokio::fs::File::open(path).await else {
        return text(StatusCode::NOT_FOUND, "Subtitle stream not found");
    };
    let len = f.metadata().await.map_or(0, |m| m.len());
    Response::builder()
        .header(header::CONTENT_TYPE, "video/x-matroska")
        .header(header::CONTENT_LENGTH, len)
        .header(header::CONTENT_DISPOSITION, attachment(name))
        .body(stream_body(f, 64 * 1024))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// [ts:modules/streaming/streaming.controller.ts:1765-1779]
pub(super) async fn external_vtt(
    State(rt): S,
    UrlPath((id, sub)): UrlPath<(String, u32)>,
    headers: HeaderMap,
    Query(q): Q,
) -> Response {
    let (id, a) = match subtitle_access(&rt, &id, &headers, &q, (Some(sub), None)).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let path = rt.map_media_path(&a.resolved.path);
    match external_text(&rt, &path, a.resolved.format.as_deref()).await {
        Some(t) => vtt_response(with_timestamp_map(&t, cue_offset(&rt, id, &a)), None),
        None => text(StatusCode::NOT_FOUND, "Subtitle not found"),
    }
}

/// The original file, as stored. [ts:modules/streaming/streaming.controller.ts:1748-1763]
pub(super) async fn external_download(
    State(rt): S,
    UrlPath((id, sub)): UrlPath<(String, u32)>,
    headers: HeaderMap,
    Query(q): Q,
) -> Response {
    let (_, a) = match subtitle_access(&rt, &id, &headers, &q, (Some(sub), None)).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let path = rt.map_media_path(&a.resolved.path);
    match tokio::fs::read(&path).await {
        Ok(b) => (
            [
                (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                (header::CONTENT_DISPOSITION, attachment(&base_name(&path))),
            ],
            b,
        )
            .into_response(),
        Err(_) => text(StatusCode::NOT_FOUND, "Subtitle not found"),
    }
}

/// An embedded track in windows; one segment when the length is unknown, and for an offline
/// download (`pinned`), which keeps what it is given: the exact extract.
/// [ts:modules/streaming/streaming.controller.ts:1801-1849]
pub(super) async fn embedded_list(
    State(rt): S,
    UrlPath((id, idx)): UrlPath<(String, u32)>,
    headers: HeaderMap,
    Query(q): Q,
) -> Response {
    let (id, a) = match subtitle_access(&rt, &id, &headers, &q, (None, Some(idx))).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let session = session_of(&rt, id, &a);
    let duration = session.as_ref().map_or(0.0, |s| s.plan.duration);
    let (prefix, token) = child_urls(id, &headers, &q);
    let url = format!("{prefix}/subtitles/embedded/{idx}");
    let download = session.is_some_and(|s| s.pinned());
    if download || duration.is_nan() || duration <= 0.0 {
        return playlist(subtitle_playlist(duration, &format!("{url}{token}")));
    }
    let seg = SegUrl {
        prefix: &format!("{url}?window="),
        suffix: &token.replacen('?', "&", 1),
    };
    playlist(vod_playlist(duration, seg, None, WINDOW_SECONDS, 0.0))
}

/// [ts:modules/streaming/streaming.controller.ts:1801-1849]
pub(super) async fn external_list(
    State(rt): S,
    UrlPath((id, sub)): UrlPath<(String, u32)>,
    headers: HeaderMap,
    Query(q): Q,
) -> Response {
    let (id, a) = match subtitle_access(&rt, &id, &headers, &q, (Some(sub), None)).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let duration = session_of(&rt, id, &a).map_or(0.0, |s| s.plan.duration);
    let (prefix, token) = child_urls(id, &headers, &q);
    let url = format!("{prefix}/subtitles/{sub}{token}");
    playlist(subtitle_playlist(duration, &url))
}
