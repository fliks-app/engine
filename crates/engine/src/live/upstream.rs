//! The two transports of an upstream (packaged ffmpeg run, direct tee) and their failover.

use super::feed::Verdict;
use super::vet::{self, Resolver};
use super::{
    DIRECT_CONNECT_TIMEOUT, DIRECT_SNIFF, FIRST_SEGMENT_POLL, FIRST_SEGMENT_TIMEOUT, Feed, Input,
    MAX_REDIRECTS, PLAYLIST_MAX_BYTES, Pipe, PipeMut, STARTUP_ERROR, count_playlist, has_video,
    playlist_mtime, probe, vetted_proxy,
};
use crate::lock::Locked;
use crate::proc::Ffmpeg;
use crate::runtime::{Runtime, can_encode};
use axum::body::Bytes;
use axum::http::{Request, header};
use fliks_engine_core::api::{
    CodecVariant, EngineEvent, LiveMode, LiveProbe, LiveUpstream, VideoCodec,
};
use fliks_engine_core::args;
use fliks_engine_core::args::LiveArgs;
use fliks_engine_core::hls::{HlsPick, pick_variant, resolve_uri};
use fliks_engine_core::ladder::height_for_bitrate;
use fliks_engine_core::live as core_live;
use http_body_util::{BodyExt, Empty};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::time::Instant;

/// http and https with the platform's roots (`SSL_CERT_FILE`/`SSL_CERT_DIR` override them).
pub(super) fn https(vetted: bool) -> HttpsConnector<HttpConnector<Resolver>> {
    let tls = crate::tls_builder();
    let mut http = HttpConnector::new_with_resolver(Resolver { vetted });
    http.enforce_http(false);
    tls.https_or_http().enable_http1().wrap_connector(http)
}

pub(super) type Client =
    hyper_util::client::legacy::Client<HttpsConnector<HttpConnector<Resolver>>, Empty<Bytes>>;

/// An error with its causes: hyper's own text hides a refused certificate.
pub(super) fn causes(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        out = format!("{out}: {s}");
        src = s.source();
    }
    out
}

/// Upstreams in order until one feeds the pipe; false once all are spent (the caller ends it).
/// [ts:svc:820-858]
pub(super) async fn recover(rt: &Arc<Runtime>, pipe: &Arc<Pipe>) -> bool {
    loop {
        let pos = {
            let mut m = pipe.m.locked();
            if m.ended {
                return false;
            }
            let pos = m.failover.pick();
            if let Some(p) = pos {
                m.current = p;
            }
            pos
        };
        let Some(pos) = pos else { return false };
        let i = pipe.order[pos];
        let u = &pipe.upstreams[i];
        {
            let mut m = pipe.m.locked();
            m.connection = None;
            // Another upstream's connection is closed before this one's opens.
            if m.feed.as_ref().is_some_and(|f| !f.serves(u)) {
                feed_to(&mut m, None);
            }
            if !usable(rt, u, m.joined.contains(&i)) {
                m.failover.failed(pos);
                continue;
            }
        }
        let ok = if pipe.dir.is_none() {
            connect_direct(rt, pipe, i).await
        } else {
            packaged(rt, pipe, i).await
        };
        if ok {
            attempt(rt, pipe, i, None);
            return true;
        }
        stop_transport(pipe).await;
        let error = pipe.m.locked().last_error.take();
        attempt(
            rt,
            pipe,
            i,
            Some(error.unwrap_or_else(|| STARTUP_ERROR.into())),
        );
        pipe.m.locked().failover.failed(pos);
    }
}

/// At capacity and never joined: usable only while another holder feeds it.
pub(super) fn usable(rt: &Runtime, u: &LiveUpstream, joined: bool) -> bool {
    !u.at_capacity || joined || rt.live.feeds.feeding(u)
}

/// What a run reads an upstream from.
pub(super) struct Chosen {
    /// The answer to asking the playlist of a known HLS upstream, if asked.
    pub(super) picked: Option<Option<Read>>,
    pub(super) feed: Option<Arc<Feed>>,
    /// The upstream answered a playlist to the feed.
    pub(super) playlist: bool,
}

