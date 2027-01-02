//! The `SubtitleExtract` job: every embedded text track in one ffmpeg run, kept in the engine cache
//! as ASS for burn-in and as WebVTT for the subtitle routes. Spec: `docs/spec/jobs.md` section 8.
use super::{CANCELLED, Cmd, Ctx, read_limit_ms};
use crate::lock::Locked;
use crate::proc::Pipes;
use fliks_engine_core::api::{JobResult, MediaInfo};
use fliks_engine_core::jobs::subtitles::*;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;

pub fn validate(info: &MediaInfo) -> Result<(), String> {
    let streams = text_stream_indices(info);
    if streams.is_empty() {
        return Err("SubtitleExtract needs a text subtitle track in info".into());
    }
    if streams.iter().any(|s| *s > MAX_STREAM_INDEX) {
        return Err(format!("Invalid stream index: above {MAX_STREAM_INDEX}"));
    }
    Ok(())
}

/// The WebVTT of ffmpeg's ASS output, shared by the job and the embedded and external routes.
pub fn raw_to_vtt(raw: &[u8], name: &str) -> Result<String, String> {
    check_extracted(raw.len() as u64, name)?;
    Ok(ass_to_vtt(&String::from_utf8_lossy(raw)))
}

pub fn vtt_path(dir: &Path, stream: u32) -> std::path::PathBuf {
    dir.join(format!("{stream}.vtt"))
}

pub fn ass_path(dir: &Path, stream: u32) -> std::path::PathBuf {
    dir.join(format!("{stream}.ass"))
}

/// Written beside, then renamed: a reader never sees half a file.
pub async fn store(dir: &Path, stream: u32, vtt: &str) -> std::io::Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    let tmp = dir.join(format!("{stream}.vtt.{}", crate::random_hex(4)));
    tokio::fs::write(&tmp, vtt).await?;
    tokio::fs::rename(&tmp, vtt_path(dir, stream)).await
}

/// Where ffmpeg writes each stream's ASS before conversion; the tag keeps concurrent runs apart.
pub fn raw_files(dir: &Path, streams: &[u32]) -> Vec<(u32, String)> {
    let tag = crate::random_hex(4);
    streams
        .iter()
        .map(|s| {
            let p = dir.join(format!("{s}.ass.{tag}"));
            (*s, p.to_string_lossy().into_owned())
        })
        .collect()
}

/// Stores the WebVTT of ffmpeg's ASS output of one stream, then that ASS itself.
pub async fn convert_raw(dir: &Path, stream: u32, raw: &str) -> Result<(), String> {
    let bytes = tokio::fs::read(raw)
        .await
        .map_err(|e| format!("stream {stream}: read {raw}: {e}"))?;
    let vtt = raw_to_vtt(&bytes, raw).map_err(|e| format!("stream {stream}: {e}"))?;
    store(dir, stream, &vtt)
        .await
        .map_err(|e| format!("stream {stream}: write: {e}"))?;
    tokio::fs::rename(raw, ass_path(dir, stream))
        .await
        .map_err(|e| format!("stream {stream}: keep the ASS: {e}"))
}

pub async fn run(ctx: &Ctx, info: &MediaInfo) -> Result<JobResult, String> {
    let file = ctx.job.req.media.media_file_id;
    let dir = ctx.rt.cache.subtitles_dir(file);
    let all = text_stream_indices(info);
    // A forced request joined meanwhile is answered by its own pass, whatever this one did.
    let out = loop {
        let out = pass(ctx, &dir, &all).await;
        if ctx.cancelled() || ctx.rt.jobs.close_unless_forced(&ctx.job) {
            break out;
        }
    };
    out?;
    Ok(JobResult::SubtitleExtract { streams: all })
}

/// Extracts the tracks not cached, every one when forced.
async fn pass(ctx: &Ctx, dir: &Path, all: &[u32]) -> Result<(), String> {
    let file = ctx.job.req.media.media_file_id;
    let forced = ctx.job.force.swap(false, Relaxed);
    let pending: Vec<u32> = all
        .iter()
        .copied()
        .filter(|s| forced || !vtt_path(dir, *s).exists() || !ass_path(dir, *s).exists())
        .collect();
    if pending.is_empty() {
        return Ok(());
    }
    ctx.check_disk(dir).await?;
    let raws = raw_files(dir, &pending);
    let out = extract(ctx, dir, &raws).await;
    for (_, raw) in &raws {
        let _ = tokio::fs::remove_file(raw).await;
    }
    if let Err(e) = &out
        && !ctx.cancelled()
    {
        tracing::warn!(file, "subtitle extraction failed: {e}");
        let at = crate::runtime::now_ms();
        let mut failed = ctx.rt.extracts_failed.locked();
        for s in pending.iter().filter(|s| !vtt_path(dir, **s).exists()) {
            failed.insert((file, *s), at);
        }
    }
    out
}

/// The video's attachments, dumped by the burn-in for its filter's `fontsdir`.
pub fn fonts_dir(dir: &Path) -> std::path::PathBuf {
    dir.join("fonts")
}

/// One run for every track; when ffmpeg fails it, each track alone, so one bad track keeps the others.
async fn extract(ctx: &Ctx, dir: &Path, raws: &[(u32, String)]) -> Result<(), String> {
    let batch = run_ffmpeg(ctx, raws).await?;
    let mut errors = vec![];
    for (i, (stream, raw)) in raws.iter().enumerate() {
        if ctx.cancelled() {
            return Err(CANCELLED.into());
        }
        let ran = match &batch {
            Ok(()) => Ok(()),
            Err(e) if raws.len() == 1 => Err(e.clone()),
            Err(_) => run_ffmpeg(ctx, &raws[i..=i]).await?,
        };
        let done = match ran {
            Ok(()) => convert_raw(dir, *stream, raw).await,
            Err(e) => Err(e),
        };
        if let Err(e) = done {
            errors.push(e);
        }
        ctx.progress((i + 1) as f64 / raws.len() as f64 * 99.0);
    }
    match errors.is_empty() {
        true => Ok(()),
        false => Err(errors.join("; ")),
    }
}

/// Outer error: the run itself (timeout, stall, cancel), never retried; inner: ffmpeg's exit.
async fn run_ffmpeg(ctx: &Ctx, raws: &[(u32, String)]) -> Result<Result<(), String>, String> {
    let outputs: Vec<(u32, &str)> = raws.iter().map(|(s, r)| (*s, r.as_str())).collect();
    let argv = extract_args(&ctx.media_path(), &outputs);
    let cmd = Cmd::new("ffmpeg", &ctx.rt.ffmpeg, &argv, Pipes::default());
    let limit = read_limit_ms(&ctx.media_path(), 1.0).await;
    ctx.pipeline(limit, vec![cmd], |p| async move {
        match p[0].wait().await.code {
            Some(0) => Ok(()),
            _ => Err(p[0].failure("ffmpeg", 2)),
        }
    })
    .await
}
