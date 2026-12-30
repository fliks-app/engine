//! Runtime without ffmpeg: resolver gating, sid rules, playlists, sessions, revocation, direct play.
mod runtime_common;
use std::sync::Arc;
use std::time::Duration;

use fliks_engine::runtime::JobKind;
use runtime_common::*;
use serde_json::{Value, json};

fn info() -> Value {
    json!({
        "video": [{ "streamIndex": 0, "codec": "h264", "profile": "High", "level": 31, "width": 1280,
            "height": 720, "frameRate": "24/1", "avgFrameRate": "24/1", "pixelFormat": "yuv420p",
            "bitDepth": 8, "startTimeSeconds": 0.0, "firstFrameSeconds": 0.0 }],
        "audio": [{ "streamIndex": 1, "codec": "aac", "language": "eng", "channels": 2, "sampleRate": 48000 }],
        "subtitles": [{ "streamIndex": 2, "codec": "subrip", "language": "fra", "title": "French",
            "forced": false, "hearingImpaired": false, "isImageBased": false }],
        "formatName": "matroska,webm", "formatStartSeconds": 0.0, "durationSeconds": 10.0, "schemaVersion": 1
    })
}

async fn setup() -> (Engine, std::path::PathBuf) {
    setup_with(json!({})).await
}

async fn setup_with(lifetime: Value) -> (Engine, std::path::PathBuf) {
    let e = engine_with(
        host(
            fliks_engine_core::api::HwAccel::None,
            "/dev/dri/renderD128",
            "signal",
        ),
        &ffmpeg(),
        lifetime,
    )
    .await;
    let file = e.root.join("movie.mkv");
    std::fs::write(
        &file,
        (0..10_000u32).map(|i| (i % 251) as u8).collect::<Vec<_>>(),
    )
    .unwrap();
    e.stub.file(7, &file);
    e.stub.grant("alice-jwt", "alice");
    e.stub.grant("bob-jwt", "bob");
    (e, file)
}

async fn open(e: &Engine, file: &std::path::Path, owner: &str) -> Value {
    let info = serde_json::from_value(info()).unwrap();
    e.open(7, file, &info, owner, json!({ "tags": { "conn": "c1" } }))
        .await
}

#[tokio::test]
async fn direct_play_serves_byte_ranges() {
    let (e, file) = setup().await;
    let bytes = std::fs::read(&file).unwrap();
    let full = e.get("/api/stream/7", "alice-jwt", &[]).await;
    assert_eq!((full.status, full.body.len()), (200, 10_000));
    assert_eq!(full.header("accept-ranges").as_deref(), Some("bytes"));
    assert_eq!(
        full.header("content-type").as_deref(),
        Some("video/x-matroska")
    );
    let r = e
        .get("/api/stream/7", "alice-jwt", &[("range", "bytes=100-199")])
        .await;
    assert_eq!(r.status, 206);
    assert_eq!(
        r.header("content-range").as_deref(),
        Some("bytes 100-199/10000")
    );
    assert_eq!(&r.body[..], &bytes[100..200]);
    let tail = e
        .get("/api/stream/7", "alice-jwt", &[("range", "bytes=-10")])
        .await;
    assert_eq!(&tail.body[..], &bytes[9990..]);
    let bad = e
        .get("/api/stream/7", "alice-jwt", &[("range", "bytes=20000-")])
        .await;
    assert_eq!(bad.status, 416);
    assert_eq!(
        bad.header("content-range").as_deref(),
        Some("bytes */10000")
    );
    let dl = e.get("/api/stream/7?download=1", "alice-jwt", &[]).await;
    assert!(
        dl.header("content-disposition")
            .unwrap()
            .starts_with("attachment; filename=\"movie.mkv\"")
    );
    let purposes: Vec<_> = e
        .stub
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.purpose)
        .collect();
    assert!(purposes.contains(&fliks_engine_core::api::ResolvePurpose::Download));
    let head = http(
        "HEAD",
        &format!("{}/api/stream/7?token=alice-jwt", e.base),
        &[],
        None,
    )
    .await;
    assert_eq!((head.status, head.body.len()), (200, 0));
    assert_eq!(
        full.header("access-control-allow-origin").as_deref(),
        Some("*")
    );
}

#[tokio::test]
async fn resolver_gates_caches_and_falls_back() {
    let (e, file) = setup().await;
    assert_eq!(e.get("/api/stream/7", "mallory", &[]).await.status, 403);
    assert_eq!(e.get("/api/stream/8", "alice-jwt", &[]).await.status, 403);
    let before = e.stub.calls();
    e.get("/api/stream/7", "alice-jwt", &[("range", "bytes=0-0")])
        .await;
    e.get("/api/stream/7", "alice-jwt", &[("range", "bytes=0-0")])
        .await;
    assert_eq!(
        e.stub.calls(),
        before + 1,
        "the second answer comes from the cache"
    );
    // The credential forms reach the host verbatim.
    let r = http(
        "GET",
        &format!("{}/api/stream/7", e.base),
        &[("authorization", "Bearer x")],
        None,
    )
    .await;
    assert_eq!(r.status, 403);
    assert_eq!(
        e.stub.calls.lock().unwrap().last().unwrap().credential,
        "Bearer x"
    );
    // The host's extractor order: the cookie wins over a bearer and a `?token=`.
    let r = http(
        "GET",
        &format!("{}/api/stream/7?token=alice-jwt", e.base),
        &[("authorization", "Bearer x"), ("cookie", "access=y")],
        None,
    )
    .await;
    assert_eq!(r.status, 403);
    assert_eq!(
        e.stub.calls.lock().unwrap().last().unwrap().credential,
        "access=y"
    );
    // Host down: a cached grant keeps serving, a new credential gets 503.
    e.stub.set_down(true);
    assert_eq!(e.get("/api/stream/7", "alice-jwt", &[]).await.status, 200);
    let down = e.get("/api/stream/7", "bob-jwt", &[]).await;
    assert_eq!(down.status, 503);
    assert_eq!(down.header("retry-after").as_deref(), Some("2"));
    // ...but an existing session of that file keeps playing.
    e.stub.set_down(false);
    let s = open(&e, &file, "bob").await;
    let sid = s["sessionId"].as_str().unwrap().to_string();
    e.stub.set_down(true);
    let m = e
        .get(
            &format!("/api/stream/7/master.m3u8?sid={sid}"),
            "bob-jwt2",
            &[],
        )
        .await;
    assert_eq!(m.status, 200, "{}", m.text());
}