/// A known HLS upstream is asked for its playlist at once; a feed only if it has none and is not
/// known to answer one (`playlist`).
pub(super) async fn choose(
    rt: &Runtime,
    u: &LiveUpstream,
    known_hls: bool,
    playlist: bool,
    remux: bool,
    height: Option<u32>,
) -> Result<Chosen, String> {
    let mut picked = None;
    if known_hls && !rt.live.feeds.feeding(u) {
        picked = Some(pick(rt, u, remux, height).await?);
    }
    let mut chosen = Chosen {
        picked,
        feed: None,
        playlist: false,
    };
    if !playlist && !matches!(chosen.picked, Some(Some(_))) {
        let client = rt.live.client_for(u.vetted);
        match rt.live.feeds.input(client, u).await? {
            Input::Feed(f) => chosen.feed = Some(f),
            Input::Playlist => chosen.playlist = true,
            Input::Own => {}
        }
    }
    Ok(chosen)
}

/// Moves the pipe's viewers to `feed`, releasing the connection it held.
pub(super) fn feed_to(m: &mut PipeMut, feed: Option<Arc<Feed>>) {
    let sinks: Vec<_> = m.tees.iter().map(|(_, s)| s.clone()).collect();
    if let (Some(old), Some(new)) = (&m.feed, &feed)
        && Arc::ptr_eq(old, new)
    {
        return;
    }
    if let Some(old) = &m.feed {
        old.unsubscribe(&sinks);
    }
    if let Some(new) = &feed {
        sinks.iter().for_each(|s| new.subscribe(s, true));
    }
    m.feed = feed;
}

pub(super) fn attempt(rt: &Runtime, pipe: &Pipe, upstream: usize, error: Option<String>) {
    let (probe, connection) = {
        let m = pipe.m.locked();
        (m.probes[upstream].clone(), m.connection.clone())
    };
    rt.events.emit(EngineEvent::LiveAttempt {
        connection,
        capacity_token: pipe.capacity_token.clone(),
        upstream: upstream as u32,
        upstream_url: pipe.upstreams[upstream].url.clone(),
        upstream_priority: pipe.upstreams[upstream].priority,
        error,
        probe,
    });
}

/// How a packaged run started.
#[derive(PartialEq)]
enum Start {
    Ok,
    Failed,
    /// It decoded on the GPU, opened its input and broke before a segment.
    GpuDecodeFailed,
    /// The provider cut its connection before a segment.
    Cut,
}

/// What ended the wait for a run's first segment.
#[derive(PartialEq)]
enum Wait {
    Segment,
    /// The decoder of a GPU decode run refused the stream.
    Refused,
    /// The run exited or the 20 s ran out.
    Nothing,
}

/// What a run reads of an upstream: its URL, or the pick of its playlist, with the cookies the
/// playlist's answer set.
pub(super) struct Read {
    pub(super) pick: HlsPick,
    pub(super) cookies: Option<String>,
    /// The playlist is an HLS one (not DASH).
    pub(super) hls: bool,
}

