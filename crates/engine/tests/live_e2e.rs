//! Live TV against real ffmpeg and two upstreams streaming an H.264/AAC MPEG-TS at real time.
//! Ignored unless `ENGINE_E2E` is set when building (see `runtime_e2e.rs` for the tools); the GPU
//! test needs `--ignored` too, on a host with an Intel GPU on the default render node.
#![cfg(unix)]
mod runtime_common;
use axum::{Router, body::Body, routing::get};
use fliks_engine_core::api::{EngineEvent, HwAccel};
use fliks_engine_core::hw::DEFAULT_RENDER_NODE;
use http_body_util::BodyExt;
use runtime_common::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

const SECONDS: u32 = 120;

fn source() -> PathBuf {
    clip(
        "live-src-120s.ts",
        &format!(
            "-f lavfi -i testsrc2=size=640x360:rate=24:duration={SECONDS} \
             -f lavfi -i sine=frequency=440:sample_rate=48000:duration={SECONDS} \
             -c:v libx264 -preset veryfast -pix_fmt yuv420p -g 48 -c:a aac -ac 2 -shortest"
        ),
    )
}

/// `source` with its fields interlaced (top first) and flagged so.
fn interlaced_source() -> PathBuf {
    clip(
        "live-src-120s-tff.ts",
        &format!(
            "-f lavfi -i testsrc2=size=1280x720:rate=50:duration={SECONDS} \
             -f lavfi -i sine=frequency=440:sample_rate=48000:duration={SECONDS} \
             -vf interlace=scan=tff,setfield=tff -c:v libx264 -preset veryfast -pix_fmt yuv420p \
             -flags +ildct+ilme -x264opts tff=1 -g 50 -c:a aac -ac 2 -shortest"
        ),
    )
}

/// `source` in 10-bit H.264, which no Intel decoder reads.
fn ten_bit_source() -> PathBuf {
    clip(
        "live-src-120s-10bit.ts",
        &format!(
            "-f lavfi -i testsrc2=size=640x360:rate=24:duration={SECONDS} \
             -f lavfi -i sine=frequency=440:sample_rate=48000:duration={SECONDS} \
             -c:v libx264 -preset veryfast -pix_fmt yuv420p10le -g 48 -c:a aac -ac 2 -shortest"
        ),
    )
}

/// An upstream sending the clip at its own bitrate; `kill` resets its streams and closes it.
struct Provider {
    url: String,
    killed: Arc<AtomicBool>,
    server: tokio::task::JoinHandle<()>,
}

impl Provider {
    async fn start() -> Self {
        Self::serve(source()).await
    }