#[tokio::test]
async fn sessions_playlists_and_sid_rules() {
    let (e, file) = setup().await;
    let mut events = e.rt.events.subscribe();
    let s = open(&e, &file, "alice").await;
    let sid = s["sessionId"].as_str().unwrap().to_string();
    assert_eq!(s["decision"]["response"]["playMethod"], "Transcode");
    assert_eq!(
        s["playPath"],
        format!("/api/stream/7/master.m3u8?token=t&sid={sid}")
    );
    assert!(s["profileHash"].as_str().unwrap().len() >= 16);
    assert!(matches!(
        events.recv().await.unwrap(),
        fliks_engine_core::api::EngineEvent::SessionOpened { .. }
    ));

    let list = e
        .control("GET", "/v1/sessions?ownerId=alice", None)
        .await
        .json();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["tags"]["conn"], "c1");
    assert_eq!(list[0]["kind"], "transcode");
    assert!(list[0].get("job").is_none());

    let m = e
        .get(
            &format!("/api/stream/7/master.m3u8?sid={sid}"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(m.status, 200);
    assert_eq!(
        m.header("content-type").as_deref(),
        Some("application/vnd.apple.mpegurl")
    );
    assert_eq!(m.header("cache-control").as_deref(), Some("no-store"));
    let text = m.text();
    assert!(
        text.contains(&format!(
            "/api/stream/7/720p/index.m3u8?token=alice-jwt&sid={sid}"
        )),
        "{text}"
    );
    let v = e
        .get(
            &format!("/api/stream/7/720p/index.m3u8?sid={sid}"),
            "alice-jwt",
            &[],
        )
        .await;
    let v = v.text();
    assert!(
        v.contains(&format!(
            "#EXT-X-MAP:URI=\"/api/stream/7/720p/init.mp4?token=alice-jwt&sid={sid}\""
        )),
        "{v}"
    );
    assert_eq!(v.matches("#EXTINF").count(), 4);
    assert_eq!(
        e.get(
            &format!("/api/stream/7/999p/index.m3u8?sid={sid}"),
            "alice-jwt",
            &[]
        )
        .await
        .status,
        400
    );
    let sub = e
        .get(
            &format!("/api/stream/7/subtitles/embedded/2/index.m3u8?sid={sid}"),
            "alice-jwt",
            &[],
        )
        .await;
    assert!(sub.text().contains(&format!(
        "/api/stream/7/subtitles/embedded/2?window=0000&token=alice-jwt&sid={sid}"
    )));

    // Unknown sid 410 with the typed body; another owner's sid 403; no session at all 410.
    let gone = e
        .get("/api/stream/7/master.m3u8?sid=nope", "alice-jwt", &[])
        .await;
    assert_eq!(gone.status, 410);
    assert_eq!(gone.json()["code"], "session_expired");
    assert_eq!(gone.json()["sid"], "nope");
    assert_eq!(
        e.get(
            &format!("/api/stream/7/master.m3u8?sid={sid}"),
            "bob-jwt",
            &[]
        )
        .await
        .status,
        403
    );
    assert_eq!(
        e.get("/api/stream/7/master.m3u8", "bob-jwt", &[])
            .await
            .status,
        410
    );
    // Without a sid the owner's latest session answers.
    assert_eq!(
        e.get("/api/stream/7/master.m3u8", "alice-jwt", &[])
            .await
            .status,
        200
    );

    let hb =
        |owner: &str, pos: f64| json!({ "ownerId": owner, "positionS": pos, "state": "playing" });
    let r = e
        .control(
            "POST",
            &format!("/v1/sessions/{sid}/heartbeat"),
            Some(hb("alice", 12.5)),
        )
        .await;
    assert_eq!(r.json()["sessionLost"], false);
    assert_eq!(
        e.control(
            "POST",
            &format!("/v1/sessions/{sid}/heartbeat"),
            Some(hb("bob", 1.0))
        )
        .await
        .status,
        403
    );
    let one = e
        .control("GET", &format!("/v1/sessions/{sid}"), None)
        .await
        .json();
    assert_eq!(
        (one["positionS"].as_f64(), one["state"].as_str()),
        (Some(12.5), Some("playing"))
    );
    let cmd = e
        .control(
            "POST",
            &format!("/v1/sessions/{sid}/command"),
            Some(json!({ "action": "pauseJob" })),
        )
        .await;
    assert_eq!(cmd.status, 409, "no job runs");

    assert_eq!(
        e.control("DELETE", &format!("/v1/sessions/{sid}"), None)
            .await
            .status,
        204
    );
    assert_eq!(
        e.control("DELETE", &format!("/v1/sessions/{sid}"), None)
            .await
            .status,
        204
    );
    let r = e
        .control(
            "POST",
            &format!("/v1/sessions/{sid}/heartbeat"),
            Some(hb("alice", 1.0)),
        )
        .await;
    assert_eq!(r.json()["sessionLost"], true);
    assert_eq!(
        e.control("GET", &format!("/v1/sessions/{sid}"), None)
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn revoke_ends_sessions_and_purges_the_resolver_cache() {
    let (e, file) = setup().await;
    let a = open(&e, &file, "alice").await;
    let b = open(&e, &file, "bob").await;
    let (sa, sb) = (
        a["sessionId"].as_str().unwrap(),
        b["sessionId"].as_str().unwrap(),
    );
    assert_eq!(
        e.get(
            &format!("/api/stream/7/master.m3u8?sid={sa}"),
            "alice-jwt",
            &[]
        )
        .await
        .status,
        200
    );
    assert_eq!(
        e.control("POST", "/v1/revoke", Some(json!({})))
            .await
            .status,
        400
    );
    let r = e
        .control("POST", "/v1/revoke", Some(json!({ "ownerId": "alice" })))
        .await;
    assert_eq!(r.json()["sessions"], 1);
    let before = e.stub.calls();
    let gone = e
        .get(
            &format!("/api/stream/7/master.m3u8?sid={sa}"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(gone.status, 410);
    assert_eq!(e.stub.calls(), before);
    // Without a sid the resolver is asked again, the grant having been purged.
    let none = e.get("/api/stream/7/master.m3u8", "alice-jwt", &[]).await;
    assert_eq!(none.status, 410);
    assert_eq!(e.stub.calls(), before + 1);
    assert_eq!(
        e.get(
            &format!("/api/stream/7/master.m3u8?sid={sb}"),
            "bob-jwt",
            &[]
        )
        .await
        .status,
        200
    );
    let r = e
        .control("POST", "/v1/revoke", Some(json!({ "mediaFileIds": [7] })))
        .await;
    assert_eq!(r.json()["sessions"], 1);
}

#[tokio::test]
async fn hello_lists_the_runtime_and_events_stream() {
    let (e, file) = setup().await;
    let hello = e.control("GET", "/v1/hello", None).await.json();
    for f in ["sessions", "serve", "events", "revoke"] {
        assert!(
            hello["features"].as_array().unwrap().iter().any(|x| x == f),
            "{f}"
        );
    }
    // SSE: open the stream, then cause an event.
    use http_body_util::BodyExt;
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build_http::<http_body_util::Empty<axum::body::Bytes>>();
    let req = axum::http::Request::get(format!("{}/v1/events", e.base))
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(http_body_util::Empty::new())
        .unwrap();
    let res = client.request(req).await.unwrap();
    assert_eq!(res.headers()["content-type"], "text/event-stream");
    let mut body = res.into_body();
    open(&e, &file, "alice").await;
    let frame = tokio::time::timeout(std::time::Duration::from_secs(60), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(frame.data_ref().unwrap()).into_owned();
    assert!(
        text.starts_with("event: SessionOpened\ndata: {\"type\":\"SessionOpened\""),
        "{text}"
    );
    assert_eq!(
        e.control("GET", "/v1/cache", None).await.json()["usedBytes"],
        0.0
    );
}

/// `egressBytes` of `GET /v1/node` and `bytesServed` of the session `sid`.
async fn egress(e: &Engine, sid: &str) -> (f64, f64) {
    let node = e.control("GET", "/v1/node", None).await.json();
    let s = e
        .control("GET", &format!("/v1/sessions/{sid}"), None)
        .await
        .json();
    (
        node["egressBytes"].as_f64().unwrap(),
        s["bytesServed"].as_f64().unwrap(),
    )
}

#[tokio::test]
async fn direct_play_bytes_count_per_session_and_in_total_but_not_the_speedtest() {
    let (e, file) = setup().await;
    let open = open(&e, &file, "alice").await;
    let sid = open["sessionId"].as_str().unwrap();
    assert_eq!(egress(&e, sid).await, (0.0, 0.0));
    let r = e
        .get(
            &format!("/api/stream/7?sid={sid}"),
            "alice-jwt",
            &[("range", "bytes=100-199")],
        )
        .await;
    assert_eq!((r.status, r.body.len()), (206, 100));
    assert_eq!(egress(&e, sid).await, (100.0, 100.0));
    // Without a sid the bytes are the engine's only.
    let full = e.get("/api/stream/7", "alice-jwt", &[]).await;
    assert_eq!(full.body.len(), 10_000);
    assert_eq!(egress(&e, sid).await, (10_100.0, 100.0));
    // The speed test is a probe of media id 0, which the stub grants like a file.
    e.stub.file(0, &file);
    let st = e.get("/api/speedtest?bytes=5000", "alice-jwt", &[]).await;
    assert_eq!((st.status, st.body.len()), (200, 5000));
    assert_eq!(egress(&e, sid).await, (10_100.0, 100.0));
}

#[tokio::test]
async fn head_and_refused_requests_add_nothing_to_the_session() {
    let (e, file) = setup().await;
    let sid = open(&e, &file, "alice").await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let url = format!("{}/api/stream/7?sid={sid}&token=alice-jwt", e.base);
    let head = http("HEAD", &url, &[], None).await;
    assert_eq!((head.status, head.body.len()), (200, 0));
    assert_eq!(egress(&e, &sid).await, (0.0, 0.0));
    // An unknown sid is 410 and another owner's credential 403: bodies of the engine, not the session.
    let gone = e
        .get(
            &format!("/api/stream/7?sid={}", "0".repeat(32)),
            "alice-jwt",
            &[],
        )
        .await;
    let other = e
        .get(&format!("/api/stream/7?sid={sid}"), "bob-jwt", &[])
        .await;
    assert_eq!((gone.status, other.status), (410, 403));
    let (total, served) = egress(&e, &sid).await;
    assert_eq!(served, 0.0);
    assert_eq!(total, (gone.body.len() + other.body.len()) as f64);
}

#[tokio::test]
async fn a_request_without_a_sid_is_the_engines_egress_not_the_latest_sessions() {
    let (e, file) = setup().await;
    let sid = open(&e, &file, "alice").await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let m = e.get("/api/stream/7/master.m3u8", "alice-jwt", &[]).await;
    assert_eq!(m.status, 200, "{}", m.text());
    assert_eq!(egress(&e, &sid).await, (m.body.len() as f64, 0.0));
}

#[tokio::test]
async fn a_counter_survives_the_tombstone_of_its_session() {
    let (e, file) =
        setup_with(json!({ "liveSessionTtlMs": 100, "sessionReviveTtlMs": 60000 })).await;
    let sid = open(&e, &file, "alice").await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let url = format!("/api/stream/7?sid={sid}");
    let range = [("range", "bytes=0-99")];
    assert_eq!(e.get(&url, "alice-jwt", &range).await.body.len(), 100);
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    e.rt.gc_tick().await;
    assert!(e.rt.peek(&sid).is_none(), "buried");
    assert_eq!(e.get(&url, "alice-jwt", &range).await.body.len(), 100);
    assert_eq!(egress(&e, &sid).await, (200.0, 200.0));
}

#[tokio::test]
async fn the_total_is_the_sum_of_the_sessions_and_what_names_none() {
    let (e, file) = setup().await;
    e.stub.grant("carol-jwt", "carol");
    let owners = ["alice", "bob", "carol"];
    let mut sids = vec![];
    for o in owners {
        let s = open(&e, &file, o).await;
        sids.push(s["sessionId"].as_str().unwrap().to_string());
    }
    let reads = owners.iter().zip(&sids).map(|(o, sid)| {
        let e = &e;
        async move {
            let mut n = 0;
            for i in 0..20u32 {
                let r = e
                    .get(
                        &format!("/api/stream/7?sid={sid}"),
                        &format!("{o}-jwt"),
                        &[("range", &format!("bytes=0-{}", 99 + i * 10))],
                    )
                    .await;
                n += r.body.len();
            }
            n
        }
    });
    let loose = async {
        let mut n = 0;
        for _ in 0..20 {
            n += e
                .get("/api/stream/7", "alice-jwt", &[("range", "bytes=0-49")])
                .await
                .body
                .len();
        }
        n
    };
    let (per, loose) = tokio::join!(futures_util::future::join_all(reads), loose);
    let mut sum = 0.0;
    for (sid, n) in sids.iter().zip(&per) {
        let (_, served) = egress(&e, sid).await;
        assert_eq!(served, *n as f64);
        sum += served;
    }
    let (total, _) = egress(&e, &sids[0]).await;
    assert_eq!(total, sum + loose as f64);
}

#[tokio::test]
async fn the_ffmpeg_version_is_read_through_the_proc_runner() {
    use fliks_engine::hw::probe_version;
    assert_eq!(
        probe_version(&fake("ver")).await.as_deref(),
        Some("7.1.1-fake")
    );
    assert_eq!(probe_version("/nonexistent/ffmpeg").await, None);
}

#[tokio::test]
async fn the_gateway_serves_the_data_plane_and_forwards_the_rest() {
    use fliks_engine::gateway::{RouteTable, Upstream};
    let (e, _) = setup().await;
    let up = Upstream::parse("http://127.0.0.1:9").unwrap();
    let gw = listen(fliks_engine::gateway::router(
        RouteTable::fliks(),
        up,
        Some(fliks_engine::serve::router(e.rt.clone())),
    ))
    .await;
    let r = http(
        "GET",
        &format!("{gw}/api/stream/7?token=alice-jwt"),
        &[("range", "bytes=0-9")],
        None,
    )
    .await;
    assert_eq!(r.status, 206);
    // The control plane is never public: `/v1/*` is forwarded (the upstream is down here).
    let v1 = http(
        "GET",
        &format!("{gw}/v1/hello"),
        &[("authorization", &format!("Bearer {TOKEN}"))],
        None,
    )
    .await;
    assert_eq!(v1.status, 502);
}

#[tokio::test]
async fn invalidate_and_cache_delete_remove_entries() {
    let (e, file) = setup().await;
    let mk = |owner: &str, id: u32, hash: &str| {
        let d = e.rt.cache.rung_dir(Some(owner), id, hash, "720p");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("seg-0000.m4s"), [1u8; 100]).unwrap();
    };
    mk("alice", 7, "aaaa");
    mk("bob", 7, "bbbb");
    mk("alice", 8, "cccc");
    mk("alice", 9, "dddd");
    // A session makes its own entry live: never deleted.
    let s = open(&e, &file, "alice").await;
    mk("alice", 7, s["profileHash"].as_str().unwrap());
    let c = e.control("GET", "/v1/cache", None).await.json();
    assert_eq!(c["entries"].as_array().unwrap().len(), 5);
    assert_eq!(c["usedBytes"], 500.0);
    assert_eq!(
        c["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["live"] == true)
            .count(),
        1
    );
    let d = e
        .control("DELETE", "/v1/cache?mediaFileId=8", None)
        .await
        .json();
    assert_eq!(d["removed"], 1);
    let d = e
        .control("DELETE", "/v1/cache?ownerId=alice&mediaFileId=7", None)
        .await
        .json();
    assert_eq!(d["removed"], 1, "the live entry stays");
    let i = e
        .control("POST", "/v1/invalidate", Some(json!({ "mediaFileId": 7 })))
        .await
        .json();
    assert_eq!(
        (i["jobs"].as_u64(), i["cacheEntries"].as_u64()),
        (Some(0), Some(2))
    );
    let left = e.control("GET", "/v1/cache", None).await.json();
    assert_eq!(left["entries"].as_array().unwrap().len(), 1);
    assert_eq!(left["entries"][0]["mediaFileId"], 9);
    // Sessions survive an invalidation.
    assert_eq!(
        e.control("GET", "/v1/sessions", None)
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

/// A session opened between the sweep's choice and its removal keeps its directory.
#[tokio::test]
async fn an_eviction_skips_what_became_live() {
    let (e, file) = setup().await;
    let s = open(&e, &file, "alice").await;
    let hash = s["profileHash"].as_str().unwrap();
    let live = e.rt.cache.entry_dir(Some("alice"), 7, hash);
    let idle = e.rt.cache.entry_dir(Some("alice"), 8, hash);
    for d in [&live, &idle] {
        std::fs::create_dir_all(d).unwrap();
    }
    assert_eq!(e.rt.evict(vec![live.clone(), idle.clone()]).await, 1);
    assert!(live.exists() && !idle.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_refused_path_never_reaches_ffprobe() {
    use std::os::unix::fs::PermissionsExt;
    let tools = temp_dir("probe-log");
    let (script, log) = (tools.join("ffprobe"), tools.join("calls"));
    let text = format!("#!/bin/sh\necho \"$@\" >> {}\n", log.display());
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let e = engine_with_tools(
        host(
            fliks_engine_core::api::HwAccel::None,
            "/dev/dri/renderD128",
            "signal",
        ),
        &ffmpeg(),
        script.to_str().unwrap(),
        "fpcalc",
        json!({}),
    )
    .await;
    // No rotation: the open asks ffprobe for it.
    let mut info: fliks_engine_core::api::MediaInfo = serde_json::from_value(info()).unwrap();
    info.video[0].rotation = None;
    let calls = || std::fs::read_to_string(&log).unwrap_or_default();
    let r = e
        .try_open(7, "rel.mkv".as_ref(), &info, "alice", json!({}))
        .await;
    assert_eq!((r.status, calls()), (400, String::new()), "{}", r.text());
    e.try_open(7, &tools.join("abs.mkv"), &info, "alice", json!({}))
        .await;
    assert!(calls().contains("abs.mkv"), "an absolute one is probed");
}

#[tokio::test]
async fn dolby_vision_remux_carries_its_codec_strings() {
    let (e, file) = setup().await;
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/decide");
    for (name, codecs, supplemental) in [
        (
            "safari-tvos-dv-p81-mp4-cpu-auto",
            None,
            Some("dvh1.08.06/db1p"),
        ),
        ("safari-tvos-dv-p5-mp4-cpu-auto", Some("dvh1.05.06"), None),
    ] {
        let fx: Value = serde_json::from_str(
            &std::fs::read_to_string(fixtures.join(format!("{name}.json"))).unwrap(),
        )
        .unwrap();
        let mut decide = fx["input"].clone();
        decide["media"]["mediaFileId"] = json!(7);
        decide["media"]["path"] = json!(file);
        let r = e
            .control(
                "POST",
                "/v1/sessions",
                Some(json!({ "decide": decide, "ownerId": "alice" })),
            )
            .await;
        assert_eq!(r.status, 200, "{}", r.text());
        let s = r.json();
        assert_eq!(
            s["decision"]["response"]["playMethod"], "DirectStream",
            "{name}"
        );
        assert_eq!(s["decision"]["response"]["dolbyVision"], true, "{name}");
        assert_eq!(s["qoePipeline"]["source"]["hdr"], "DV", "{name}");
        assert!(
            s["qoePipeline"]["output"].is_null(),
            "{name}: not re-encoded"
        );
        assert!(s["playbackClockOffsetS"].is_number(), "{name}");
        let sid = s["sessionId"].as_str().unwrap();
        let m = e
            .get(
                &format!("/api/stream/7/master.m3u8?sid={sid}&remux=1"),
                "alice-jwt",
                &[],
            )
            .await
            .text();
        let line = m
            .lines()
            .find(|l| l.contains("NAME=\"remux\""))
            .unwrap_or_default();
        match supplemental {
            Some(sup) => assert!(
                line.contains(&format!("SUPPLEMENTAL-CODECS=\"{sup}\"")) && line.contains("hvc1"),
                "{name}: {line}"
            ),
            None => assert!(!line.contains("SUPPLEMENTAL-CODECS"), "{name}: {line}"),
        }
        if let Some(c) = codecs {
            assert!(
                line.contains(&format!("CODECS=\"{c}")) && line.contains("VIDEO-RANGE=PQ"),
                "{name}: {line}"
            );
        }
    }
}

const SID_ROUTES: [&str; 8] = [
    "master.m3u8",
    "720p/index.m3u8",
    "720p/init.mp4",
    "720p/seg-0.m4s",
    "audio/1/index.m3u8",
    "audio/1/seg-0.m4s",
    "iframe/index.m3u8",
    "subtitles/embedded/2/index.m3u8",
];

/// Every sid-bound route answers 410 with the host down and no resolver call.
async fn assert_all_gone(e: &Engine, sid: &str) {
    e.stub.set_down(true);
    let before = e.stub.calls();
    for r in SID_ROUTES {
        let res = e
            .get(&format!("/api/stream/7/{r}?sid={sid}"), "carol-jwt", &[])
            .await;
        assert_eq!(res.status, 410, "{r}");
        assert_eq!(res.json()["code"], "session_expired", "{r}");
    }
    assert_eq!(e.stub.calls(), before);
}

#[tokio::test]
async fn a_deleted_sid_answers_410_on_every_route() {
    let (e, file) = setup().await;
    let s = open(&e, &file, "alice").await;
    let sid = s["sessionId"].as_str().unwrap();
    let d = e
        .control("DELETE", &format!("/v1/sessions/{sid}"), None)
        .await;
    assert_eq!(d.status, 204);
    assert_all_gone(&e, sid).await;
}

#[tokio::test]
async fn revoking_a_credential_drops_its_cached_answers_and_no_session() {
    let (e, file) = setup().await;
    let s = open(&e, &file, "alice").await;
    let sid = s["sessionId"].as_str().unwrap();
    let play = format!("/api/stream/7/master.m3u8?sid={sid}");
    // A grant stays cached after the host forgot it, a denial after the host learned it.
    assert_eq!(e.get(&play, "alice-jwt", &[]).await.status, 200);
    e.stub.owners.lock().unwrap().remove("alice-jwt");
    assert_eq!(e.get("/api/stream/7", "late-jwt", &[]).await.status, 403);
    e.stub.grant("late-jwt", "alice");
    assert_eq!(e.get(&play, "alice-jwt", &[]).await.status, 200);
    assert_eq!(e.get("/api/stream/7", "late-jwt", &[]).await.status, 403);
    for cred in ["alice-jwt", "late-jwt"] {
        let r = e
            .control("POST", "/v1/revoke", Some(json!({ "credential": cred })))
            .await;
        assert_eq!((r.status, r.json()["sessions"].as_u64()), (200, Some(0)));
    }
    assert_eq!(e.get(&play, "alice-jwt", &[]).await.status, 403);
    assert_eq!(e.get("/api/stream/7", "late-jwt", &[]).await.status, 200);
    // The session itself was never touched: once the denial is revoked too, it plays again.
    e.stub.grant("alice-jwt", "alice");
    e.control(
        "POST",
        "/v1/revoke",
        Some(json!({ "credential": "alice-jwt" })),
    )
    .await;
    assert_eq!(e.get(&play, "alice-jwt", &[]).await.status, 200);
}

#[tokio::test]
async fn a_revoked_sid_answers_410_on_every_route() {
    let (e, file) = setup().await;
    let s = open(&e, &file, "alice").await;
    let sid = s["sessionId"].as_str().unwrap();
    let body = json!({ "ownerId": "alice" });
    assert_eq!(
        e.control("POST", "/v1/revoke", Some(body)).await.json()["sessions"],
        1
    );
    assert_all_gone(&e, sid).await;
}

#[tokio::test]
async fn an_expired_sid_past_the_revive_window_answers_410() {
    let (e, file) = setup_with(json!({ "liveSessionTtlMs": 100, "sessionReviveTtlMs": 100 })).await;
    let s = open(&e, &file, "alice").await;
    let sid = s["sessionId"].as_str().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    e.rt.gc_tick().await;
    assert_all_gone(&e, sid).await;
}

#[tokio::test]
async fn a_revivable_expired_sid_keeps_serving() {
    let (e, file) =
        setup_with(json!({ "liveSessionTtlMs": 100, "sessionReviveTtlMs": 60000 })).await;
    let s = open(&e, &file, "alice").await;
    let sid = s["sessionId"].as_str().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    e.rt.gc_tick().await;
    assert!(e.rt.peek(sid).is_none());
    let m = e
        .get(
            &format!("/api/stream/7/master.m3u8?sid={sid}"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(m.status, 200);
}

#[tokio::test]
async fn only_a_grant_or_the_owners_heartbeat_revives_an_expired_sid() {
    let (e, file) =
        setup_with(json!({ "liveSessionTtlMs": 100, "sessionReviveTtlMs": 60000 })).await;
    let sid = open(&e, &file, "alice").await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    e.rt.gc_tick().await;
    assert!(e.rt.peek(&sid).is_none());
    // Host down, a credential nobody granted: the file keeps playing, the session stays buried.
    e.stub.set_down(true);
    let url = format!("/api/stream/7/master.m3u8?sid={sid}");
    e.get(&url, "mallory-jwt", &[]).await;
    assert!(e.rt.peek(&sid).is_none());
    e.stub.set_down(false);
    // Another owner's heartbeat is refused and revives nothing.
    let hb = json!({ "ownerId": "bob", "positionS": 1.0, "state": "playing" });
    let r = e
        .control("POST", &format!("/v1/sessions/{sid}/heartbeat"), Some(hb))
        .await;
    assert_eq!(r.status, 403);
    assert!(e.rt.peek(&sid).is_none());
    // A granted request brings it back.
    assert_eq!(e.get(&url, "alice-jwt", &[]).await.status, 200);
    assert!(e.rt.peek(&sid).is_some());
}

#[tokio::test]
async fn a_playback_run_below_the_free_space_floor_answers_503_and_spawns_nothing() {
    let (e, file) = setup().await;
    let mut config = e.control("GET", "/v1/config", None).await.json();
    config["revision"] = json!(2);
    config["streaming"]["jobMinFreeBytes"] = json!(1e18);
    assert_eq!(
        e.control("PUT", "/v1/config", Some(config)).await.status,
        200
    );
    let sid = open(&e, &file, "alice").await["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let r = e
        .get(
            &format!("/api/stream/7/720p/init.mp4?sid={sid}"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(r.status, 503, "{}", r.text());
    assert_eq!(r.header("retry-after").as_deref(), Some("2"));
    assert!(
        !r.text().contains(&e.root.to_string_lossy().to_string()),
        "no path in the body"
    );
    assert!(e.ffmpeg_pids().is_empty());
}

async fn replacing(e: &Engine, file: &std::path::Path, owner: &str, old: &str) -> Value {
    let info = serde_json::from_value(info()).unwrap();
    e.open(7, file, &info, owner, json!({ "replaces": old }))
        .await
}

async fn beat(e: &Engine, sid: &str, owner: &str) -> Value {
    let hb = json!({ "ownerId": owner, "positionS": 1.0, "state": "playing" });
    e.control("POST", &format!("/v1/sessions/{sid}/heartbeat"), Some(hb))
        .await
        .json()
}

#[tokio::test]
async fn replaces_retires_the_old_session_and_keeps_the_hash() {
    let (e, file) = setup().await;
    let old = open(&e, &file, "alice").await;
    let old_sid = old["sessionId"].as_str().unwrap();
    let sibling = open(&e, &file, "alice").await;
    assert!(sibling["profileHash"].as_str().unwrap().contains("~i"));
    e.control(
        "DELETE",
        &format!("/v1/sessions/{}", sibling["sessionId"].as_str().unwrap()),
        None,
    )
    .await;
    let new = replacing(&e, &file, "alice", old_sid).await;
    assert_eq!(new["profileHash"], old["profileHash"]);
    assert!(e.rt.peek(old_sid).is_none());
    assert!(e.rt.peek(new["sessionId"].as_str().unwrap()).is_some());
    assert_eq!(beat(&e, old_sid, "alice").await["sessionLost"], true);
}

#[tokio::test]
async fn a_refused_open_keeps_the_session_it_replaces() {
    let (e, file) = setup().await;
    let info = serde_json::from_value(info()).unwrap();
    let mut sids = vec![];
    for key in ["tv", "phone", "tab"] {
        let s = e
            .open(7, &file, &info, "alice", json!({ "deviceKey": key }))
            .await;
        sids.push(s["sessionId"].as_str().unwrap().to_owned());
    }
    // Without the tv's session two devices remain: a third is refused, the tv's session lives on.
    let extra = json!({ "deviceKey": "pc", "ownerLimit": 2, "replaces": sids[0] });
    let r = e.try_open(7, &file, &info, "alice", extra).await;
    assert_eq!(r.status, 409, "{}", r.text());
    assert_eq!(r.json()["code"], "owner_at_capacity");
    assert!(sids.iter().all(|s| e.rt.peek(s).is_some()));
    // Under the limit the replaced session is retired.
    let extra = json!({ "deviceKey": "pc", "ownerLimit": 3, "replaces": sids[0] });
    let r = e.try_open(7, &file, &info, "alice", extra).await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(e.rt.peek(&sids[0]).is_none());
}

#[tokio::test]
async fn replaces_an_unknown_sid_is_a_plain_open() {
    let (e, file) = setup().await;
    let s = replacing(&e, &file, "alice", "deadbeef").await;
    assert!(e.rt.peek(s["sessionId"].as_str().unwrap()).is_some());
}

#[tokio::test]
async fn replaces_another_owners_sid_leaves_it_alone() {
    let (e, file) = setup().await;
    let bob = open(&e, &file, "bob").await;
    let bob_sid = bob["sessionId"].as_str().unwrap();
    let s = replacing(&e, &file, "alice", bob_sid).await;
    assert!(e.rt.peek(bob_sid).is_some());
    assert!(e.rt.peek(s["sessionId"].as_str().unwrap()).is_some());
    assert_eq!(beat(&e, bob_sid, "bob").await["sessionLost"], false);
}

#[tokio::test]
async fn a_heartbeat_racing_a_replace_never_revives_the_old_sid() {
    let (e, file) = setup().await;
    for _ in 0..10 {
        let old = open(&e, &file, "alice").await;
        let old_sid = old["sessionId"].as_str().unwrap();
        let (_, new) = tokio::join!(
            beat(&e, old_sid, "alice"),
            replacing(&e, &file, "alice", old_sid)
        );
        assert_eq!(beat(&e, old_sid, "alice").await["sessionLost"], true);
        assert!(e.rt.peek(new["sessionId"].as_str().unwrap()).is_some());
        e.control("POST", "/v1/revoke", Some(json!({ "ownerId": "alice" })))
            .await;
    }
}

fn direct_client() -> Value {
    json!({ "device": {
        "directPlayProfiles": [{ "containers": ["mkv"], "videoCodecs": ["h264", ""], "audioCodecs": ["aac"] }],
        "rejectCopy": false, "deviceType": "desktop",
    } })
}

async fn direct_sid(e: &Engine, file: &std::path::Path) -> String {
    let info = serde_json::from_value(info()).unwrap();
    let s = e.open(7, file, &info, "alice", direct_client()).await;
    assert_eq!(s["decision"]["response"]["playMethod"], "DirectPlay", "{s}");
    s["sessionId"].as_str().unwrap().to_owned()
}

async fn state(e: &Engine, sid: &str, state: &str) {
    let hb = json!({ "ownerId": "alice", "positionS": 1.0, "state": state });
    e.control("POST", &format!("/v1/sessions/{sid}/heartbeat"), Some(hb))
        .await;
}

async fn beat_ms(e: &Engine, sid: &str) -> f64 {
    let one = e
        .control("GET", &format!("/v1/sessions/{sid}"), None)
        .await
        .json();
    one["lastBeatMs"].as_f64().unwrap()
}

const STALE_MS: i64 = fliks_engine::runtime::HOLD_WINDOW_MS + 1_000;

#[tokio::test]
async fn a_live_video_session_holds_on_its_beats_until_silent_paused_or_gone() {
    let (e, file) = setup().await;
    let sid = direct_sid(&e, &file).await;
    assert!(e.rt.slots.held(), "an open session holds");
    e.rt.age_beats(30_000);
    e.rt.refresh_hold();
    assert!(e.rt.slots.held(), "inside the window");
    e.rt.age_beats(STALE_MS - 30_000);
    e.rt.refresh_hold();
    assert!(!e.rt.slots.held(), "silent for the window");
    state(&e, &sid, "playing").await;
    assert!(e.rt.slots.held(), "a beat holds again");
    state(&e, &sid, "paused").await;
    assert!(!e.rt.slots.held());
    state(&e, &sid, "playing").await;
    assert!(e.rt.slots.held());
    e.control("DELETE", &format!("/v1/sessions/{sid}"), None)
        .await;
    assert!(!e.rt.slots.held(), "an ended session releases at once");
}

#[tokio::test]
async fn a_stale_hold_drops_on_the_housekeeping_tick() {
    let (e, file) = setup().await;
    direct_sid(&e, &file).await;
    e.rt.age_beats(STALE_MS);
    assert!(e.rt.slots.held(), "nothing re-evaluated yet");
    e.rt.throttle_tick().await;
    assert!(!e.rt.slots.held());
}

#[tokio::test]
async fn a_head_and_a_download_do_not_refresh_the_session_beat() {
    let (e, file) = setup().await;
    let sid = direct_sid(&e, &file).await;
    let before = beat_ms(&e, &sid).await;
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    e.get(
        &format!("/api/stream/7?sid={sid}&download=1"),
        "alice-jwt",
        &[],
    )
    .await;
    http(
        "HEAD",
        &format!("{}/api/stream/7?sid={sid}&token=alice-jwt", e.base),
        &[],
        None,
    )
    .await;
    assert_eq!(beat_ms(&e, &sid).await, before);
    e.get(&format!("/api/stream/7?sid={sid}"), "alice-jwt", &[])
        .await;
    assert!(beat_ms(&e, &sid).await > before, "a ranged read does");
}

#[tokio::test]
async fn a_direct_play_or_hls_request_refreshes_the_hold_of_a_silent_session() {
    let (e, file) = setup().await;
    let sid = direct_sid(&e, &file).await;
    let tc = open(&e, &file, "alice").await["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    for (what, path) in [
        ("a ranged read", format!("/api/stream/7?sid={sid}")),
        ("a playlist", format!("/api/stream/7/master.m3u8?sid={tc}")),
    ] {
        e.rt.age_beats(STALE_MS);
        e.rt.refresh_hold();
        assert!(!e.rt.slots.held());
        e.get(&path, "alice-jwt", &[]).await;
        assert!(e.rt.slots.held(), "{what} touches the session");
    }
}

#[tokio::test]
async fn a_remux_request_refreshes_the_hold_of_a_silent_session() {
    let (e, file) = setup().await;
    let info = serde_json::from_value(info()).unwrap();
    let client = json!({ "device": {
        "directPlayProfiles": [{ "containers": ["mp4"], "videoCodecs": ["h264"], "audioCodecs": ["aac"] }],
        "rejectCopy": false, "deviceType": "desktop",
    } });
    let s = e.open(7, &file, &info, "alice", client).await;
    assert_eq!(
        s["decision"]["response"]["playMethod"], "DirectStream",
        "{s}"
    );
    let sid = s["sessionId"].as_str().unwrap().to_owned();
    e.rt.age_beats(STALE_MS);
    e.rt.refresh_hold();
    assert!(!e.rt.slots.held());
    e.get(
        &format!("/api/stream/7/master.m3u8?sid={sid}"),
        "alice-jwt",
        &[],
    )
    .await;
    assert!(e.rt.slots.held());
}

#[tokio::test]
async fn a_pinned_download_session_never_holds() {
    let (e, file) = setup().await;
    let info = serde_json::from_value(info()).unwrap();
    let mut client = direct_client();
    client["pinned"] = json!(true);
    let s = e.open(7, &file, &info, "alice", client).await;
    let sid = s["sessionId"].as_str().unwrap().to_owned();
    assert!(!e.rt.slots.held(), "an offline download is no playback");
    e.get(
        &format!("/api/stream/7/master.m3u8?sid={sid}"),
        "alice-jwt",
        &[],
    )
    .await;
    assert!(!e.rt.slots.held());
}

#[tokio::test]
async fn a_transcode_holds_and_an_audio_only_session_does_not() {
    let (e, file) = setup().await;
    open(&e, &file, "alice").await;
    assert!(e.rt.slots.held(), "a transcode reads the same disk");
    let (e, file) = setup().await;
    let mut audio = info();
    audio["video"] = json!([]);
    let audio = serde_json::from_value(audio).unwrap();
    e.open(7, &file, &audio, "alice", direct_client()).await;
    assert!(!e.rt.slots.held(), "audio-only");
}

#[tokio::test]
async fn conversion_off_refuses_a_film_and_leaves_copies_and_sound_alone() {
    let (e, file) = setup().await;
    let mut config = e.control("GET", "/v1/config", None).await.json();
    config["revision"] = json!(2);
    config["streaming"]["videoConversionMaxHeight"] = json!(0);
    let put = e.control("PUT", "/v1/config", Some(config)).await;
    assert_eq!(put.status, 200, "{}", put.text());

    let film = serde_json::from_value(info()).unwrap();
    let r = e.try_open(7, &file, &film, "alice", json!({})).await;
    assert_eq!(r.status, 409, "{}", r.text());
    assert_eq!(r.json()["code"], "video_conversion_off");

    let remux = json!({ "device": { "rejectCopy": false, "directPlayProfiles":
        [{ "containers": ["mp4"], "videoCodecs": ["h264"], "audioCodecs": ["aac"] }] } });
    let s = e.open(7, &file, &film, "alice", remux).await;
    assert_eq!(s["decision"]["response"]["playMethod"], "DirectStream");
    let variant = |sid: &Value, q: &str| {
        format!("/api/stream/7/{q}/index.m3u8?sid={}", sid.as_str().unwrap())
    };
    let rung = e
        .get(&variant(&s["sessionId"], "480p"), "alice-jwt", &[])
        .await;
    assert_eq!(rung.status, 403, "{}", rung.text());

    let mut audio = info();
    audio["video"] = json!([]);
    audio["audio"][0]["codec"] = json!("flac");
    let audio = serde_json::from_value(audio).unwrap();
    let s = e.open(7, &file, &audio, "alice", json!({})).await;
    assert_eq!(s["decision"]["response"]["playMethod"], "Transcode");
    let rung = e
        .get(&variant(&s["sessionId"], "480p"), "alice-jwt", &[])
        .await;
    assert_eq!(rung.status, 200, "{}", rung.text());
}

/// An engine whose runs write nothing until told to, on a ten minute film.
async fn held(extra: Value) -> (Engine, String) {
    held_film(extra, |_| {}).await
}

async fn held_film(extra: Value, change: impl FnOnce(&mut Value)) -> (Engine, String) {
    let e = engine_with(
        host(
            fliks_engine_core::api::HwAccel::None,
            "/dev/dri/renderD128",
            "signal",
        ),
        &fake("held"),
        json!({}),
    )
    .await;
    let file = e.root.join("movie.mkv");
    std::fs::write(&file, b"x").unwrap();
    e.stub.file(7, &file);
    e.stub.grant("alice-jwt", "alice");
    let mut film = info();
    film["durationSeconds"] = json!(600.0);
    change(&mut film);
    let film = serde_json::from_value(film).unwrap();
    let s = e.open(7, &file, &film, "alice", extra).await;
    let sid = s["sessionId"].as_str().unwrap().to_string();
    (e, sid)
}

#[tokio::test]
async fn a_run_gives_its_first_segment_away_before_it_is_moved() {
    let (e, sid) = held(json!({ "device": { "useTs": true } })).await;
    let key = e.rt.peek(&sid).unwrap().key(JobKind::Main);
    let get = |n| {
        let path = format!("/api/stream/7/720p/seg-{n:04}.ts?sid={sid}");
        let e = &e;
        async move { e.get(&path, "alice-jwt", &[]).await }
    };
    let start = || e.rt.job(&key).map(|j| j.start_segment);
    let far = async {
        until("the run", 30, || start() == Some(10)).await;
        // Past the hand-over's limit the far reader is told to come back, and the run stays.
        assert_eq!(get(60).await.status, 503);
        assert_eq!(start(), Some(10));
        std::fs::write(e.rt.job(&key).unwrap().dir.join("go"), "").unwrap();
        // As a player: a 503 is asked again.
        until_async("the far segment", 30, || async {
            get(60).await.status == 200
        })
        .await;
    };
    let (near, ()) = tokio::join!(get(10), far);
    assert_eq!(near.status, 200, "{}", near.text());
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_remux_run_is_not_moved_while_its_first_segment_is_awaited() {
    let device = json!({ "device": { "rejectCopy": false, "directPlayProfiles":
        [{ "containers": ["mp4"], "videoCodecs": ["h264"], "audioCodecs": ["aac"] }] } });
    let (e, sid) = held(device).await;
    let key = e.rt.peek(&sid).unwrap().key(JobKind::Remux);
    let get = |n| {
        let path = format!("/api/stream/7/remux/seg-{n:04}.m4s?sid={sid}");
        let e = &e;
        async move { e.get(&path, "alice-jwt", &[]).await }
    };
    let start = || e.rt.job(&key).map(|j| j.start_segment);
    let far = async {
        until("the run", 30, || start() == Some(10)).await;
        assert_eq!(get(60).await.status, 503);
        assert_eq!(start(), Some(10));
    };
    tokio::select! {
        near = get(10) => panic!("answered {}", near.status),
        () = far => {}
    }
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_remux_run_in_a_short_tail_is_not_restarted_by_a_second_request() {
    let device = json!({ "device": { "rejectCopy": false, "directPlayProfiles":
        [{ "containers": ["mp4"], "videoCodecs": ["h264"], "audioCodecs": ["aac"] }] } });
    // The sound stops 20 s before the 600 s film: a run starts no later than segment 193.
    let (e, sid) = held_film(device, |film| film["audio"][0]["endSeconds"] = json!(580.0)).await;
    let key = e.rt.peek(&sid).unwrap().key(JobKind::Remux);
    let get = |n| {
        let path = format!("/api/stream/7/remux/seg-{n:04}.m4s?sid={sid}");
        let e = &e;
        async move { e.get(&path, "alice-jwt", &[]).await }
    };
    let beside = async {
        until("the run", 30, || e.rt.job(&key).is_some()).await;
        let run = e.rt.job(&key).unwrap();
        assert_eq!(run.start_segment, 193);
        let _ = tokio::time::timeout(Duration::from_secs(1), get(198)).await;
        assert!(Arc::ptr_eq(&run, &e.rt.job(&key).unwrap()));
    };
    tokio::select! {
        first = get(199) => panic!("answered {}", first.status),
        () = beside => {}
    }
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_transcode_in_a_short_tail_is_not_restarted_past_its_latest_start() {
    let e = engine_with(
        host(
            fliks_engine_core::api::HwAccel::None,
            "/dev/dri/renderD128",
            "signal",
        ),
        &fake("held"),
        json!({}),
    )
    .await;
    let mut config = e.control("GET", "/v1/config", None).await.json();
    config["revision"] = json!(2);
    config["streaming"]["segmentDuration"] = json!(2);
    let put = e.control("PUT", "/v1/config", Some(config)).await;
    assert_eq!(put.status, 200, "{}", put.text());
    let file = e.root.join("movie.mkv");
    std::fs::write(&file, b"x").unwrap();
    e.stub.file(7, &file);
    e.stub.grant("alice-jwt", "alice");
    // The sound stops 30 s before the picture: a run starts no later than segment 34 of 50.
    let mut film = info();
    film["durationSeconds"] = json!(100.9);
    film["audio"][0]["endSeconds"] = json!(70.95);
    let film = serde_json::from_value(film).unwrap();
    let ts = json!({ "device": { "useTs": true } });
    let s = e.open(7, &file, &film, "alice", ts).await;
    let sid = s["sessionId"].as_str().unwrap().to_string();
    let key = e.rt.peek(&sid).unwrap().key(JobKind::Main);
    let path = format!("/api/stream/7/720p/seg-0050.ts?sid={sid}");
    let start = || e.rt.job(&key).map(|j| j.start_segment);
    tokio::select! {
        first = e.get(&path, "alice-jwt", &[]) => panic!("answered {}", first.status),
        () = until("the run", 30, || start() == Some(34)) => {}
    }
    let run = e.rt.job(&key).unwrap();
    // The server drops the first reader once it sees its connection closed.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let again = e.get(&path, "alice-jwt", &[]);
    let _ = tokio::time::timeout(Duration::from_secs(1), again).await;
    assert!(Arc::ptr_eq(&run, &e.rt.job(&key).unwrap()));
    e.rt.shutdown().await;
}