/// Upstream `i` probed if unknown, an HLS one read through its pick, the probe retaken on what
/// is read, then `spawn_packaged`, redone once with CPU decode after `GpuDecodeFailed`.
pub(super) async fn packaged(rt: &Arc<Runtime>, pipe: &Arc<Pipe>, i: usize) -> bool {
    let u = &pipe.upstreams[i];
    let (known_hls, playlist) = {
        let m = pipe.m.locked();
        (is_hls(&m, i), m.playlists.contains(&i))
    };
    let (remux, height) = wants(pipe);
    let chosen = choose(rt, u, known_hls, playlist, remux, height).await;
    let Chosen {
        mut picked, feed, ..
    } = match chosen {
        Ok(c) => c,
        Err(e) => {
            pipe.m.locked().last_error = Some(e);
            return false;
        }
    };
    let feed = feed.as_ref();
    {
        let mut m = pipe.m.locked();
        if m.ended {
            return false;
        }
        m.connection = Some(feed.map_or_else(|| crate::random_hex(8), |f| f.connection().into()));
        if feed.is_some() {
            m.joined.insert(i);
        }
        feed_to(&mut m, feed.cloned());
    }
    let (has, stale, mut probed_on) = {
        let m = pipe.m.locked();
        (
            m.probes[i].clone(),
            m.stale_probes[i],
            m.probe_urls[i].clone(),
        )
    };
    // A feed carries a stream: a stored probe naming a playlist is out of date.
    let outdated = feed.is_some()
        && core_live::is_manifest_container(has.as_ref().and_then(|p| p.container.as_deref()));
    if !has_video(&has) {
        if let Some(p) = probe(rt, u, None, feed.map(Arc::as_ref)).await {
            keep_probe(pipe, i, p, &u.url);
            probed_on = u.url.clone();
        }
    } else if stale || outdated {
        probed_on.clear();
    }
    let hls = picked.is_none() && feed.is_none() && is_hls(&pipe.m.locked(), i);
    if hls {
        match pick_for(rt, pipe, i).await {
            Ok(r) => picked = Some(r),
            Err(e) => {
                pipe.m.locked().last_error = Some(e);
                return false;
            }
        }
    }
    let mut read = Read {
        pick: HlsPick {
            video: u.url.clone(),
            audio: None,
        },
        cookies: None,
        hls: false,
    };
    match picked {
        Some(Some(r)) => read = r,
        // Not a playlist after all: what the probe said of it is stale.
        Some(None) => probed_on.clear(),
        None => {}
    }
    if probed_on != read.pick.video
        && let Some(p) = probe(
            rt,
            &with_url(u, &read.pick.video),
            read.cookies.as_deref(),
            feed.map(Arc::as_ref),
        )
        .await
    {
        keep_probe(pipe, i, p, &read.pick.video);
    }
    match run_packaged(rt, pipe, i, &read, feed).await {
        Start::Ok => true,
        Start::Failed | Start::Cut => false,
        Start::GpuDecodeFailed => {
            stop_transport(pipe).await;
            if pipe.m.locked().ended {
                return false;
            }
            pipe.m.locked().cpu_decode = true;
            let ok = run_packaged(rt, pipe, i, &read, feed).await == Start::Ok;
            pipe.m.locked().cpu_decode = ok;
            ok
        }
    }
}

/// `spawn_packaged` once the feed's connection sends, again after each cut before a segment: the
/// feed ends by itself when its provider cuts too often.
async fn run_packaged(
    rt: &Arc<Runtime>,
    pipe: &Arc<Pipe>,
    i: usize,
    read: &Read,
    feed: Option<&Arc<Feed>>,
) -> Start {
    loop {
        if let Some(f) = feed
            && !f.flowing().await
        {
            pipe.m.locked().last_error = f.over();
            return Start::Failed;
        }
        match spawn_packaged(rt, pipe, i, read, feed).await {
            Start::Cut => stop_transport(pipe).await,
            start => return start,
        }
    }
}

fn is_hls(m: &PipeMut, i: usize) -> bool {
    core_live::is_hls_container(m.probes[i].as_ref().and_then(|p| p.container.as_deref()))
}

fn keep_probe(pipe: &Pipe, i: usize, p: LiveProbe, url: &str) {
    let mut m = pipe.m.locked();
    m.probes[i] = Some(p);
    m.probe_urls[i] = url.into();
    m.stale_probes[i] = false;
}

fn with_url(u: &LiveUpstream, url: &str) -> LiveUpstream {
    LiveUpstream {
        url: url.into(),
        ..u.clone()
    }
}

async fn pick_for(rt: &Runtime, pipe: &Pipe, i: usize) -> Result<Option<Read>, String> {
    let (remux, height) = wants(pipe);
    pick(rt, &pipe.upstreams[i], remux, height).await
}

/// What the pipe asks of a multivariant playlist.
fn wants(pipe: &Pipe) -> (bool, Option<u32>) {
    let remux = pipe.m.locked().mode == LiveMode::Remux;
    let height = pipe.bitrate.filter(|b| *b > 0.0).map(height_for_bitrate);
    (remux, height)
}