    async fn serve(clip: PathBuf) -> Self {
        let bytes = axum::body::Bytes::from(std::fs::read(clip).unwrap());
        let killed = Arc::new(AtomicBool::new(false));
        let k = killed.clone();
        let app = Router::new().route(
            "/live.ts",
            get(move || {
                let (bytes, k) = (bytes.clone(), k.clone());
                let chunk = 188 * 64;
                let pace =
                    Duration::from_secs_f64(chunk as f64 / (bytes.len() as f64 / SECONDS as f64));
                let s = futures_util::stream::unfold(0usize, move |at| {
                    let (bytes, k) = (bytes.clone(), k.clone());
                    async move {
                        tokio::time::sleep(pace).await;
                        if k.load(Ordering::SeqCst) {
                            return Some((Err(std::io::Error::other("provider gone")), usize::MAX));
                        }
                        (at < bytes.len()).then(|| {
                            let end = (at + chunk).min(bytes.len());
                            (Ok(bytes.slice(at..end)), end)
                        })
                    }
                });
                async move { ([("content-type", "video/mp2t")], Body::from_stream(s)) }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/live.ts", l.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        Self {
            url,
            killed,
            server,
        }
    }

    fn kill(&self) {
        self.killed.store(true, Ordering::SeqCst);
        self.server.abort();
    }
}

async fn live_engine() -> Engine {
    live_engine_on(host(HwAccel::None, "/dev/dri/renderD128", "signal")).await
}

async fn live_engine_on(hw: Arc<fliks_engine::hw::Hw>) -> Engine {
    let e = engine_with(hw, &ffmpeg(), json!({})).await;
    let mut config = e.control("GET", "/v1/config", None).await.json();
    config["revision"] = json!(2);
    config["livetv"] = json!({ "channelIdleSeconds": 0 });
    assert_eq!(
        e.control("PUT", "/v1/config", Some(config)).await.status,
        200
    );
    e.stub.grant("alice-jwt", "alice");
    e
}

async fn open(e: &Engine, upstreams: Value, caps: Value) -> Value {
    let body = json!({ "channelId": "e2e", "upstreams": upstreams, "caps": caps,
        "ownerId": "alice", "capacityToken": "tok" });
    let r = e.control("POST", "/v1/live", Some(body)).await;
    assert_eq!(r.status, 200, "{}", r.text());
    r.json()
}

async fn attempt(rx: &mut broadcast::Receiver<EngineEvent>, secs: u64) -> (u32, Option<String>) {
    tokio::time::timeout(Duration::from_secs(secs), async {
        loop {
            if let EngineEvent::LiveAttempt {
                upstream, error, ..
            } = rx.recv().await.unwrap()
            {
                return (upstream, error);
            }
        }
    })
    .await
    .expect("LiveAttempt")
}

/// The live playlist as served.
async fn playlist(e: &Engine, sid: &str) -> String {
    let r = e
        .get(
            &format!("/api/livetv/sessions/{sid}/index.m3u8"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    r.text()
}

/// The segment URIs of the live playlist, token included.
async fn segments(e: &Engine, sid: &str) -> Vec<String> {
    playlist(e, sid)
        .await
        .lines()
        .filter(|l| l.starts_with("seg-"))
        .map(String::from)
        .collect()
}

fn number(uri: &str) -> u32 {
    uri[4..uri.find('.').unwrap()].parse().unwrap()
}

async fn fetch(e: &Engine, sid: &str, uri: &str) -> Vec<u8> {
    let (name, _) = uri.split_once('?').unwrap();
    let r = e
        .get(
            &format!("/api/livetv/sessions/{sid}/{name}"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(r.status, 200, "{uri}");
    assert!(!r.body.is_empty(), "{uri}");
    r.body.to_vec()
}

/// ffprobe's csv answer to `args` about `bytes`.
fn ffprobe(bytes: &[u8], args: &[&str]) -> String {
    let f_dir = temp_dir("live-probe");
    let f = f_dir.join("seg.bin");
    std::fs::write(&f, bytes).unwrap();
    let out = std::process::Command::new(fliks_engine::tool_path("FFPROBE_PATH", "ffprobe"))
        .args(["-v", "error", "-of", "csv=p=0"])
        .args(args)
        .arg(&f)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// ffprobe's `codec_name` of each stream of `bytes` (MPEG-TS lists its program's streams again).
fn codecs(bytes: &[u8]) -> Vec<String> {
    let mut names: Vec<String> = vec![];
    for l in ffprobe(bytes, &["-show_entries", "stream=codec_name"]).lines() {
        if !l.is_empty() && !names.iter().any(|n| n == l) {
            names.push(l.into());
        }
    }
    names
}

/// The lowest pts of the first packets of `bytes` (an init segment and a media one).
fn first_pts(bytes: &[u8]) -> f64 {
    let args = [
        "-read_intervals",
        "%+#20",
        "-show_entries",
        "packet=pts_time",
    ];
    ffprobe(bytes, &args)
        .lines()
        .filter_map(|l| l.trim().parse::<f64>().ok())
        .fold(f64::INFINITY, f64::min)
}

/// The video packets of `bytes` (an init segment and a media one).
fn video_packets(bytes: &[u8]) -> u32 {
    let count = ["-select_streams", "v:0", "-count_packets"];
    let entry = ["-show_entries", "stream=nb_read_packets"];
    let out = ffprobe(bytes, &[count.as_slice(), entry.as_slice()].concat());
    out.trim().parse().unwrap_or(0)
}

#[tokio::test]
#[cfg_attr(not(engine_e2e), ignore = "real ffmpeg: build with ENGINE_E2E=1")]
async fn remux_fails_over_to_the_next_upstream_and_releases() {
    let e = live_engine().await;
    let (one, two) = (Provider::start().await, Provider::start().await);
    let mut rx = e.rt.events.subscribe();
    let a = open(
        &e,
        json!([{ "url": one.url, "priority": 0 }, { "url": two.url, "priority": 1 }]),
        json!({}),
    )
    .await;
    let sid = a["sessionId"].as_str().unwrap().to_string();
    assert_eq!(a["mode"], "remux");
    assert_eq!(
        a["probe"],
        json!({ "videoCodec": "h264", "audioCodec": "aac", "container": "mpegts", "fieldOrder": "progressive" })
    );
    assert_eq!(attempt(&mut rx, 1).await, (0, None));

    until_async(&e, &sid, 20, |s| s.len() >= 2).await;
    let list = segments(&e, &sid).await;
    let init = fetch(&e, &sid, "init.mp4?").await;
    let mut media = init.clone();
    media.extend(fetch(&e, &sid, &list[0]).await);
    assert_eq!(codecs(&media), ["h264", "aac"]);

    let last_before = number(list.last().unwrap());
    let t = Instant::now();
    one.kill();
    let (up, err) = attempt(&mut rx, 30).await;
    assert_eq!(up, 0);
    let err = err.expect("the failure reason");
    assert_eq!(attempt(&mut rx, 25).await, (1, None));
    let took = t.elapsed();
    // The TS's window: an exit fails over at once, a stall within 15 to 20 s, then up to 20 s
    // for the next upstream's first segment.
    assert!(took < Duration::from_secs(40), "{took:?}");
    until_async(&e, &sid, 30, |s| {
        s.last().is_some_and(|l| number(l) > last_before + 1)
    })
    .await;
    // One map per run; the second run's timestamps start at the first run's listed duration.
    let text = playlist(&e, &sid).await;
    let maps: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("#EXT-X-MAP"))
        .collect();
    assert_eq!(maps.len(), 2, "{text}");
    assert!(maps[1].contains("\"init-1.mp4?"), "{text}");
    let (run1, run2) = text.split_once(maps[1]).unwrap();
    let offset: f64 = run1
        .lines()
        .filter_map(|l| l.strip_prefix("#EXTINF:"))
        .map(|d| d.split(',').next().unwrap().parse::<f64>().unwrap())
        .sum();
    let init1 = fetch(&e, &sid, "init-1.mp4?").await;
    for i in [&init, &init1] {
        assert!(
            !i.windows(4).any(|w| w == b"elst"),
            "an edit list MSE would drop"
        );
    }
    let mut media = init1.clone();
    let first = run2.lines().find(|l| l.starts_with("seg-")).unwrap();
    media.extend(fetch(&e, &sid, first).await);
    let start = first_pts(&media);
    assert!(
        start <= offset + 0.1 && start > offset - 0.5,
        "{start} against {offset}"
    );
    let after = segments(&e, &sid).await;
    let mut media = init1;
    media.extend(fetch(&e, &sid, after.last().unwrap()).await);
    assert_eq!(codecs(&media), ["h264", "aac"]);

    assert_eq!(
        e.control("DELETE", &format!("/v1/sessions/{sid}"), None)
            .await
            .status,
        204
    );
    let released = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let EngineEvent::LiveReleased {
                capacity_token,
                reason,
            } = rx.recv().await.unwrap()
            {
                return (capacity_token, reason);
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(released, ("tok".into(), "idle".into()));
    until("ffmpeg gone", 5, || e.ffmpeg_pids().is_empty()).await;
    assert!(!e.root.join("live").read_dir().unwrap().any(|_| true));
    two.kill();
    eprintln!("failover took {took:?} after: {err}");
}

#[tokio::test]
#[cfg_attr(not(engine_e2e), ignore = "real ffmpeg: build with ENGINE_E2E=1")]
async fn transcode_into_ts_segments_without_direct_play() {
    let e = live_engine().await;
    let up = Provider::start().await;
    let a = open(
        &e,
        json!([{ "url": up.url, "probedVideoCodec": "h264", "probedAudioCodec": "aac" }]),
        json!({ "directPlay": false, "maxBitrateBps": 1000000, "useTs": true }),
    )
    .await;
    let sid = a["sessionId"].as_str().unwrap().to_string();
    assert_eq!(a["mode"], "transcode");
    assert_eq!(a["qoePipeline"]["output"]["bitrate"], 1500000);
    until_async(&e, &sid, 20, |s| s.len() >= 2).await;
    let list = segments(&e, &sid).await;
    assert!(list[0].contains(".ts?token=alice-jwt"), "{list:?}");
    let seg = fetch(&e, &sid, &list[1]).await;
    assert_eq!(codecs(&seg), ["h264", "aac"]);
    assert_eq!(
        e.control("DELETE", &format!("/v1/sessions/{sid}"), None)
            .await
            .status,
        204
    );
    until("ffmpeg gone", 10, || e.ffmpeg_pids().is_empty()).await;
    up.kill();
}

#[tokio::test]
#[ignore = "an Intel GPU on the default render node and real ffmpeg: ENGINE_E2E=1 cargo test -p \
    fliks-engine --test live_e2e -- --ignored"]
async fn a_gpu_encodes_frames_the_cpu_decoded() {
    // The boot probe left the backend no H.264 decoder: the CPU decodes (and deinterlaces a known
    // interlaced source, as without a GPU deinterlacer), the frames are uploaded to the encoder.
    let disabled = ["h264_vaapi_decode", "h264_qsv_decode"];
    for hw in [HwAccel::Vaapi, HwAccel::Qsv] {
        for (clip, field) in [(source(), "progressive"), (interlaced_source(), "tt")] {
            let host = host_without(hw, DEFAULT_RENDER_NODE, "signal", &disabled);
            let e = live_engine_on(host).await;
            let up = Provider::serve(clip).await;
            let a = open(
                &e,
                json!([{ "url": up.url, "probedVideoCodec": "h264", "probedAudioCodec": "aac",
                    "probedFieldOrder": field }]),
                json!({ "directPlay": false, "maxBitrateBps": 1000000, "useTs": true }),
            )
            .await;
            let sid = a["sessionId"].as_str().unwrap().to_string();
            assert_eq!(a["mode"], "transcode");
            let procs = e.ffmpeg_procs();
            let cmd = &procs.first().expect("the transcode").2;
            assert!(
                cmd.contains("format=nv12,hwupload") && !cmd.contains("-hwaccel"),
                "{cmd}"
            );
            until_async(&e, &sid, 20, |s| s.len() >= 2).await;
            let list = segments(&e, &sid).await;
            let seg = fetch(&e, &sid, &list[1]).await;
            assert_eq!(codecs(&seg), ["h264", "aac"], "{hw:?} {field}");
            let path = format!("/v1/sessions/{sid}");
            assert_eq!(e.control("DELETE", &path, None).await.status, 204);
            until("ffmpeg gone", 10, || e.ffmpeg_pids().is_empty()).await;
            up.kill();
        }
    }
}

#[tokio::test]
#[ignore = "an Intel GPU on the default render node and real ffmpeg: ENGINE_E2E=1 cargo test -p \
    fliks-engine --test live_e2e -- --ignored"]
async fn a_stream_the_gpu_decoder_refuses_is_redone_on_the_cpu() {
    // Named 8-bit H.264 by the host, 10-bit on the wire: the GPU decode run never gives a frame.
    for hw in [HwAccel::Vaapi, HwAccel::Qsv] {
        let e = live_engine_on(host(hw, DEFAULT_RENDER_NODE, "signal")).await;
        let up = Provider::serve(ten_bit_source()).await;
        let a = open(
            &e,
            json!([{ "url": up.url, "probedVideoCodec": "h264", "probedAudioCodec": "aac" }]),
            json!({ "directPlay": false, "maxBitrateBps": 1000000 }),
        )
        .await;
        let sid = a["sessionId"].as_str().unwrap().to_string();
        let procs = e.ffmpeg_procs();
        let cmd = &procs.first().expect("the transcode").2;
        assert!(
            cmd.contains("format=nv12,hwupload") && !cmd.contains("-hwaccel"),
            "{hw:?} {cmd}"
        );
        until_async(&e, &sid, 20, |s| s.len() >= 2).await;
        // The refused run left no segment behind: each one carries video.
        let init = fetch(&e, &sid, "init.mp4?").await;
        for uri in segments(&e, &sid).await {
            let seg = [init.clone(), fetch(&e, &sid, &uri).await].concat();
            assert!(video_packets(&seg) > 0, "{hw:?} {uri}");
        }
        let path = format!("/v1/sessions/{sid}");
        assert_eq!(e.control("DELETE", &path, None).await.status, 204);
        until("ffmpeg gone", 10, || e.ffmpeg_pids().is_empty()).await;
        up.kill();
    }
}

/// Polls the playlist until `ok` holds on its segment list.
async fn until_async(e: &Engine, sid: &str, secs: u64, ok: impl Fn(&[String]) -> bool) {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if ok(&segments(e, sid).await) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("playlist: {:?}", segments(e, sid).await);
}

/// Reads `direct.ts` until the first video keyframe (PID 0x100, random access indicator).
async fn first_keyframe(e: &Engine, play_path: &str) {
    let url = format!("{}{play_path}?token=alice-jwt", e.base);
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build_http::<http_body_util::Empty<axum::body::Bytes>>();
    let res = client.get(url.parse().unwrap()).await.unwrap();
    assert_eq!(res.status(), 200);
    let mut body = res.into_body();
    let mut got: Vec<u8> = vec![];
    let mut at = 0;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let f = body.frame().await.expect("stream ended").unwrap();
            got.extend(f.into_data().unwrap_or_default());
            while at + 376 < got.len() {
                let p = &got[at..];
                if p[0] != 0x47 || p[188] != 0x47 {
                    at += 1;
                    continue;
                }
                let pid = u16::from_be_bytes([p[1], p[2]]) & 0x1fff;
                if pid == 0x100 && p[3] & 0x20 != 0 && p[4] > 0 && p[5] & 0x40 != 0 {
                    return;
                }
                at += 188;
            }
        }
    })
    .await
    .expect("a keyframe");
}

/// The first reader of a channel and a joiner reach a picture: printed, and bounded.
#[tokio::test]
#[cfg_attr(not(engine_e2e), ignore = "real ffmpeg: build with ENGINE_E2E=1")]
async fn time_to_first_picture() {
    let e = live_engine().await;
    // `d` has a source of its own: its first reader joins nothing.
    let (up, other) = (Provider::start().await, Provider::start().await);
    let channel = |name: &str, caps: Value| {
        let url = if name == "d" { &other.url } else { &up.url };
        json!({ "channelId": name, "upstreams": [{ "url": url }], "caps": caps,
            "ownerId": "alice", "capacityToken": name })
    };
    let timed = |body: Value| {
        let e = &e;
        async move {
            let t = Instant::now();
            let r = e.control("POST", "/v1/live", Some(body)).await;
            assert_eq!(r.status, 200, "{}", r.text());
            (t, r.json())
        }
    };
    let (t, _) = timed(channel("c", json!({}))).await;
    let first = t.elapsed();
    tokio::time::sleep(Duration::from_secs(8)).await;
    let (t, _) = timed(channel(
        "c",
        json!({ "useTs": true, "maxBitrateBps": 1000000 }),
    ))
    .await;
    let joiner = t.elapsed();
    let (t, d) = timed(channel("c", json!({ "directPlay": true }))).await;
    first_keyframe(&e, d["playPath"].as_str().unwrap()).await;
    let direct_joiner = t.elapsed();
    let (t, d) = timed(channel("d", json!({ "directPlay": true }))).await;
    first_keyframe(&e, d["playPath"].as_str().unwrap()).await;
    let direct_first = t.elapsed();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (t, d) = timed(channel("d", json!({ "directPlay": true }))).await;
    first_keyframe(&e, d["playPath"].as_str().unwrap()).await;
    let same_pipe = t.elapsed();
    eprintln!(
        "first picture: remux first {first:?}, second quality {joiner:?}, \
         direct joiner {direct_joiner:?}, direct first {direct_first:?}, same pipe {same_pipe:?}"
    );
    // No worse than with a connection per pipe (7 s and 6 s), with room for a loaded machine.
    assert!(first < Duration::from_secs(10), "{first:?}");
    assert!(joiner <= first, "{joiner:?} against {first:?}");
    assert!(direct_first < Duration::from_secs(8), "{direct_first:?}");
    let soon = Duration::from_secs(3);
    assert!(direct_joiner < soon && same_pipe < soon);
    up.kill();
    other.kill();
}

/// A live source behind a provider that accepts one connection: a new one joins a few seconds
/// before where the stream is, and `cuts` ends the open one.
#[derive(Clone, Default)]
struct OneConnection {
    at: Arc<AtomicUsize>,
    open: Arc<AtomicBool>,
    total: Arc<AtomicUsize>,
    refused: Arc<AtomicUsize>,
    cuts: Arc<AtomicUsize>,
    /// Down: the open stream ends and no new one is taken.
    dead: Arc<AtomicBool>,
}

struct Hangup(Arc<AtomicBool>);

impl Drop for Hangup {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl OneConnection {
    async fn serve(&self) -> String {
        self.serve_clip(source()).await
    }

    async fn serve_clip(&self, clip: PathBuf) -> String {
        let bytes = axum::body::Bytes::from(std::fs::read(clip).unwrap());
        let p = self.clone();
        let app = Router::new().route(
            "/live.ts",
            get(move || {
                let (p, bytes) = (p.clone(), bytes.clone());
                async move {
                    if p.dead.load(Ordering::SeqCst) {
                        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, Body::empty());
                    }
                    if p.open.swap(true, Ordering::SeqCst) {
                        p.refused.fetch_add(1, Ordering::SeqCst);
                        return (axum::http::StatusCode::FORBIDDEN, Body::empty());
                    }
                    // A reconnection starts seconds back, inside a TS packet and a frame.
                    if p.total.fetch_add(1, Ordering::SeqCst) > 0 {
                        let back = bytes.len() / SECONDS as usize * 4 + 50;
                        let at = p.at.load(Ordering::SeqCst);
                        p.at.store(at.saturating_sub(back), Ordering::SeqCst);
                    }
                    let born = p.cuts.load(Ordering::SeqCst);
                    let chunk = 188 * 64 + 94;
                    let pace = Duration::from_secs_f64(
                        chunk as f64 / (bytes.len() as f64 / SECONDS as f64),
                    );
                    let hangup = Hangup(p.open.clone());
                    let s = futures_util::stream::unfold(hangup, move |hangup| {
                        let (p, bytes) = (p.clone(), bytes.clone());
                        async move {
                            tokio::time::sleep(pace).await;
                            if p.cuts.load(Ordering::SeqCst) != born
                                || p.dead.load(Ordering::SeqCst)
                            {
                                return None;
                            }
                            let at = p.at.fetch_add(chunk, Ordering::SeqCst) % bytes.len();
                            let end = (at + chunk).min(bytes.len());
                            Some((Ok::<_, std::io::Error>(bytes.slice(at..end)), hangup))
                        }
                    });
                    (axum::http::StatusCode::OK, Body::from_stream(s))
                }
            }),
        );
        format!("{}/live.ts", listen(app).await)
    }
}

#[tokio::test]
#[cfg_attr(not(engine_e2e), ignore = "real ffmpeg: build with ENGINE_E2E=1")]
async fn one_connection_is_watched_in_every_mode_through_three_cuts() {
    let e = live_engine().await;
    let provider = OneConnection::default();
    let url = provider.serve().await;
    let mut rx = e.rt.events.subscribe();
    let upstream = json!([{ "url": url }]);
    let remux = open(&e, upstream.clone(), json!({})).await;
    let transcode = open(
        &e,
        upstream.clone(),
        json!({ "useTs": true, "maxBitrateBps": 1000000 }),
    )
    .await;
    let direct = open(&e, upstream, json!({ "directPlay": true })).await;
    assert_eq!(
        remux["probe"]["videoCodec"], "h264",
        "probed through the feed"
    );
    first_keyframe(&e, direct["playPath"].as_str().unwrap()).await;
    let sids = [&remux, &transcode].map(|v| v["sessionId"].as_str().unwrap().to_string());
    let connection = async || {
        let list = e.control("GET", "/v1/live/pipes", None).await.json();
        let list = list.as_array().unwrap().clone();
        assert!(
            list.iter()
                .all(|p| p["connection"] == list[0]["connection"]),
            "{list:?}"
        );
        list[0]["connection"].clone()
    };
    let before = connection().await;
    for cut in 1..=3 {
        provider.cuts.fetch_add(1, Ordering::SeqCst);
        until("reconnected", 15, || {
            provider.total.load(Ordering::SeqCst) > cut
        })
        .await;
        for sid in &sids {
            let last = number(segments(&e, sid).await.last().unwrap());
            until_async(&e, sid, 30, |s| {
                s.last().is_some_and(|l| number(l) > last + 1)
            })
            .await;
        }
    }
    assert_eq!(connection().await, before);
    for sid in &sids {
        let list = playlist(&e, sid).await;
        assert_eq!(list.matches("#EXT-X-DISCONTINUITY\n").count(), 3, "{list}");
        let longest = list
            .lines()
            .filter_map(|l| {
                l.strip_prefix("#EXTINF:")?
                    .trim_end_matches(',')
                    .parse()
                    .ok()
            })
            .fold(0.0, f64::max);
        assert!(longest < 3.0, "a run stopped cutting segments: {list}");
    }
    assert_eq!(provider.refused.load(Ordering::SeqCst), 0);
    while let Ok(ev) = rx.try_recv() {
        if let EngineEvent::LiveAttempt { error, .. } = ev {
            assert_eq!(error, None);
        }
    }
    let init = fetch(&e, &sids[0], "init.mp4?").await;
    let last = segments(&e, &sids[0]).await.pop().unwrap();
    let media = [init, fetch(&e, &sids[0], &last).await].concat();
    assert_eq!(codecs(&media), ["h264", "aac"]);
}

#[tokio::test]
#[cfg_attr(not(engine_e2e), ignore = "real ffmpeg: build with ENGINE_E2E=1")]
async fn a_radio_is_packaged_without_video() {
    let e = live_engine().await;
    let clip = clip(
        "live-src-120s-radio.ts",
        &format!(
            "-f lavfi -i sine=frequency=440:sample_rate=48000:duration={SECONDS} -c:a aac -ac 2"
        ),
    );
    let up = Provider::serve(clip).await;
    for caps in [json!({}), json!({ "maxBitrateBps": 1000000 })] {
        let a = open(&e, json!([{ "url": up.url }]), caps).await;
        assert_eq!(a["mode"], "remux");
        let sid = a["sessionId"].as_str().unwrap();
        until_async(&e, sid, 20, |s| s.len() > 1).await;
        let last = segments(&e, sid).await.pop().unwrap();
        let init = fetch(&e, sid, "init.mp4?").await;
        assert_eq!(
            codecs(&[init, fetch(&e, sid, &last).await].concat()),
            ["aac"]
        );
    }
    up.kill();
}

/// `source` with a second audio track.
fn two_audio_source() -> PathBuf {
    clip(
        "live-src-120s-2audio.ts",
        &format!(
            "-f lavfi -i testsrc2=size=640x360:rate=24:duration={SECONDS} \
             -f lavfi -i sine=frequency=440:sample_rate=48000:duration={SECONDS} \
             -f lavfi -i sine=frequency=880:sample_rate=48000:duration={SECONDS} \
             -map 0 -map 1 -map 2 -c:v libx264 -preset veryfast -pix_fmt yuv420p -g 48 \
             -c:a aac -ac 2 -shortest"
        ),
    )
}

fn in_ms(secs: f64) -> f64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.unwrap().as_millis() as f64 + secs * 1000.0
}

async fn record(e: &Engine, id: &str, url: &str) -> PathBuf {
    let dir = e.root.join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let body = json!({ "recordingId": id, "channelId": "e2e", "upstreams": [{ "url": url }],
        "capacityToken": id, "outputDir": dir, "endsAtMs": in_ms(3600.0) });
    let r = e.control("POST", "/v1/live/recordings", Some(body)).await;
    assert_eq!(r.status, 200, "{}", r.text());
    dir
}

async fn recording(e: &Engine, id: &str) -> Value {
    let v = e.control("GET", "/v1/live/recordings", None).await.json();
    let all = v.as_array().unwrap();
    all.iter().find(|r| r["recordingId"] == id).unwrap().clone()
}

/// Until `id` holds `parts` parts and has written more than `over` bytes.
async fn recorded(e: &Engine, id: &str, parts: u64, over: f64) {
    until_async_recording(e, id, |r| {
        r["parts"].as_u64() >= Some(parts) && r["bytes"].as_f64() > Some(over)
    })
    .await;
}

async fn until_async_recording(e: &Engine, id: &str, ok: impl Fn(&Value) -> bool) {
    let end = Instant::now() + Duration::from_secs(40);
    loop {
        let r = recording(e, id).await;
        if ok(&r) {
            return;
        }
        assert!(Instant::now() < end, "timeout: {r}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn stop_recording(e: &Engine, id: &str) {
    let r = e
        .control("DELETE", &format!("/v1/live/recordings/{id}"), None)
        .await;
    assert_eq!(r.status, 204);
}

/// The codec types of the streams of `bytes`, each stream once.
fn stream_types(bytes: &[u8]) -> Vec<String> {
    let out = ffprobe(bytes, &["-show_entries", "stream=index,codec_type"]);
    let mut rows: Vec<&str> = out.lines().filter(|l| !l.is_empty()).collect();
    rows.sort();
    rows.dedup();
    rows.iter()
        .map(|r| r.split(',').nth(1).unwrap().to_string())
        .collect()
}

fn duration(bytes: &[u8]) -> f64 {
    let out = ffprobe(bytes, &["-show_entries", "format=duration"]);
    out.trim().parse().unwrap()
}

/// The longest hole between two video frames.
fn longest_gap(bytes: &[u8]) -> f64 {
    let args = ["-select_streams", "v:0", "-show_entries", "packet=pts_time"];
    let mut pts: Vec<f64> = ffprobe(bytes, &args)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse().ok())
        .collect();
    pts.sort_by(f64::total_cmp);
    pts.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max)
}

/// Submits a `RecordingRemux` of `parts`, each with its duration, and returns the job's error.
async fn submit_remux(e: &Engine, parts: &[(&PathBuf, f64)], out: &Path) -> Option<String> {
    let list: Vec<Value> = parts
        .iter()
        .map(|(p, seconds)| json!({ "path": p, "durationSeconds": seconds }))
        .collect();
    let job = json!({ "kind": { "type": "RecordingRemux", "parts": list, "output": out },
        "media": { "mediaFileId": 1, "path": parts[0].0 } });
    let mut rx = e.rt.events.subscribe();
    let r = e.control("POST", "/v1/jobs", Some(job)).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let done =
        runtime_common::event(&mut rx, 60, |e| matches!(e, EngineEvent::BgJobDone { .. })).await;
    let EngineEvent::BgJobDone { error, .. } = done else {
        unreachable!()
    };
    error
}

/// Remuxes `parts` and returns the mkv.
async fn remux(e: &Engine, parts: &[PathBuf]) -> Vec<u8> {
    let out = e.root.join("out.mkv");
    let list: Vec<_> = parts
        .iter()
        .map(|p| (p, duration(&std::fs::read(p).unwrap())))
        .collect();
    assert_eq!(submit_remux(e, &list, &out).await, None);
    std::fs::read(out).unwrap()
}

#[tokio::test]
#[cfg_attr(not(engine_e2e), ignore = "real ffmpeg: build with ENGINE_E2E=1")]
async fn a_recording_shares_the_viewers_connection_and_a_cut_gives_a_second_part() {
    let e = live_engine().await;
    let provider = OneConnection::default();
    let url = provider.serve_clip(two_audio_source()).await;
    let mut rx = e.rt.events.subscribe();
    let viewer = open(&e, json!([{ "url": url }]), json!({})).await;
    let sid = viewer["sessionId"].as_str().unwrap().to_string();
    // Stopping the recording leaves the viewer alone.
    record(&e, "first", &url).await;
    recorded(&e, "first", 1, 0.0).await;
    stop_recording(&e, "first").await;
    let last = number(segments(&e, &sid).await.last().unwrap());
    until_async(&e, &sid, 20, |s| {
        s.last().is_some_and(|l| number(l) > last + 1)
    })
    .await;
    // And the viewer leaving leaves the recording alone.
    let dir = record(&e, "r", &url).await;
    recorded(&e, "r", 1, 100_000.0).await;
    let listed = recording(&e, "r").await;
    let pipes = e.control("GET", "/v1/live/pipes", None).await.json();
    assert_eq!(listed["connection"], pipes[0]["connection"]);
    assert_eq!(
        e.control("DELETE", &format!("/v1/sessions/{sid}"), None)
            .await
            .status,
        204
    );
    let size = recording(&e, "r").await["bytes"].as_f64().unwrap();
    recorded(&e, "r", 1, size + 200_000.0).await;
    assert_eq!(provider.total.load(Ordering::SeqCst), 1);
    assert_eq!(provider.refused.load(Ordering::SeqCst), 0);

    provider.cuts.fetch_add(1, Ordering::SeqCst);
    recorded(&e, "r", 2, size + 200_000.0).await;
    let size = recording(&e, "r").await["bytes"].as_f64().unwrap();
    recorded(&e, "r", 2, size + 400_000.0).await;
    assert_eq!(recording(&e, "r").await["connection"], listed["connection"]);
    stop_recording(&e, "r").await;
    assert_eq!(provider.total.load(Ordering::SeqCst), 2);
    while let Ok(ev) = rx.try_recv() {
        if let EngineEvent::LiveAttempt { error, .. } = ev {
            assert_eq!(error, None, "a cut is no failure");
        }
    }
    let parts = ["part-001.ts", "part-002.ts"].map(|n| dir.join(n));
    for p in &parts {
        let bytes = std::fs::read(p).unwrap();
        assert_eq!(stream_types(&bytes), ["video", "audio", "audio"], "{p:?}");
        assert!(duration(&bytes) > 2.0, "{p:?}");
        assert!(longest_gap(&bytes) < 0.5, "{p:?}");
    }
    let whole =
        duration(&std::fs::read(&parts[0]).unwrap()) + duration(&std::fs::read(&parts[1]).unwrap());
    let mkv = remux(&e, &parts).await;
    assert_eq!(stream_types(&mkv), ["video", "audio", "audio"]);
    assert!(
        (duration(&mkv) - whole).abs() < 1.0,
        "{} {whole}",
        duration(&mkv)
    );
    // The second part starts inside a GOP: its video waits for a keyframe, 2 s at most here.
    assert!(longest_gap(&mkv) < 2.5, "{}", longest_gap(&mkv));
}

#[tokio::test]
#[cfg_attr(not(engine_e2e), ignore = "real ffmpeg: build with ENGINE_E2E=1")]
async fn parts_with_a_timestamp_jump_make_one_mkv_with_every_audio_track() {
    let e = live_engine().await;
    let source = two_audio_source();
    let part = |name: &str, args: &str| {
        let src = source.display();
        clip(name, &format!("-i {src} {args} -map 0 -c copy -f mpegts"))
    };
    let parts = [
        part("rec-part-001.ts", "-t 8"),
        part("rec-part-002.ts", "-t 8 -output_ts_offset 3600"),
    ];
    let mkv = remux(&e, &parts).await;
    assert_eq!(stream_types(&mkv), ["video", "audio", "audio"]);
    assert!((duration(&mkv) - 16.0).abs() < 1.0, "{}", duration(&mkv));
    assert!(longest_gap(&mkv) < 0.5, "{}", longest_gap(&mkv));
}

#[tokio::test]
#[cfg_attr(not(engine_e2e), ignore = "real ffmpeg: build with ENGINE_E2E=1")]
async fn a_radio_is_recorded() {
    let e = live_engine().await;
    let radio = clip(
        "live-src-120s-radio.ts",
        &format!(
            "-f lavfi -i sine=frequency=440:sample_rate=48000:duration={SECONDS} -c:a aac -ac 2"
        ),
    );
    let up = Provider::serve(radio).await;
    let dir = record(&e, "r", &up.url).await;
    recorded(&e, "r", 1, 50_000.0).await;
    stop_recording(&e, "r").await;
    let part = std::fs::read(dir.join("part-001.ts")).unwrap();
    assert_eq!(stream_types(&part), ["audio"]);
    assert!(duration(&part) > 2.0);
    up.kill();
}

#[tokio::test]
#[cfg_attr(not(engine_e2e), ignore = "real ffmpeg: build with ENGINE_E2E=1")]
async fn a_remux_short_of_its_parts_or_of_mixed_tracks_publishes_nothing() {
    let e = live_engine().await;
    let source = two_audio_source();
    let part = |name: &str, args: &str| {
        let src = source.display();
        clip(name, &format!("-i {src} -t 5 {args} -c copy -f mpegts"))
    };
    let both = part("rec-both.ts", "-map 0");
    let one = part("rec-one.ts", "-map 0:0 -map 0:1");
    let out = e.root.join("short.mkv");
    // As a part cut short while it is read: ffmpeg exits 0 with less than asked.
    let error = submit_remux(&e, &[(&both, 5.0), (&both, 60.0)], &out).await;
    assert!(error.unwrap().contains("of its parts"));
    let error = submit_remux(&e, &[(&both, 5.0), (&one, 5.0)], &out).await;
    assert!(error.unwrap().contains("other tracks"));
    assert!(!out.exists());
}

#[tokio::test]
#[cfg_attr(not(engine_e2e), ignore = "real ffmpeg: build with ENGINE_E2E=1")]
async fn a_recording_moves_to_another_feed_and_never_reopens_a_refused_one() {
    let e = live_engine().await;
    let (a, b) = (OneConnection::default(), OneConnection::default());
    let (url_a, url_b) = (
        a.serve_clip(two_audio_source()).await,
        b.serve_clip(two_audio_source()).await,
    );
    let dir = e.root.join("r");
    std::fs::create_dir_all(&dir).unwrap();
    let upstreams = json!([{ "url": url_a, "priority": 0, "atCapacity": true },
        { "url": url_b, "priority": 1 }]);
    // A is full: the recording joins it through a viewer's connection, and keeps it alone.
    let viewer = open(&e, json!([{ "url": url_a }]), json!({})).await;
    let body = json!({ "recordingId": "r", "channelId": "e2e", "upstreams": upstreams,
        "capacityToken": "r", "outputDir": dir, "endsAtMs": in_ms(3600.0) });
    let r = e.control("POST", "/v1/live/recordings", Some(body)).await;
    assert_eq!(r.status, 200, "{}", r.text());
    recorded(&e, "r", 1, 100_000.0).await;
    let sid = viewer["sessionId"].as_str().unwrap();
    e.control("DELETE", &format!("/v1/sessions/{sid}"), None)
        .await;
    assert_eq!(a.total.load(Ordering::SeqCst), 1);
    a.dead.store(true, Ordering::SeqCst);
    until_async_recording(&e, "r", |r| {
        r["upstreamUrl"] == url_b.as_str() && r["parts"].as_u64() >= Some(2)
    })
    .await;
    assert!(!a.open.load(Ordering::SeqCst), "the first feed is closed");

    // A's place is taken elsewhere now, and the host says so with the very same list.
    a.dead.store(false, Ordering::SeqCst);
    b.dead.store(true, Ordering::SeqCst);
    until_async_recording(&e, "r", |r| r["state"] == "retrying").await;
    let patch = json!({ "upstreams": upstreams });
    let r = e
        .control("PATCH", "/v1/live/recordings/r", Some(patch))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    // Past the next round.
    tokio::time::sleep(Duration::from_secs(25)).await;
    assert_eq!(a.total.load(Ordering::SeqCst), 1, "A is not opened again");
    stop_recording(&e, "r").await;
}

#[tokio::test]
#[cfg_attr(not(engine_e2e), ignore = "real ffmpeg: build with ENGINE_E2E=1")]
async fn a_track_announced_but_silent_does_not_fail_the_recording() {
    let e = live_engine().await;
    // The second audio track stays in the PMT and never sends a packet.
    let ts = std::fs::read(two_audio_source()).unwrap();
    let kept: Vec<u8> = ts
        .chunks(188)
        .filter(|p| (usize::from(p[1] & 0x1f) << 8 | usize::from(p[2])) != 0x102)
        .flatten()
        .copied()
        .collect();
    let silent = e.root.join("silent.ts");
    std::fs::write(&silent, kept).unwrap();
    let provider = OneConnection::default();
    let url = provider.serve_clip(silent).await;
    let dir = record(&e, "r", &url).await;
    recorded(&e, "r", 1, 100_000.0).await;
    stop_recording(&e, "r").await;
    let part = std::fs::read(dir.join("part-001.ts")).unwrap();
    assert_eq!(stream_types(&part), ["video", "audio"]);
}