/// What a run reads from `u`, fetched at each attempt (variant URLs may carry tokens): the pick
/// of a multivariant playlist, else the upstream itself; `None` if it is no playlist.
pub(super) async fn pick(
    rt: &Runtime,
    u: &LiveUpstream,
    remux: bool,
    height: Option<u32>,
) -> Result<Option<Read>, String> {
    let Some((url, cookies, text)) = fetch_playlist(rt, u).await? else {
        return Ok(None);
    };
    let pick = pick_variant(&text, &url, remux, height).unwrap_or_else(|| HlsPick {
        video: u.url.clone(),
        audio: None,
    });
    let cookies = (!cookies.is_empty()).then(|| cookies.join("\n"));
    let hls = text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with("#EXTM3U");
    Ok(Some(Read { pick, cookies, hls }))
}

/// The playlist `u` answers with, the URL that answered and the cookies set; `None` when it
/// answers something else. One deadline for all of it: a trickling answer holds no attempt.
async fn fetch_playlist(
    rt: &Runtime,
    u: &LiveUpstream,
) -> Result<Option<(String, Vec<String>, String)>, String> {
    let read = async {
        let answer = http_get(rt.live.client_for(u.vetted), u)
            .await
            .map_err(|e| e.error)?;
        let mut body = answer.res.into_body();
        let mut text = Vec::new();
        loop {
            match tokio::time::timeout(DIRECT_SNIFF, body.frame()).await {
                Ok(Some(Ok(f))) => text.extend_from_slice(&f.into_data().unwrap_or_default()),
                Ok(Some(Err(e))) => return Err(causes(&e)),
                Ok(None) => break,
                Err(_) => return Err("playlist read stalled".into()),
            }
            // A stream (MPEG-TS) is dropped once its first bytes tell.
            if text.len() >= 16 && !core_live::is_manifest_payload(&text) {
                return Ok(None);
            }
            if text.len() > PLAYLIST_MAX_BYTES {
                return Err("playlist larger than 1 MiB".into());
            }
        }
        Ok(core_live::is_manifest_payload(&text).then(|| {
            let text = String::from_utf8_lossy(&text).into_owned();
            (answer.url, answer.cookies, text)
        }))
    };
    tokio::time::timeout(DIRECT_CONNECT_TIMEOUT, read)
        .await
        .map_err(|_| "timeout of 30000ms exceeded".to_string())?
}

/// One ffmpeg run into the pipe's directory, successful once it wrote a segment. [ts:svc:862-927]
async fn spawn_packaged(
    rt: &Arc<Runtime>,
    pipe: &Arc<Pipe>,
    i: usize,
    read: &Read,
    feed: Option<&Arc<Feed>>,
) -> Start {
    let u = &pipe.upstreams[i];
    let mut vet_proxy = None;
    if u.vetted && feed.is_none() {
        match vetted_proxy(rt, &u.url).await {
            Ok(p) => vet_proxy = Some(p),
            Err(e) => {
                pipe.m.locked().last_error = Some(e);
                return Start::Failed;
            }
        }
    }
    let Some(mut caps) = rt.caps() else {
        return Start::Failed;
    };
    let dir = pipe.dir.clone().expect("packaged pipe");
    let (mode, p, cpu_decode, run) = {
        let mut m = pipe.m.locked();
        let p = m.probes[i].clone().unwrap_or_default();
        let radio = core_live::audio_only(&p);
        let forced = m.mode == LiveMode::Remux
            && core_live::forces_transcode(
                p.video_codec.as_deref(),
                m.active_codec.as_deref(),
                p.interlaced() == Some(true),
            );
        // Off: an upstream that needs converting fails, so the next one is tried.
        if pipe.max_converted_height == Some(0) && !radio && forced {
            m.last_error = Some("this upstream needs video conversion, which is off".into());
            return Start::Failed;
        }
        if radio {
            m.mode = LiveMode::Remux;
        } else if forced {
            m.mode = LiveMode::Transcode;
        }
        m.runs += 1;
        (m.mode, p, m.cpu_decode, m.runs - 1)
    };
    count_playlist(&dir, &pipe.m);
    let written = playlist_mtime(&dir);
    let (append, timeline) = {
        let mut m = pipe.m.locked();
        let append = written.is_some() && written != m.foreign_playlist;
        let first = if append { m.timeline.next } else { 0 };
        if !pipe.use_ts {
            m.inits.retain(|(s, _)| *s < first);
            m.inits.push((first, core_live::init_name(run)));
        }
        (append, m.timeline)
    };
    let (ua, referer, extra) = core_live::split_headers(&u.headers);
    let transcode = mode == LiveMode::Transcode;
    let mut dev = rt.device(&caps);
    let mut slot = None;
    let mut device = None;
    if transcode && caps.hw_accel != fliks_engine_core::api::HwAccel::None {
        let sticky = pipe.m.locked().device.clone();
        let h264 = CodecVariant {
            codec: VideoCodec::H264,
            bit_depth: 8,
            hdr: None,
        };
        if let Some(d) = rt
            .gpu_candidates(sticky.as_deref(), None, |d| can_encode(d, &h264))
            .into_iter()
            .next()
        {
            (caps, dev) = (d.detected.host_caps(), d.device(rt.opencl_device()));
            slot = Some(rt.slots.playback_on(Some(&d.id)));
            pipe.m.locked().device = Some(d.id.clone());
            device = Some(d.id);
        } else {
            caps.hw_accel = fliks_engine_core::api::HwAccel::None;
        }
    }
    let hw_accel = if transcode {
        caps.hw_accel
    } else {
        fliks_engine_core::api::HwAccel::None
    };
    // The backlog opens a session's playlist, and a run after a cut: it holds the new connection
    // only. Any other run takes the stream from now on.
    let run_on = feed.map(|f| (f.connection().to_string(), f.cuts()));
    let last = std::mem::replace(&mut pipe.m.locked().run_on, run_on.clone());
    let after_cut = matches!((&last, &run_on), (Some((a, m)), Some((b, n))) if a == b && m != n);
    let input_url = feed.map_or_else(
        || read.pick.video.clone(),
        |f| rt.live.feeds.url(f, !append || after_cut),
    );
    let o = LiveArgs {
        max_height: pipe.max_converted_height,
        input_url,
        loopback: feed.is_some(),
        audio_url: read.pick.audio.clone(),
        cookies: read.cookies.clone(),
        vet_proxy: vet_proxy.clone(),
        output_dir: dir.to_string_lossy().into_owned(),
        segment_seconds: pipe.segment_seconds,
        window_minutes: pipe.window_minutes,
        mode: if transcode {
            args::LiveMode::Transcode
        } else {
            args::LiveMode::Remux
        },
        use_ts: pipe.use_ts,
        user_agent: ua,
        referer,
        extra_headers: extra,
        hw_accel,
        video_bitrate_bps: pipe.bitrate,
        audio_codec: p.audio_codec.clone(),
        container: p
            .container
            .clone()
            .filter(|c| feed.is_none() || !core_live::is_manifest_container(Some(c))),
        append,
        run,
        timeline,
        probe_seconds: Some(pipe.probe_seconds),
        interlaced: p.interlaced(),
        audio_only: core_live::audio_only(&p),
        video_codec: p.video_codec.clone(),
        video_bit_depth: p.bit_depth,
        cpu_decode,
        encode_threads: rt.slots.encode_threads(),
    };
    let gpu_decode = args::live_gpu_decode(&o, &caps);
    let argv = args::live(&o, &caps, &dev);
    let before = segments(&dir).await;
    let proc = match spawn_reading(rt, &argv, vet_proxy.is_some(), feed.is_some()).await {
        Ok(p) => Arc::new(p),
        Err(e) => {
            pipe.m.locked().last_error = Some(format!("spawn: {e}"));
            return Start::Failed;
        }
    };
    {
        let mut m = pipe.m.locked();
        if !m.ended {
            m.proc = Some(proc.clone());
            m.slot = Some(slot.unwrap_or_else(|| rt.slots.playback_on(None)));
        }
    }
    if pipe.m.locked().ended {
        proc.kill().await;
        return Start::Failed;
    }
    let wait = first_segment(&dir, &proc, &before, gpu_decode).await;
    let ok = wait == Wait::Segment;
    let tail = proc.stderr_tail();
    // A break past the input, not the window running out (nor a stop: the pipe ended).
    let broke = wait == Wait::Refused || gpu_decode && proc.exited().is_some();
    let cut = matches!((feed, &run_on), (Some(f), Some((_, n))) if f.cuts() != *n);
    let start = if ok {
        Start::Ok
    } else if cut && proc.exited().is_some() && !pipe.m.locked().ended {
        Start::Cut
    } else if broke && !pipe.m.locked().ended && !core_live::input_failed(&tail) {
        tracing::warn!(
            url = u.url,
            "live run decoding on the gpu broke before a segment, again with cpu decode:\n{}",
            tail.join("\n")
        );
        Start::GpuDecodeFailed
    } else {
        // What the probe said of its input (its container, the host's stored one) may be wrong.
        if core_live::input_failed(&tail) {
            pipe.m.locked().stale_probes[i] = true;
        }
        if let Some(why) = feed.and_then(|f| f.over()) {
            pipe.m.locked().last_error = Some(why);
        }
        Start::Failed
    };
    // A hardware run that ran forgives the device; after a failed GPU decode, its CPU decode run
    // gives the attempt's one verdict.
    if let Some(d) = &device {
        match start {
            Start::Ok => rt.slots.device_ok(d),
            Start::Failed => {
                rt.slots.device_failed(d);
                pipe.m.locked().device = None;
            }
            Start::GpuDecodeFailed | Start::Cut => {}
        }
    }
    if ok {
        let mut m = pipe.m.locked();
        // The stall window opens here: a TS run writes no playlist before its first cut.
        m.last_segment_at = Instant::now();
        if mode == LiveMode::Remux {
            m.active_codec = p.video_codec;
        }
    }
    start
}

/// ffmpeg reading a live input: through the vetting proxy, or never through any on the loopback.
pub(super) async fn spawn_reading(
    rt: &Runtime,
    argv: &[String],
    vetted: bool,
    loopback: bool,
) -> std::io::Result<Ffmpeg> {
    if vetted {
        Ffmpeg::spawn_vetted(&rt.ffmpeg, argv).await
    } else if loopback {
        Ffmpeg::spawn_loopback(&rt.ffmpeg, argv).await
    } else {
        Ffmpeg::spawn(&rt.ffmpeg, argv).await
    }
}

/// Waits 20 s for a `seg-*` entry `before` lacks or dates otherwise; the run exiting ends the
/// wait, as does the decoder of a `gpu_decode` one refusing the stream. [ts:svc:1001-1047]
async fn first_segment(
    dir: &Path,
    proc: &Ffmpeg,
    before: &HashMap<OsString, SystemTime>,
    gpu_decode: bool,
) -> Wait {
    let until = Instant::now() + FIRST_SEGMENT_TIMEOUT;
    loop {
        let now = segments(dir).await;
        if now.iter().any(|(name, at)| before.get(name) != Some(at)) {
            return Wait::Segment;
        }
        if gpu_decode && core_live::decoder_refused(&proc.stderr_tail()) {
            return Wait::Refused;
        }
        if proc.exited().is_some() || Instant::now() >= until {
            return Wait::Nothing;
        }
        tokio::time::sleep(FIRST_SEGMENT_POLL).await;
    }
}

/// The `seg-*` entries and their mtimes, compared for equality only: no clock is trusted.
async fn segments(dir: &Path) -> HashMap<OsString, SystemTime> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("seg-"))
            .filter_map(|e| Some((e.file_name(), e.metadata().ok()?.modified().ok()?)))
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// The answer to a GET: the URL that gave it, the cookies set on the way (`scoped_cookie`).
pub(super) struct Answer {
    url: String,
    cookies: Vec<String>,
    pub(super) res: hyper::Response<hyper::body::Incoming>,
}

/// Why a GET got no stream; `ffmpeg`, its own client may still.
pub(super) struct Refusal {
    pub(super) error: String,
    pub(super) ffmpeg: bool,
}

/// The vetting resolver's refusal of an internal address.
fn vet_refused(e: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(e), |e| e.source()).any(|e| {
        e.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
    })
}

pub(super) fn content_type(res: &hyper::Response<hyper::body::Incoming>) -> String {
    res.headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("video/mp2t")
        .to_string()
}

/// A GET (http or https) following up to 5 redirects, each hop sent the cookies the earlier ones
/// set for its host, as ffmpeg's own requests do.
pub(super) async fn http_get(client: &Client, u: &LiveUpstream) -> Result<Answer, Refusal> {
    let refused = |error: String, ffmpeg: bool| Refusal { error, ffmpeg };
    let (ua, _, _) = core_live::split_headers(&u.headers);
    let mut url = u.url.clone();
    let mut cookies: Vec<String> = vec![];
    for _ in 0..=MAX_REDIRECTS {
        if u.vetted {
            vet::check_literal(&url).map_err(|e| refused(e, false))?;
        }
        let mut b = Request::get(&url).header(
            header::USER_AGENT,
            ua.as_deref()
                .filter(|v| !v.is_empty())
                .unwrap_or(args::LIVE_USER_AGENT),
        );
        for (k, v) in u
            .headers
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("user-agent"))
        {
            b = b.header(k, v);
        }
        if let Some(c) = core_live::cookie_header(&cookies, &url) {
            b = b.header(header::COOKIE, c);
        }
        // As ffmpeg sends it: some providers refuse a request without one.
        if !u.headers.keys().any(|k| k.eq_ignore_ascii_case("accept")) {
            b = b.header(header::ACCEPT, "*/*");
        }
        let req = b
            .body(Empty::new())
            .map_err(|e| refused(e.to_string(), true))?;
        // TLS, a malformed answer, a failed connection: ffmpeg's client may get through.
        let res = client
            .request(req)
            .await
            .map_err(|e| refused(causes(&e), !vet_refused(&e)))?;
        for c in res.headers().get_all(header::SET_COOKIE) {
            if let Ok(c) = c.to_str() {
                match core_live::scoped_cookie(c, &url) {
                    Some(c) => cookies.push(c),
                    None => tracing::warn!(url, "upstream cookie dropped: Domain of another host"),
                }
            }
        }
        let status = res.status();
        if status.is_redirection()
            && let Some(loc) = res
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
        {
            url = resolve_uri(&url, loc);
            continue;
        }
        if !status.is_success() {
            let error = format!("Request failed with status code {}", status.as_u16());
            // ffmpeg may be served where this client is not (a URL's `user:pass`, a picky server).
            return Err(refused(error, true));
        }
        return Ok(Answer { url, cookies, res });
    }
    Err(refused("Maximum number of redirects exceeded".into(), true))
}

/// Tees the upstream's feed to the direct viewers. [ts:svc:929-999]
async fn connect_direct(rt: &Arc<Runtime>, pipe: &Arc<Pipe>, i: usize) -> bool {
    let u = &pipe.upstreams[i];
    {
        let mut m = pipe.m.locked();
        if m.playlists.contains(&i) {
            m.not_streamable = true;
            return false;
        }
    }
    let (feed, verdict) = rt.live.feeds.direct(rt.live.client_for(u.vetted), u).await;
    let mut m = pipe.m.locked();
    match verdict {
        Verdict::Playlist => {
            m.not_streamable = true;
            m.playlists.insert(i);
        }
        Verdict::Refused { error, .. } => m.last_error = Some(error),
        _ if m.ended => {}
        _ => {
            m.connection = Some(feed.connection().into());
            m.joined.insert(i);
            feed_to(&mut m, Some(feed));
            return true;
        }
    }
    false
}

/// Kills the process feeding the pipe; its feed, viewers and tees stay. [ts:svc:1121-1133]
pub(super) async fn stop_transport(pipe: &Pipe) {
    let (proc, slot) = {
        let mut m = pipe.m.locked();
        (m.proc.take(), m.slot.take())
    };
    if let Some(p) = proc {
        // No polite stop: ffmpeg would flush what it buffered into the session's playlist.
        p.kill().await;
    }
    drop(slot);
}
