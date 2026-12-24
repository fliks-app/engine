//! Live TV against the `fake-ffmpeg` test binary in `live` mode (no real ffmpeg): it stands in for
//! ffprobe and writes segments and a playlist the upstream URL shapes (`fail`, `dies`, `stall`,
//! `slowts`, `hevc`, `av1`, `10bit`, `gpudies`, `gpuhangs`, `gpurefuses`, `badchain`, `noprobe`).
//! Spec: `docs/spec/live.md`.
mod runtime_common;
use axum::{Router, body::Body, routing::get};
use fliks_engine_core::api::{EngineEvent, HwAccel};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use runtime_common::*;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

async fn live_engine(lifetime: Value, livetv: Value) -> Engine {
    let cpu = host(HwAccel::None, "/dev/dri/renderD128", "signal");
    live_engine_on(cpu, lifetime, livetv).await
}

/// `live_engine` on `hw`.
async fn live_engine_on(hw: Arc<fliks_engine::hw::Hw>, lifetime: Value, livetv: Value) -> Engine {
    let fake = fake("live");
    let e = engine_with_tools(hw, &fake, &fake, &fake, lifetime).await;
    let mut config = e.control("GET", "/v1/config", None).await.json();
    config["revision"] = json!(2);
    config["livetv"] = livetv;
    assert_eq!(
        e.control("PUT", "/v1/config", Some(config)).await.status,
        200
    );
    e.stub.grant("alice-jwt", "alice");
    e.stub.grant("bob-jwt", "bob");
    e
}

fn upstream(url: &str, priority: i32) -> Value {
    json!({ "url": url, "priority": priority, "probedVideoCodec": "h264", "probedContainer": "mpegts" })
}

fn open_req(channel: &str, upstreams: Vec<Value>, caps: Value, owner: &str, token: &str) -> Value {
    json!({ "channelId": channel, "upstreams": upstreams, "caps": caps, "ownerId": owner,
        "capacityToken": token, "tags": { "device": "tv" } })
}

async fn open(e: &Engine, body: Value) -> Value {
    let r = e.control("POST", "/v1/live", Some(body)).await;
    assert_eq!(r.status, 200, "{}", r.text());
    r.json()
}

fn sid(v: &Value) -> String {
    v["sessionId"].as_str().unwrap().into()
}

fn live_dirs(e: &Engine) -> Vec<PathBuf> {
    std::fs::read_dir(e.root.join("live"))
        .map(|d| d.map(|e| e.unwrap().path()).collect())
        .unwrap_or_default()
}

/// The argv of every run the fake ffmpeg saw in the one live directory.
fn runs(e: &Engine) -> Vec<Vec<String>> {
    let dirs = live_dirs(e);
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    std::fs::read_to_string(dirs[0].join("argv.log"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn attempt(e: &EngineEvent) -> Option<(u32, Option<&str>)> {
    match e {
        EngineEvent::LiveAttempt {
            upstream, error, ..
        } => Some((*upstream, error.as_deref())),
        _ => None,
    }
}

#[tokio::test]
async fn remux_window_is_served_and_shared() {
    let e = live_engine(json!({}), json!({ "channelIdleSeconds": 0 })).await;
    let mut rx = e.rt.events.subscribe();
    let a = open(
        &e,
        open_req(
            "1",
            vec![upstream("http://up/a", 0)],
            json!({}),
            "alice",
            "tok-1",
        ),
    )
    .await;
    let s = sid(&a);
    assert_eq!(a["mode"], "remux");
    assert_eq!(
        a["playPath"],
        format!("/api/livetv/sessions/{s}/index.m3u8")
    );
    assert_eq!(
        (a["upstream"].clone(), a["capacityToken"].clone()),
        (json!(0), json!("tok-1"))
    );
    assert_eq!(
        (a["dvrWindowSeconds"].clone(), a["segmentSeconds"].clone()),
        (json!(900.0), json!(2.0))
    );
    assert_eq!(a["qoePipeline"]["source"]["codec"], "h264");
    assert!(a["qoePipeline"]["encode"].is_null());

    let r = e
        .get(
            &format!("/api/livetv/sessions/{s}/index.m3u8"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(
        r.header("content-type").as_deref(),
        Some("application/vnd.apple.mpegurl")
    );
    assert_eq!(r.header("cache-control").as_deref(), Some("no-store"));
    assert_eq!(
        r.header("access-control-allow-origin").as_deref(),
        Some("*")
    );
    assert!(
        r.text()
            .contains("#EXT-X-MAP:URI=\"init.mp4?token=alice-jwt\""),
        "{}",
        r.text()
    );
    assert!(
        r.text().contains("\nseg-00000.m4s?token=alice-jwt\n"),
        "{}",
        r.text()
    );
    let call = e.stub.calls.lock().unwrap().last().cloned().unwrap();
    assert_eq!(serde_json::to_value(&call).unwrap()["mediaId"], json!(s));
    assert_eq!(serde_json::to_value(&call).unwrap()["purpose"], "live");

    let seg = |name: &str| format!("/api/livetv/sessions/{s}/{name}");
    let r = e.get(&seg("init.mp4"), "alice-jwt", &[]).await;
    assert_eq!(
        (r.status, r.header("content-type").as_deref()),
        (200, Some("video/mp4"))
    );
    let r = e.get(&seg("seg-00000.m4s"), "alice-jwt", &[]).await;
    assert_eq!((r.status, r.text().as_str()), (200, "segment 0"));
    assert_eq!(
        r.header("cache-control").as_deref(),
        Some("public, max-age=0")
    );
    let r = e
        .get(
            &seg("seg-00000.m4s"),
            "alice-jwt",
            &[("range", "bytes=0-6")],
        )
        .await;
    assert_eq!((r.status, r.text().as_str()), (206, "segment"));
    let r = e.get(&seg("seg-0.m4s"), "alice-jwt", &[]).await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["message"], "Invalid segment name: seg-0.m4s");
    let r = e.get(&seg("seg-99999.m4s"), "alice-jwt", &[]).await;
    assert_eq!(
        r.json(),
        json!({ "statusCode": 404, "message": "Live TV segment not found", "error": "Not Found" })
    );
    let r = e
        .get("/api/livetv/sessions/nope/index.m3u8", "alice-jwt", &[])
        .await;
    assert_eq!(
        r.json(),
        json!({ "statusCode": 404, "message": "Live TV session not found", "error": "Not Found" })
    );
    let calls = e.stub.calls();
    e.get("/api/livetv/sessions/nope/seg-00000.m4s", "alice-jwt", &[])
        .await;
    assert_eq!(e.stub.calls(), calls, "an unknown sid asks no resolver");
    // Another user holding the sid.
    let r = e
        .get(
            &format!("/api/livetv/sessions/{s}/index.m3u8"),
            "bob-jwt",
            &[],
        )
        .await;
    assert_eq!(r.status, 403);

    // A second viewer joins: no new upstream, the first open's hold.
    let b = open(
        &e,
        open_req(
            "1",
            vec![upstream("http://up/a", 0)],
            json!({}),
            "bob",
            "tok-2",
        ),
    )
    .await;
    assert_eq!(b["capacityToken"], "tok-1");
    assert_eq!(runs(&e).len(), 1);
    let list = e.control("GET", "/v1/live", None).await.json();
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_eq!(list[0]["viewersOnUpstream"], 2);
    assert_eq!(list[0]["container"], "fmp4");
    assert_eq!(list[0]["tags"]["device"], "tv");
    let bob = e.control("GET", "/v1/live?ownerId=bob", None).await.json();
    assert_eq!(bob[0]["sessionId"], b["sessionId"]);
    let one = e.control("GET", &format!("/v1/live/{s}"), None).await;
    assert_eq!(
        (one.status, one.json()["ownerId"].clone()),
        (200, json!("alice"))
    );

    // Another container is another upstream.
    let ts = open(
        &e,
        open_req(
            "1",
            vec![upstream("http://up/a", 0)],
            json!({ "useTs": true }),
            "bob",
            "tok-3",
        ),
    )
    .await;
    assert_eq!(ts["capacityToken"], "tok-3");
    assert_eq!(
        e.control("DELETE", &format!("/v1/sessions/{}", sid(&ts)), None)
            .await
            .status,
        204
    );
    event(&mut rx, 30, |ev| matches!(ev, EngineEvent::LiveReleased { capacity_token, .. } if capacity_token == "tok-3")).await;

    assert_eq!(
        e.control("DELETE", &format!("/v1/sessions/{s}"), None)
            .await
            .status,
        204
    );
    let ended = event(&mut rx, 30, |ev| {
        matches!(ev, EngineEvent::SessionEnded { .. })
    })
    .await;
    assert_eq!(
        ended,
        EngineEvent::SessionEnded {
            session_id: s.clone(),
            reason: "stopped".into()
        }
    );
    assert_eq!(e.ffmpeg_pids().len(), 1, "bob still watches");
    let bs = sid(&b);
    assert_eq!(
        e.control("DELETE", &format!("/v1/sessions/{bs}"), None)
            .await
            .status,
        204
    );
    let rel = event(&mut rx, 30, |ev| {
        matches!(ev, EngineEvent::LiveReleased { .. })
    })
    .await;
    assert_eq!(
        rel,
        EngineEvent::LiveReleased {
            capacity_token: "tok-1".into(),
            reason: "idle".into()
        }
    );
    until("ffmpeg gone", 30, || e.ffmpeg_pids().is_empty()).await;
    assert!(live_dirs(&e).is_empty());
    assert_eq!(
        e.control("DELETE", &format!("/v1/sessions/{bs}"), None)
            .await
            .status,
        204
    );
    assert_eq!(
        e.get(
            &format!("/api/livetv/sessions/{bs}/index.m3u8"),
            "bob-jwt",
            &[]
        )
        .await
        .status,
        404
    );
}

#[tokio::test]
async fn live_playlist_and_segment_bytes_are_the_viewers_and_a_denial_adds_none() {
    let e = live_engine(json!({}), json!({ "channelIdleSeconds": 0 })).await;
    let a = open(
        &e,
        open_req(
            "1",
            vec![upstream("http://up/a", 0)],
            json!({}),
            "alice",
            "tok-1",
        ),
    )
    .await;
    let s = sid(&a);
    let mut sent = 0;
    for name in ["index.m3u8", "init.mp4", "seg-00000.m4s"] {
        let r = e
            .get(
                &format!("/api/livetv/sessions/{s}/{name}"),
                "alice-jwt",
                &[],
            )
            .await;
        assert_eq!(r.status, 200, "{name}");
        sent += r.body.len();
    }
    let denied = e
        .get(
            &format!("/api/livetv/sessions/{s}/index.m3u8"),
            "mallory-jwt",
            &[],
        )
        .await;
    assert_eq!(denied.status, 403);
    let live = e.control("GET", "/v1/live", None).await.json();
    assert_eq!(live[0]["bytesServed"], sent as f64, "{live}");
    let node = e.control("GET", "/v1/node", None).await.json();
    assert_eq!(node["egressBytes"], (sent + denied.body.len()) as f64);
}

#[tokio::test]
async fn failover_by_priority_at_start_and_on_a_running_exit() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let ups = vec![
        upstream("http://up/ok", 2),
        upstream("http://up/fail", 0),
        upstream("http://up/dies", 1),
    ];
    let a = open(&e, open_req("9", ups, json!({}), "alice", "tok")).await;
    assert_eq!(a["upstream"], 2);
    let held = |s: Value| {
        (
            s["mode"].clone(),
            s["capacityToken"].clone(),
            s["upstreamUrl"].clone(),
            s["upstreamPriority"].clone(),
        )
    };
    let before = e
        .control("GET", &format!("/v1/live/{}", sid(&a)), None)
        .await
        .json();
    assert_eq!(
        held(before),
        (
            json!("remux"),
            json!("tok"),
            json!("http://up/dies"),
            json!(1)
        )
    );
    // `dies` holds its three segments until told: the snapshot above is of its run.
    std::fs::write(live_dirs(&e)[0].join("die"), b"").unwrap();
    let e1 = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(
        attempt(&e1),
        Some((1, Some("no segment produced within the startup window")))
    );
    assert!(
        matches!(&e1, EngineEvent::LiveAttempt { upstream_url: u, upstream_priority: 0, .. } if u == "http://up/fail")
    );
    assert_eq!(
        attempt(&event(&mut rx, 30, |ev| attempt(ev).is_some()).await),
        Some((2, None))
    );
    // `dies` exits after three segments: the next upstream picks up at once.
    let failed = event(&mut rx, 60, |ev| attempt(ev).is_some()).await;
    let (up, err) = attempt(&failed).unwrap();
    assert_eq!(up, 2);
    assert!(
        err.unwrap()
            .starts_with("exited (code=1): fake ffmpeg: http://up/dies: end of file"),
        "{err:?}"
    );
    assert_eq!(
        attempt(&event(&mut rx, 60, |ev| attempt(ev).is_some()).await),
        Some((0, None))
    );
    let runs = runs(&e);
    assert_eq!(runs.len(), 3, "{runs:?}");
    let last = runs.last().unwrap();
    assert!(last.contains(&"http://up/ok".to_string()));
    assert!(last.iter().any(|a| a.ends_with("+append_list")), "{last:?}");
    let snap = e
        .control("GET", &format!("/v1/live/{}", sid(&a)), None)
        .await
        .json();
    assert_eq!(
        (snap["upstream"].clone(), snap["restarts"].clone()),
        (json!(0), json!(2))
    );
    assert_eq!(
        held(snap),
        (
            json!("remux"),
            json!("tok"),
            json!("http://up/ok"),
            json!(2)
        )
    );
    // A run counts as started when its first segment exists: the playlist follows it.
    let e = &e;
    let uri = format!("/api/livetv/sessions/{}/index.m3u8", sid(&a));
    until_async("numbering continues", 30, || async {
        e.get(&uri, "alice-jwt", &[])
            .await
            .text()
            .contains("seg-00003.m4s")
    })
    .await;
}

#[tokio::test]
async fn every_upstream_failing_answers_503_and_releases() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let r = e
        .control(
            "POST",
            "/v1/live",
            Some(open_req(
                "2",
                vec![upstream("http://up/fail", 0)],
                json!({}),
                "alice",
                "t",
            )),
        )
        .await;
    assert_eq!(
        (r.status, r.json()),
        (503, json!({ "code": "live_unavailable" }))
    );
    for _ in 0..2 {
        assert!(
            attempt(&event(&mut rx, 30, |ev| attempt(ev).is_some()).await)
                .unwrap()
                .1
                .is_some()
        );
    }
    let rel = event(&mut rx, 30, |ev| {
        matches!(ev, EngineEvent::LiveReleased { .. })
    })
    .await;
    assert_eq!(
        rel,
        EngineEvent::LiveReleased {
            capacity_token: "t".into(),
            reason: "failed".into()
        }
    );
    assert!(
        e.control("GET", "/v1/live", None)
            .await
            .json()
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(live_dirs(&e).is_empty());
}

#[tokio::test]
async fn a_dropped_open_does_not_block_the_channel() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    // The client gives up while ffmpeg is still starting.
    let stuck = e.control(
        "POST",
        "/v1/live",
        Some(open_req(
            "14",
            vec![upstream("http://up/slowstart", 0)],
            json!({}),
            "alice",
            "t1",
        )),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(1500), stuck)
            .await
            .is_err()
    );
    let rel = event(&mut rx, 30, |ev| {
        matches!(ev, EngineEvent::LiveReleased { .. })
    })
    .await;
    assert_eq!(
        rel,
        EngineEvent::LiveReleased {
            capacity_token: "t1".into(),
            reason: "failed".into()
        }
    );
    until("ffmpeg gone", 30, || e.ffmpeg_pids().is_empty()).await;
    // Released exactly once.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !std::iter::from_fn(|| rx.try_recv().ok())
            .any(|ev| matches!(ev, EngineEvent::LiveReleased { .. }))
    );
    // The key opens again: success or failure, never a hang.
    let again = tokio::time::timeout(
        Duration::from_secs(20),
        e.control(
            "POST",
            "/v1/live",
            Some(open_req(
                "14",
                vec![upstream("http://up/a", 0)],
                json!({}),
                "alice",
                "t2",
            )),
        ),
    )
    .await
    .expect("the open hung on a stale in-flight entry");
    assert_eq!(again.status, 200, "{}", again.text());
}

#[tokio::test]
async fn a_waiter_of_a_dropped_open_starts_its_own() {
    let e = live_engine(json!({}), json!({})).await;
    let first = e.control(
        "POST",
        "/v1/live",
        Some(open_req(
            "15",
            vec![upstream("http://up/slowstart", 0)],
            json!({}),
            "alice",
            "t1",
        )),
    );
    let waiter = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        e.control(
            "POST",
            "/v1/live",
            Some(open_req(
                "15",
                vec![upstream("http://up/a", 0)],
                json!({}),
                "bob",
                "t2",
            )),
        )
        .await
    };
    let (dropped, waited) = tokio::join!(
        tokio::time::timeout(Duration::from_millis(1500), first),
        tokio::time::timeout(Duration::from_secs(20), waiter)
    );
    assert!(dropped.is_err());
    let waited = waited.expect("the waiter hung");
    assert_eq!(waited.status, 200, "{}", waited.text());
}

#[tokio::test]
async fn capacity_gates_only_a_new_upstream() {
    let e = live_engine(json!({}), json!({})).await;
    let mut full = open_req(
        "3",
        vec![upstream("http://up/a", 0)],
        json!({}),
        "alice",
        "t1",
    );
    full["atCapacity"] = json!(true);
    let r = e.control("POST", "/v1/live", Some(full.clone())).await;
    assert_eq!(
        (r.status, r.json()),
        (409, json!({ "code": "live_at_capacity" }))
    );
    assert!(live_dirs(&e).is_empty());
    open(
        &e,
        open_req(
            "3",
            vec![upstream("http://up/a", 0)],
            json!({}),
            "alice",
            "t2",
        ),
    )
    .await;
    full["ownerId"] = json!("bob");
    let joined = open(&e, full).await;
    assert_eq!(joined["capacityToken"], "t2");
}

#[tokio::test]
async fn a_vetoed_upstream_is_never_used() {
    let e = live_engine(json!({}), json!({})).await;
    let veto = |url: &str, priority| {
        let mut u = upstream(url, priority);
        u["atCapacity"] = json!(true);
        u
    };
    // The primary is vetoed: the next upstream feeds the session.
    let r = open(
        &e,
        open_req(
            "8",
            vec![veto("http://up/a", 0), upstream("http://up/b", 1)],
            json!({}),
            "alice",
            "t1",
        ),
    )
    .await;
    assert_eq!(r["upstream"], 1);
    // Every upstream vetoed: 409 for a new session, a running one is still joined.
    let all = open_req(
        "9",
        vec![veto("http://up/a", 0), veto("http://up/b", 1)],
        json!({}),
        "alice",
        "t2",
    );
    let r = e.control("POST", "/v1/live", Some(all.clone())).await;
    assert_eq!(
        (r.status, r.json()),
        (409, json!({ "code": "live_at_capacity" }))
    );
    open(
        &e,
        open_req(
            "9",
            vec![upstream("http://up/a", 0)],
            json!({}),
            "alice",
            "t3",
        ),
    )
    .await;
    assert_eq!(open(&e, all).await["capacityToken"], "t3");
    // A failing upstream never fails over onto a vetoed one.
    let mut rx = e.rt.events.subscribe();
    let r = e
        .control(
            "POST",
            "/v1/live",
            Some(open_req(
                "10",
                vec![upstream("http://up/fail", 0), veto("http://up/b", 1)],
                json!({}),
                "alice",
                "t4",
            )),
        )
        .await;
    assert_eq!(r.status, 503);
    let mut failed0 = false;
    while let Ok(ev) = rx.try_recv() {
        if let Some((up, err)) = attempt(&ev) {
            assert_ne!(up, 1, "the vetoed upstream was attempted");
            failed0 |= up == 0 && err.is_some();
        }
    }
    assert!(failed0, "no failed attempt on upstream 0 was seen");
}

fn vetoed(url: &str, priority: i32) -> Value {
    let mut u = upstream(url, priority);
    u["atCapacity"] = json!(true);
    u
}

#[tokio::test]
async fn a_vetoed_primary_still_plans_direct_and_joins_a_running_session() {
    let e = live_engine(json!({}), json!({})).await;
    let (up, conns) = provider().await;
    let live = format!("{up}/live.ts");
    let direct = json!({ "directPlay": true });
    let a = open(
        &e,
        open_req(
            "11",
            vec![vetoed("http://127.0.0.1:1/x", 0), upstream(&live, 1)],
            direct.clone(),
            "alice",
            "t1",
        ),
    )
    .await;
    assert_eq!(
        (a["mode"].clone(), a["upstream"].clone()),
        (json!("direct"), json!(1))
    );
    // The vetoed primary's source feeds the running session: a new open joins it, no new hold.
    let b = open(
        &e,
        open_req(
            "11",
            vec![vetoed(&live, 0), upstream("http://127.0.0.1:1/x", 1)],
            direct,
            "bob",
            "t2",
        ),
    )
    .await;
    assert_eq!(b["capacityToken"], "t1");
    assert_eq!(conns.load(Ordering::SeqCst), 1);
}

/// A live HLS upstream: a multivariant playlist (two H.264 variants, an I-frame one, a demuxed
/// audio rendition) under `manifest-dies`, a media playlist under `plain`, MPEG-TS at `ts`.
async fn playlists() -> String {
    let master = "#EXTM3U\n\
        #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
        #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\",AUDIO=\"a\"\n\
        low.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"a\"\n\
        high.m3u8\n\
        #EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=100000,RESOLUTION=1920x1080,URI=\"iframes.m3u8\"\n";
    let media = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg1.ts\n";
    let app = Router::new()
        .route(
            "/manifest-dies/master.m3u8",
            get(move || async move { master }),
        )
        .route("/plain/index.m3u8", get(move || async move { media }))
        .route(
            "/ts",
            get(|| async { ([("content-type", "video/mp2t")], "\x47MPEG-TS bytes") }),
        )
        .route(
            "/r/go",
            get(|| async {
                (
                    axum::http::StatusCode::FOUND,
                    [("set-cookie", "hop=1; Path=/"), ("location", "sub/master.m3u8")],
                )
            }),
        )
        .route(
            "/r/sub/master.m3u8",
            get(|h: axum::http::HeaderMap| async move {
                let hop = h.get("cookie").is_some_and(|c| c.to_str().unwrap() == "hop=1");
                // Three bytes at a time: `#EX` alone says nothing yet.
                let body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=1280x720\n\
                            v/manifest-high.m3u8\n";
                let chunks = body.as_bytes().chunks(3).map(|c| c.to_vec()).collect::<Vec<_>>();
                let s = futures_util::stream::iter(chunks).then(|c| async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Ok::<_, std::io::Error>(c)
                });
                let status = if hop { 200 } else { 403 };
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    [("set-cookie", "tok=1; Path=/")],
                    Body::from_stream(s),
                )
            }),
        )
        .route(
            "/mixed/master.m3u8",
            get(|| async {
                "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=8,RESOLUTION=640x360\nmanifest-low-10bit.m3u8\n\
                 #EXT-X-STREAM-INF:BANDWIDTH=9,RESOLUTION=1280x720\nmanifest-high.m3u8\n"
            }),
        )
        .route(
            "/big/master.m3u8",
            get(|| async { format!("#EXTM3U\n{}", "#EXT-X-COMMENT\n".repeat(80_000)) }),
        )
        .route(
            "/stall/master.m3u8",
            get(|| async {
                let s = futures_util::stream::iter([Ok::<_, std::io::Error>("#EXTM3U\n")])
                    .chain(futures_util::stream::pending());
                Body::from_stream(s)
            }),
        )
        .route(
            "/trickle/master.m3u8",
            get(|| async {
                let s = futures_util::stream::unfold((), |_| async {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    Some((Ok::<_, std::io::Error>("#EXT-X-COMMENT\n"), ()))
                });
                Body::from_stream(futures_util::stream::iter([Ok("#EXTM3U\n")]).chain(s))
            }),
        );
    listen(app).await
}

/// An upstream the host probed as an H.264 HLS playlist.
fn hls_upstream(url: String, priority: i32) -> Value {
    json!({ "url": url, "priority": priority, "probedVideoCodec": "h264", "probedContainer": "hls" })
}

#[tokio::test]
async fn a_redirected_playlist_sets_cookies_for_every_request_of_the_run() {
    // ffmpeg reading the playlist carried what it set; read by the engine, it must be handed on.
    let base = playlists().await;
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let up = hls_upstream(format!("{base}/r/go"), 0);
    open(&e, open_req("40", vec![up], json!({}), "alice", "t")).await;
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    let r = runs(&e);
    let variant = format!("{base}/r/sub/v/manifest-high.m3u8");
    assert_eq!(
        arg_after(&r[0], "-i"),
        Some(variant),
        "resolved against the URL that answered"
    );
    let host = base.trim_start_matches("http://");
    let cookies = format!("hop=1; Path=/; domain={host}\ntok=1; Path=/; domain={host}");
    assert_eq!(arg_after(&r[0], "-cookies"), Some(cookies));
}

#[tokio::test]
async fn the_probe_is_retaken_on_the_variant_read() {
    // The host's probe was taken on the multivariant playlist; the capped transcode reads another.
    let base = playlists().await;
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let up = hls_upstream(format!("{base}/mixed/master.m3u8"), 0);
    let caps = json!({ "directPlay": false, "maxBitrateBps": 1000000 });
    open(&e, open_req("41", vec![up], caps, "alice", "t")).await;
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    let EngineEvent::LiveAttempt { probe, .. } = &ok else {
        unreachable!()
    };
    assert_eq!(probe.as_ref().unwrap().bit_depth, Some(10), "{probe:?}");
    let low = format!("{base}/mixed/manifest-low-10bit.m3u8");
    assert_eq!(arg_after(&runs(&e)[0], "-i"), Some(low));
}

#[tokio::test]
async fn a_cut_playlist_read_fails_the_attempt() {
    let base = playlists().await;
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let ups = vec![
        hls_upstream(format!("{base}/big/master.m3u8"), 0),
        hls_upstream(format!("{base}/stall/master.m3u8"), 1),
    ];
    let r = e
        .control(
            "POST",
            "/v1/live",
            Some(open_req("42", ups, json!({}), "alice", "t")),
        )
        .await;
    assert_eq!(r.status, 503, "{}", r.text());
    let mut errors = vec![];
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
        if let Some((_, Some(err))) = attempt(&ev) {
            errors.push(err.to_string());
        }
    }
    assert!(
        errors.iter().any(|e| e == "playlist larger than 1 MiB"),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(|e| e == "playlist read stalled"),
        "{errors:?}"
    );
    assert!(e.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn a_trickling_playlist_is_given_up_at_the_deadline() {
    let base = playlists().await;
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let ups = vec![hls_upstream(format!("{base}/trickle/master.m3u8"), 0)];
    let r = e
        .control(
            "POST",
            "/v1/live",
            Some(open_req("43", ups, json!({}), "alice", "t")),
        )
        .await;
    assert_eq!(r.status, 503, "{}", r.text());
    let failed = event(&mut rx, 5, |ev| attempt(ev).is_some()).await;
    assert_eq!(
        attempt(&failed),
        Some((0, Some("timeout of 30000ms exceeded")))
    );
}

#[tokio::test]
async fn a_multivariant_upstream_is_read_from_one_variant() {
    // ffmpeg would open every variant and rendition, and align their starts within one segment.
    let base = playlists().await;
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let master = json!({ "url": format!("{base}/manifest-dies/master.m3u8"), "priority": 0 });
    let ups = vec![master, upstream("http://up/ok", 1)];
    open(&e, open_req("36", ups, json!({}), "alice", "t")).await;
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    let EngineEvent::LiveAttempt { probe, .. } = &ok else {
        unreachable!()
    };
    assert_eq!(probe.as_ref().unwrap().container.as_deref(), Some("hls"));
    std::fs::write(live_dirs(&e)[0].join("die"), b"").unwrap();
    let ok = event(&mut rx, 30, |ev| attempt(ev) == Some((1, None))).await;
    assert_eq!(attempt(&ok), Some((1, None)));
    let r = runs(&e);
    let inputs: Vec<_> = r[0]
        .iter()
        .enumerate()
        .filter(|(_, a)| *a == "-i")
        .map(|(i, _)| r[0][i + 1].clone())
        .collect();
    let (high, audio) = (
        format!("{base}/manifest-dies/high.m3u8"),
        format!("{base}/manifest-dies/audio.m3u8"),
    );
    assert_eq!(
        inputs,
        [high, audio],
        "the remux reads the tallest H.264 variant"
    );
    let at = r[0].iter().position(|a| a == "-isync").unwrap();
    assert_eq!(r[0][at + 1..at + 3], ["0", "-i"]);
    let starts = r[0].iter().filter(|a| *a == "-live_start_index").count();
    assert_eq!(starts, 2, "each media playlist starts 2 segments back");
    assert_eq!(arg_after(&r[0], "-map").as_deref(), Some("0:v:0"));
    assert!(
        r[0].windows(2).any(|w| w == ["-map", "1:a:0?"]),
        "{:?}",
        r[0]
    );
    assert_eq!(arg_after(&r[1], "-live_start_index"), None);
}

#[tokio::test]
async fn a_capped_transcode_reads_the_lowest_variant_covering_its_height() {
    let base = playlists().await;
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let master = json!({ "url": format!("{base}/manifest-dies/master.m3u8"), "priority": 0 });
    let caps = json!({ "directPlay": false, "maxBitrateBps": 1000000 });
    let a = open(&e, open_req("38", vec![master], caps, "alice", "t")).await;
    assert_eq!(a["mode"], "transcode");
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    let r = runs(&e);
    let low = format!("{base}/manifest-dies/low.m3u8");
    assert_eq!(arg_after(&r[0], "-i"), Some(low));
}

#[tokio::test]
async fn an_upstream_stored_as_hls_that_serves_ts_is_probed_before_its_run() {
    // The host stores what an earlier probe found: ffmpeg would refuse the HLS-only option.
    let base = playlists().await;
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let stale = json!({ "url": format!("{base}/ts"), "priority": 0, "probedVideoCodec": "h264",
        "probedContainer": "hls" });
    open(&e, open_req("39", vec![stale], json!({}), "alice", "t")).await;
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    let EngineEvent::LiveAttempt { probe, .. } = &ok else {
        unreachable!()
    };
    assert_eq!(probe.as_ref().unwrap().container.as_deref(), Some("mpegts"));
    let r = runs(&e);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(arg_after(&r[0], "-live_start_index"), None);
}

#[tokio::test]
async fn an_input_failure_has_the_next_attempt_probe_again() {
    // A playlist the fake ffmpeg refuses to open (its name lacks `manifest`): its probe says TS.
    let base = playlists().await;
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let stale = json!({ "url": format!("{base}/plain/index.m3u8"), "priority": 0,
        "probedVideoCodec": "h264", "probedContainer": "hls" });
    let a = open(&e, open_req("37", vec![stale], json!({}), "alice", "t")).await;
    let failed = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert!(matches!(attempt(&failed), Some((0, Some(_)))), "{failed:?}");
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    // The fresh probe goes back to the host, which stores it over the stale one.
    let EngineEvent::LiveAttempt { probe, .. } = &ok else {
        unreachable!()
    };
    assert_eq!(probe.as_ref().unwrap().container.as_deref(), Some("mpegts"));
    let r = runs(&e);
    assert_eq!(
        r.len(),
        2,
        "one failed attempt, then a run on the fresh probe: {r:?}"
    );
    assert_eq!(arg_after(&r[0], "-live_start_index").as_deref(), Some("-2"));
    assert_eq!(arg_after(&r[1], "-live_start_index"), None);
    let snap = e
        .control("GET", &format!("/v1/live/{}", sid(&a)), None)
        .await
        .json();
    assert_eq!(snap["restarts"], 1);
}

#[tokio::test]
async fn probe_picks_a_transcode_and_ts_segments() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let up =
        json!({ "url": "http://up/hevc", "headers": { "Referer": "http://site/", "X-Key": "k" } });
    let caps = json!({ "maxBitrateBps": 2500000, "useTs": true });
    let a = open(&e, open_req("4", vec![up], caps, "alice", "t")).await;
    assert_eq!(a["mode"], "transcode");
    assert_eq!(
        a["probe"],
        json!({ "videoCodec": "hevc", "audioCodec": "aac", "container": "mpegts" })
    );
    assert_eq!(a["qoePipeline"]["output"]["bitrate"], 3000000);
    assert_eq!(a["qoePipeline"]["encode"]["name"], "libx264");
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert!(
        matches!(ok, EngineEvent::LiveAttempt { error: None, probe: Some(ref p), .. } if p.video_codec.as_deref() == Some("hevc"))
    );
    let argv = &runs(&e)[0];
    let after = |f: &str| argv[argv.iter().position(|a| a == f).unwrap() + 1].clone();
    assert_eq!(
        (after("-c:v"), after("-b:v")),
        ("libx264".into(), "3000000".into())
    );
    assert_eq!(after("-headers"), "Referer: http://site/\r\nX-Key: k\r\n");
    assert_eq!(after("-user_agent"), "VLC/3.0.20 LibVLC/3.0.20");
    let r = e
        .get(
            &format!("/api/livetv/sessions/{}/seg-00000.ts", sid(&a)),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(
        (r.status, r.header("content-type").as_deref()),
        (200, Some("video/mp2t"))
    );
    let snap = e.control("GET", "/v1/live", None).await.json();
    assert_eq!(
        (snap[0]["container"].clone(), snap[0]["videoCodec"].clone()),
        (json!("mpegts"), json!("hevc"))
    );
}

#[tokio::test]
async fn a_codec_the_gpu_cannot_decode_is_transcoded_from_cpu_frames() {
    // The boot probe found no VAAPI AV1 decoder: the GPU still encodes, from uploaded CPU frames.
    for (url, gpu_decode) in [("http://up/av1", false), ("http://up/hevc", true)] {
        let gpu = host_without(
            HwAccel::Vaapi,
            "/dev/dri/renderD128",
            "signal",
            &["av1_vaapi_decode"],
        );
        let e = live_engine_on(gpu, json!({}), json!({})).await;
        let mut rx = e.rt.events.subscribe();
        let caps = json!({ "maxBitrateBps": 2500000 });
        let a = open(
            &e,
            open_req("4", vec![json!({ "url": url })], caps, "alice", "t"),
        )
        .await;
        assert_eq!(a["mode"], "transcode", "{url}");
        let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
        assert_eq!(attempt(&ok), Some((0, None)), "{url}");
        let argv = &runs(&e)[0];
        let after = |f: &str| {
            argv.iter()
                .position(|a| a == f)
                .map(|i| argv[i + 1].clone())
        };
        assert_eq!(after("-c:v").as_deref(), Some("h264_vaapi"), "{url}");
        let vf = after("-vf").unwrap();
        if gpu_decode {
            assert_eq!(after("-hwaccel").as_deref(), Some("vaapi"), "{argv:?}");
            assert_eq!(vf, "scale_vaapi=w=-2:h=min(ih\\,480)");
        } else {
            assert_eq!(after("-hwaccel"), None, "{argv:?}");
            assert_eq!(after("-filter_hw_device").as_deref(), Some("va"));
            assert_eq!(
                vf,
                "format=nv12,hwupload=derive_device=vaapi,scale_vaapi=w=-2:h=min(ih\\,480)"
            );
        }
    }
}

/// The value after `flag` in `argv`.
fn arg_after(argv: &[String], flag: &str) -> Option<String> {
    argv.iter()
        .position(|a| a == flag)
        .map(|i| argv[i + 1].clone())
}

#[tokio::test]
async fn a_bit_depth_the_gpu_cannot_decode_is_transcoded_from_cpu_frames() {
    // 10-bit H.264 on a GPU whose boot probe failed it, probed here or named by the host.
    let named = json!({ "url": "http://up/x", "probedVideoCodec": "h264", "probedBitDepth": 10 });
    for up in [json!({ "url": "http://up/10bit" }), named] {
        let no_hi10 = ["h264_vaapi_decode_10bit"];
        let gpu = host_without(HwAccel::Vaapi, "/dev/dri/renderD128", "signal", &no_hi10);
        let e = live_engine_on(gpu, json!({}), json!({})).await;
        let mut rx = e.rt.events.subscribe();
        let caps = json!({ "maxBitrateBps": 2500000 });
        let a = open(&e, open_req("21", vec![up], caps, "alice", "t")).await;
        assert_eq!(a["probe"]["videoCodec"], "h264", "{a}");
        assert_eq!(a["probe"]["bitDepth"], 10, "{a}");
        let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
        assert!(
            matches!(&ok, EngineEvent::LiveAttempt { error: None, probe: Some(p), .. } if p.bit_depth == Some(10))
        );
        let argv = &runs(&e)[0];
        assert_eq!(arg_after(argv, "-hwaccel"), None, "{argv:?}");
        assert_eq!(
            arg_after(argv, "-vf").as_deref(),
            Some("format=nv12,hwupload=derive_device=vaapi,scale_vaapi=w=-2:h=min(ih\\,480)")
        );
    }
}

#[tokio::test]
async fn a_failed_gpu_decode_is_redone_with_cpu_decode_and_kept() {
    // The boot probe passed H.264, yet the GPU refuses this upstream's stream.
    let gpu = host(HwAccel::Vaapi, "/dev/dri/renderD128", "signal");
    let e = live_engine_on(gpu, json!({}), json!({})).await;
    // Two failures already: a third would set the device aside, a run that works forgives them.
    e.rt.slots.device_failed("gpu0");
    e.rt.slots.device_failed("gpu0");
    let mut rx = e.rt.events.subscribe();
    let caps = json!({ "maxBitrateBps": 2500000 });
    let ups = vec![upstream("http://up/gpudies-dies", 0)];
    let a = open(&e, open_req("22", ups, caps, "alice", "t")).await;
    assert_eq!(a["mode"], "transcode");
    // One attempt, a success: the failed GPU decode is no upstream failure.
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    let hw = |argv: &Vec<String>| arg_after(argv, "-hwaccel");
    let r = runs(&e);
    assert_eq!(r.len(), 2, "{r:?}");
    assert_eq!(hw(&r[0]).as_deref(), Some("vaapi"));
    assert_eq!(hw(&r[1]), None);
    assert_eq!(arg_after(&r[1], "-c:v").as_deref(), Some("h264_vaapi"));
    e.rt.slots.device_failed("gpu0");
    assert!(e.rt.slots.device_usable("gpu0"));
    // The restart after a running exit decodes on the CPU at once.
    std::fs::write(live_dirs(&e)[0].join("die"), b"").unwrap();
    let failed = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert!(attempt(&failed).unwrap().1.is_some());
    until("the restart", 30, || runs(&e).len() == 3).await;
    assert_eq!(hw(&runs(&e)[2]), None);
}

#[tokio::test]
async fn a_failed_gpu_decode_after_a_failover_is_redone_too() {
    // The first upstream left segments: they are not the next run's.
    let gpu = host(HwAccel::Vaapi, "/dev/dri/renderD128", "signal");
    let e = live_engine_on(gpu, json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let caps = json!({ "maxBitrateBps": 2500000 });
    let ups = vec![
        upstream("http://up/dies", 0),
        upstream("http://up/gpudies", 1),
    ];
    open(&e, open_req("26", ups, caps, "alice", "t")).await;
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    let die = live_dirs(&e)[0].join("die");
    std::fs::write(&die, b"").unwrap();
    let failed = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert!(matches!(attempt(&failed), Some((0, Some(_)))), "{failed:?}");
    // `gpudies` holds at three segments too.
    std::fs::remove_file(&die).unwrap();
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((1, None)));
    let hw: Vec<_> = runs(&e).iter().map(|a| arg_after(a, "-hwaccel")).collect();
    let vaapi = Some("vaapi".to_string());
    assert_eq!(hw, [vaapi.clone(), vaapi, None]);
}

#[tokio::test]
async fn a_gpu_decoder_refusing_the_stream_is_redone_with_cpu_decode() {
    // ffmpeg runs on when its decoder refuses every packet: its stderr gives the verdict.
    let gpu = host(HwAccel::Vaapi, "/dev/dri/renderD128", "signal");
    let e = live_engine_on(gpu, json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let caps = json!({ "maxBitrateBps": 2500000 });
    let ups = vec![upstream("http://up/gpurefuses", 0)];
    let t = std::time::Instant::now();
    open(&e, open_req("27", ups, caps, "alice", "t")).await;
    // Not waited out to the 20 s window.
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    let hw: Vec<_> = runs(&e).iter().map(|a| arg_after(a, "-hwaccel")).collect();
    assert_eq!(hw, [Some("vaapi".to_string()), None]);
    // Killed: stopped politely, the refused run would leave a playlist the next one appends to.
    let flags = arg_after(&runs(&e)[1], "-hls_flags").unwrap();
    assert!(!flags.contains("append_list"), "{flags}");
}

#[tokio::test]
async fn a_gpu_decode_that_never_starts_fails_over_without_a_retry() {
    // A hung run says nothing about the decoder: retrying would double the wait before failover.
    let gpu = host(HwAccel::Vaapi, "/dev/dri/renderD128", "signal");
    let e = live_engine_on(gpu, json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let caps = json!({ "maxBitrateBps": 2500000 });
    let ups = vec![
        upstream("http://up/gpuhangs-flush", 0),
        upstream("http://up/b", 1),
    ];
    let a = open(&e, open_req("23", ups, caps, "alice", "t")).await;
    assert_eq!(a["upstream"], 1);
    let failed = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(
        attempt(&failed),
        Some((0, Some("no segment produced within the startup window")))
    );
    let r = runs(&e);
    assert_eq!(r.len(), 2, "{r:?}");
    // And the next upstream still decodes on the GPU.
    assert!(
        r.iter()
            .all(|a| arg_after(a, "-hwaccel").as_deref() == Some("vaapi"))
    );
    // Killed: stopped politely, the hung run would leave a playlist the next one appends to.
    let flags = arg_after(&r[1], "-hls_flags").unwrap();
    assert!(!flags.contains("append_list"), "{flags}");
}

#[tokio::test]
async fn a_gpu_decode_retry_that_fails_too_blames_the_upstream() {
    // `badchain` fails past its input with CPU decode too; `fail` never opens it: no retry.
    let vaapi = Some("vaapi".to_string());
    for (url, hw) in [
        (
            "http://up/badchain",
            vec![vaapi.clone(), None, vaapi.clone()],
        ),
        ("http://up/fail", vec![vaapi.clone(), vaapi.clone()]),
    ] {
        let gpu = host(HwAccel::Vaapi, "/dev/dri/renderD128", "signal");
        let e = live_engine_on(gpu, json!({}), json!({})).await;
        let mut rx = e.rt.events.subscribe();
        let caps = json!({ "maxBitrateBps": 2500000 });
        let ups = vec![upstream(url, 0), upstream("http://up/b", 1)];
        let a = open(&e, open_req("24", ups, caps, "alice", "t")).await;
        assert_eq!(a["upstream"], 1);
        let failed = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
        assert_eq!(attempt(&failed).map(|a| a.0), Some(0));
        let got: Vec<Option<String>> = runs(&e).iter().map(|a| arg_after(a, "-hwaccel")).collect();
        assert_eq!(got, hw, "{url}");
    }
}

#[tokio::test]
async fn a_transcode_after_a_remux_appends_to_its_playlist() {
    // The switched run fails before a segment, the next transcode follows the remux's segments.
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let hevc = json!({ "url": "http://up/hevc-fail", "priority": 1, "probedVideoCodec": "hevc" });
    let ups = vec![
        upstream("http://up/dies", 0),
        hevc,
        upstream("http://up/ok", 2),
    ];
    let a = open(&e, open_req("25", ups, json!({}), "alice", "t")).await;
    assert_eq!(a["mode"], "remux");
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    std::fs::write(live_dirs(&e)[0].join("die"), b"").unwrap();
    until("the third run", 30, || runs(&e).len() == 3).await;
    let ok = event(&mut rx, 30, |ev| attempt(ev) == Some((2, None))).await;
    assert_eq!(attempt(&ok), Some((2, None)));
    let r = runs(&e);
    let video: Vec<_> = r.iter().map(|a| arg_after(a, "-c:v").unwrap()).collect();
    assert_eq!(video, ["copy", "libx264", "libx264"]);
    for run in &r[1..] {
        let flags = arg_after(run, "-hls_flags").unwrap();
        assert!(flags.ends_with("+append_list"), "{flags}");
        assert_eq!(arg_after(run, "-output_ts_offset").as_deref(), Some("6"));
    }
    // The failed switched run's init never maps a segment: the transcode's replaces it.
    let list = e
        .get(
            &format!("/api/livetv/sessions/{}/index.m3u8", sid(&a)),
            "alice-jwt",
            &[],
        )
        .await
        .text();
    let maps: Vec<_> = list
        .lines()
        .filter(|l| l.starts_with("#EXT-X-MAP"))
        .collect();
    assert_eq!(
        maps,
        [
            "#EXT-X-MAP:URI=\"init.mp4?token=alice-jwt\"",
            "#EXT-X-MAP:URI=\"init-2.mp4?token=alice-jwt\""
        ],
        "{list}"
    );
}

#[tokio::test]
async fn a_stalled_upstream_fails_over_within_the_ts_window() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let ups = vec![
        upstream("http://up/stall-flush", 0),
        upstream("http://up/ok", 1),
    ];
    open(&e, open_req("5", ups, json!({}), "alice", "t")).await;
    assert_eq!(
        attempt(&event(&mut rx, 30, |ev| attempt(ev).is_some()).await),
        Some((0, None))
    );
    let t = std::time::Instant::now();
    let stalled = event(&mut rx, 60, |ev| attempt(ev).is_some()).await;
    assert_eq!(
        attempt(&stalled),
        Some((0, Some("no new segment for 15 s")))
    );
    assert!(t.elapsed() >= Duration::from_secs(14), "{:?}", t.elapsed());
    assert_eq!(
        attempt(&event(&mut rx, 60, |ev| attempt(ev).is_some()).await),
        Some((1, None))
    );
    until("the stalled run killed", 30, || e.ffmpeg_pids().len() == 1).await;
    // Killed: stopped politely, it would flush what it held as the segment the next run writes.
    let next = std::fs::read_to_string(live_dirs(&e)[0].join("seg-00001.m4s")).unwrap();
    assert_eq!(next, "segment 1");
}

#[tokio::test]
async fn each_run_names_its_own_init() {
    // A player keeps an init by its URL: under one name it would decode with the earlier run's.
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let ups = vec![upstream("http://up/dies", 0), upstream("http://up/ok", 1)];
    let a = open(&e, open_req("31", ups, json!({}), "alice", "t")).await;
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    std::fs::write(live_dirs(&e)[0].join("die"), b"").unwrap();
    until("the next run", 30, || runs(&e).len() == 2).await;
    let ok = event(&mut rx, 30, |ev| attempt(ev) == Some((1, None))).await;
    assert_eq!(attempt(&ok), Some((1, None)));
    let names: Vec<_> = runs(&e)
        .iter()
        .map(|r| arg_after(r, "-hls_fmp4_init_filename").unwrap())
        .collect();
    assert_eq!(names, ["init.mp4", "init-1.mp4"]);
    let base = format!("/api/livetv/sessions/{}", sid(&a));
    let list = e
        .get(&format!("{base}/index.m3u8"), "alice-jwt", &[])
        .await
        .text();
    // ffmpeg's one map is the latest run's: the engine maps each run's segments to its own init.
    let at = |s: &str| list.find(s).unwrap_or_else(|| panic!("{s} in {list}"));
    assert!(at("\"init.mp4?") < at("seg-00000.m4s"), "{list}");
    assert!(at("seg-00002.m4s") < at("\"init-1.mp4?"), "{list}");
    assert!(at("\"init-1.mp4?") < at("seg-00003.m4s"), "{list}");
    for (name, status) in [("init-1.mp4", 200), ("init.mp4", 200), ("init-x.mp4", 400)] {
        let r = e.get(&format!("{base}/{name}"), "alice-jwt", &[]).await;
        assert_eq!(r.status, status, "{name}");
    }
}

#[tokio::test]
async fn each_run_continues_the_session_timeline() {
    // The next run's timestamps start where the listed segments end, three of 2 s here.
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let ups = vec![upstream("http://up/dies", 0), upstream("http://up/ok", 1)];
    open(&e, open_req("33", ups, json!({}), "alice", "t")).await;
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    std::fs::write(live_dirs(&e)[0].join("die"), b"").unwrap();
    let ok = event(&mut rx, 30, |ev| attempt(ev) == Some((1, None))).await;
    assert_eq!(attempt(&ok), Some((1, None)));
    let r = runs(&e);
    assert_eq!(arg_after(&r[0], "-output_ts_offset"), None);
    assert_eq!(arg_after(&r[1], "-output_ts_offset").as_deref(), Some("6"));
    // Appended: ffmpeg numbers it from the playlist.
    assert_eq!(arg_after(&r[1], "-start_number"), None);
}

#[tokio::test]
async fn the_timeline_counts_segments_the_window_dropped() {
    // A window of 2: the run's first segment leaves the playlist before the next run spawns.
    let e = live_engine(
        json!({}),
        json!({ "segmentSeconds": 30, "timeshiftMinutes": 1 }),
    )
    .await;
    let mut rx = e.rt.events.subscribe();
    let ups = vec![
        upstream("http://up/dies-holds", 0),
        upstream("http://up/ok", 1),
    ];
    let a = open(&e, open_req("34", ups, json!({}), "alice", "t")).await;
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    let counted = || e.rt.live.timeline(&sid(&a)).map_or(0, |t| t.next);
    until("the supervisor counted segments 0 and 1", 10, || {
        counted() == 2
    })
    .await;
    let dir = live_dirs(&e)[0].clone();
    std::fs::write(dir.join("slide"), b"").unwrap();
    until("the window slid", 10, || {
        std::fs::read_to_string(dir.join("index.m3u8"))
            .is_ok_and(|l| l.contains("#EXT-X-MEDIA-SEQUENCE:1"))
    })
    .await;
    std::fs::write(dir.join("die"), b"").unwrap();
    let ok = event(&mut rx, 30, |ev| attempt(ev) == Some((1, None))).await;
    assert_eq!(attempt(&ok), Some((1, None)));
    let r = runs(&e);
    assert_eq!(arg_after(&r[0], "-hls_list_size").as_deref(), Some("2"));
    assert_eq!(arg_after(&r[1], "-output_ts_offset").as_deref(), Some("6"));
}

#[tokio::test]
async fn a_playlist_a_previous_process_left_is_not_counted() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let left = e.root.join("live").join("35_remux_fmp4_0-0");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(
        left.join("index.m3u8"),
        "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2.000000,\nseg-00000.m4s\n",
    )
    .unwrap();
    let ups = vec![upstream("http://up/ok", 0)];
    open(&e, open_req("35", ups, json!({}), "alice", "t")).await;
    assert_eq!(live_dirs(&e), [left]);
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    let r = runs(&e);
    assert_eq!(arg_after(&r[0], "-output_ts_offset"), None);
    assert!(
        !arg_after(&r[0], "-hls_flags")
            .unwrap()
            .contains("append_list")
    );
}

#[tokio::test]
async fn a_run_starts_although_the_clock_stepped_back() {
    // The earlier run's segments are dated after the ones the next run writes.
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let ups = vec![upstream("http://up/dies", 0), upstream("http://up/ok", 1)];
    open(&e, open_req("30", ups, json!({}), "alice", "t")).await;
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    let dir = live_dirs(&e)[0].clone();
    until("the three segments", 10, || {
        dir.join("seg-00002.m4s").exists()
    })
    .await;
    let later = std::time::SystemTime::now() + Duration::from_secs(3600);
    for n in 0..3 {
        let seg = dir.join(format!("seg-{n:05}.m4s"));
        let seg = std::fs::File::options().write(true).open(seg).unwrap();
        seg.set_modified(later).unwrap();
    }
    std::fs::write(dir.join("die"), b"").unwrap();
    let failed = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert!(matches!(attempt(&failed), Some((0, Some(_)))), "{failed:?}");
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((1, None)));
}

#[tokio::test]
async fn a_transcode_after_a_long_remux_is_not_taken_for_a_stall() {
    // A stray segment 500 the remux never listed: the transcode numbers on from 3, under it.
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let hevc = json!({ "url": "http://up/hevc", "priority": 1, "probedVideoCodec": "hevc" });
    let ups = vec![upstream("http://up/dies", 0), hevc];
    let a = open(&e, open_req("28", ups, json!({}), "alice", "t")).await;
    assert_eq!(a["mode"], "remux");
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    let dir = live_dirs(&e)[0].clone();
    std::fs::write(dir.join("seg-00500.m4s"), b"").unwrap();
    std::fs::write(dir.join("die"), b"").unwrap();
    let failed = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert!(matches!(attempt(&failed), Some((0, Some(_)))), "{failed:?}");
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((1, None)));
    // Past the 15 s stall window and its 5 s check: the run feeding the session is left alone.
    let more = event(&mut rx, 60, |ev| attempt(ev).is_some());
    let more = tokio::time::timeout(Duration::from_secs(25), more).await;
    assert!(more.is_err(), "{more:?}");
}

#[tokio::test]
async fn an_mpeg_ts_run_slow_to_open_is_not_taken_for_a_stall() {
    // Its first segment is a `.tmp` at the start verdict, 11 s in, and completes 6 s later.
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let ups = vec![upstream("http://up/slowts", 0)];
    open(
        &e,
        open_req("32", ups, json!({ "useTs": true }), "alice", "t"),
    )
    .await;
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    let more = event(&mut rx, 60, |ev| attempt(ev).is_some());
    let more = tokio::time::timeout(Duration::from_secs(25), more).await;
    assert!(more.is_err(), "{more:?}");
}

#[tokio::test]
async fn a_transcode_stalled_after_a_remux_is_still_caught() {
    // A switched run that stalls after its first segment, appended to the remux's playlist.
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let hevc = json!({ "url": "http://up/hevc-stall", "priority": 1, "probedVideoCodec": "hevc" });
    let ups = vec![upstream("http://up/dies", 0), hevc];
    open(&e, open_req("29", ups, json!({}), "alice", "t")).await;
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((0, None)));
    std::fs::write(live_dirs(&e)[0].join("die"), b"").unwrap();
    let failed = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert!(matches!(attempt(&failed), Some((0, Some(_)))), "{failed:?}");
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&ok), Some((1, None)));
    let stalled = event(&mut rx, 60, |ev| attempt(ev).is_some()).await;
    assert_eq!(
        attempt(&stalled),
        Some((1, Some("no new segment for 15 s")))
    );
}

#[tokio::test]
async fn access_denial_and_revocation_end_viewers() {
    let e = live_engine(json!({}), json!({ "channelIdleSeconds": 0 })).await;
    let mut rx = e.rt.events.subscribe();
    let a = sid(&open(
        &e,
        open_req(
            "6",
            vec![upstream("http://up/a", 0)],
            json!({}),
            "alice",
            "t",
        ),
    )
    .await);
    open(
        &e,
        open_req(
            "6",
            vec![upstream("http://up/a", 0)],
            json!({}),
            "bob",
            "t2",
        ),
    )
    .await;
    let c = sid(&open(
        &e,
        open_req(
            "6",
            vec![upstream("http://up/a", 0)],
            json!({}),
            "alice",
            "t3",
        ),
    )
    .await);
    // Host down: a known viewer keeps watching.
    e.stub.set_down(true);
    assert_eq!(
        e.get(
            &format!("/api/livetv/sessions/{a}/index.m3u8"),
            "alice-jwt",
            &[]
        )
        .await
        .status,
        200
    );
    e.stub.set_down(false);
    e.stub.live_denied.lock().unwrap().push(a.clone());
    assert_eq!(
        e.get(
            &format!("/api/livetv/sessions/{a}/index.m3u8"),
            "alice-jwt",
            &[]
        )
        .await
        .status,
        403
    );
    let ended = event(&mut rx, 30, |ev| {
        matches!(ev, EngineEvent::SessionEnded { .. })
    })
    .await;
    assert_eq!(
        ended,
        EngineEvent::SessionEnded {
            session_id: a.clone(),
            reason: "revoked".into()
        }
    );
    assert_eq!(
        e.get(
            &format!("/api/livetv/sessions/{a}/index.m3u8"),
            "alice-jwt",
            &[]
        )
        .await
        .status,
        404
    );
    // A denial that is not for the viewer's owner (unknown credential, another user) only refuses.
    let url = format!("/api/livetv/sessions/{c}/index.m3u8");
    assert_eq!(e.get(&url, "garbage-jwt", &[]).await.status, 403);
    e.stub.live_denied.lock().unwrap().push(c.clone());
    assert_eq!(e.get(&url, "bob-jwt", &[]).await.status, 403);
    e.stub.live_denied.lock().unwrap().retain(|s| *s != c);
    assert_eq!(e.get(&url, "alice-jwt", &[]).await.status, 200);
    let r = e
        .control("POST", "/v1/revoke", Some(json!({ "ownerId": "alice" })))
        .await;
    assert_eq!(r.json()["sessions"], 1);
    let ended = event(&mut rx, 30, |ev| {
        matches!(ev, EngineEvent::SessionEnded { .. })
    })
    .await;
    assert_eq!(
        ended,
        EngineEvent::SessionEnded {
            session_id: c,
            reason: "revoked".into()
        }
    );
}

#[tokio::test]
async fn a_cached_owner_denial_ends_the_viewer_once() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    *e.stub.live_ttl.lock().unwrap() = Some(60.0);
    let a = sid(&open(
        &e,
        open_req(
            "12",
            vec![upstream("http://up/a", 0)],
            json!({}),
            "alice",
            "t",
        ),
    )
    .await);
    let url = format!("/api/livetv/sessions/{a}/index.m3u8");
    e.stub.live_denied.lock().unwrap().push(a.clone());
    assert_eq!(e.get(&url, "alice-jwt", &[]).await.status, 403);
    let ended = event(&mut rx, 30, |ev| {
        matches!(ev, EngineEvent::SessionEnded { .. })
    })
    .await;
    assert_eq!(
        ended,
        EngineEvent::SessionEnded {
            session_id: a,
            reason: "revoked".into()
        }
    );
    // The viewer is gone: later requests are refused without ending anything again.
    assert_eq!(e.get(&url, "alice-jwt", &[]).await.status, 404);
    assert!(
        !std::iter::from_fn(|| rx.try_recv().ok())
            .any(|ev| matches!(ev, EngineEvent::SessionEnded { .. }))
    );
}

#[tokio::test]
async fn a_refused_request_does_not_keep_the_viewer() {
    let e = live_engine(
        json!({ "liveSessionTtlMs": 600 }),
        json!({ "channelIdleSeconds": 0 }),
    )
    .await;
    let mut rx = e.rt.events.subscribe();
    let a = sid(&open(
        &e,
        open_req(
            "13",
            vec![upstream("http://up/a", 0)],
            json!({}),
            "alice",
            "t",
        ),
    )
    .await);
    let url = format!("/api/livetv/sessions/{a}/index.m3u8");
    // Polled only with a refused credential: it still expires.
    let poll = async {
        loop {
            assert_eq!(e.get(&url, "garbage-jwt", &[]).await.status, 403);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let ended = tokio::select! {
        ev = event(&mut rx, 30, |ev| matches!(ev, EngineEvent::SessionEnded { .. })) => ev,
        _ = poll => unreachable!(),
    };
    assert_eq!(
        ended,
        EngineEvent::SessionEnded {
            session_id: a,
            reason: "expired".into()
        }
    );
}

#[tokio::test]
async fn an_expired_viewer_is_dropped_then_the_idle_upstream_closes() {
    let e = live_engine(
        json!({ "liveSessionTtlMs": 600 }),
        json!({ "channelIdleSeconds": 0 }),
    )
    .await;
    let mut rx = e.rt.events.subscribe();
    let b = sid(&open(
        &e,
        open_req("6", vec![upstream("http://up/a", 0)], json!({}), "bob", "t"),
    )
    .await);
    // bob never fetches: expired after the TTL, then the idle upstream closes.
    let ended = event(&mut rx, 30, |ev| {
        matches!(ev, EngineEvent::SessionEnded { .. })
    })
    .await;
    assert_eq!(
        ended,
        EngineEvent::SessionEnded {
            session_id: b,
            reason: "expired".into()
        }
    );
    let rel = event(&mut rx, 30, |ev| {
        matches!(ev, EngineEvent::LiveReleased { .. })
    })
    .await;
    assert_eq!(
        rel,
        EngineEvent::LiveReleased {
            capacity_token: "t".into(),
            reason: "idle".into()
        }
    );
    until("ffmpeg gone", 30, || e.ffmpeg_pids().is_empty()).await;
}

#[tokio::test]
async fn bad_requests_are_400() {
    let e = live_engine(json!({}), json!({})).await;
    let mut bad = vec![
        open_req("7", vec![], json!({}), "alice", "t"),
        open_req(
            "7",
            vec![upstream("file:///etc/passwd", 0)],
            json!({}),
            "alice",
            "t",
        ),
        open_req(
            "7",
            vec![upstream("concat:http://a|http://b", 0)],
            json!({}),
            "alice",
            "t",
        ),
        open_req(
            "7",
            vec![json!({ "url": "http://a/", "headers": { "X": "a\r\nB: c" } })],
            json!({}),
            "alice",
            "t",
        ),
        open_req(
            "7",
            vec![upstream("http://a/", 0)],
            json!({}),
            "bad owner",
            "t",
        ),
    ];
    bad[0]["upstreams"] = json!([]);
    for b in bad {
        let r = e.control("POST", "/v1/live", Some(b.clone())).await;
        assert_eq!(r.status, 400, "{b}");
    }
    assert!(
        e.control("GET", "/v1/hello", None).await.json()["features"]
            .as_array()
            .unwrap()
            .contains(&json!("live"))
    );
}

/// An upstream server: `/live.ts` streams forever, `/sniff.ts` is a playlist sent as MPEG-TS,
/// `/list.m3u8` says it is a playlist.
async fn provider() -> (String, Arc<AtomicUsize>) {
    let conns = Arc::new(AtomicUsize::new(0));
    let c = conns.clone();
    let app = Router::new()
        .route(
            "/live.ts",
            get(move || {
                c.fetch_add(1, Ordering::SeqCst);
                let s = futures_util::stream::unfold(0u32, |n| async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Some((Ok::<_, std::io::Error>(format!("TS{n:04}")), n + 1))
                });
                async move { ([("content-type", "video/mp2t")], Body::from_stream(s)) }
            }),
        )
        .route(
            "/sniff.ts",
            get(|| async {
                (
                    [("content-type", "video/mp2t")],
                    "#EXTM3U\n#EXTINF:2,\na.ts\n",
                )
            }),
        )
        .route(
            "/list.m3u8",
            get(|| async {
                (
                    [("content-type", "application/vnd.apple.mpegurl")],
                    "#EXTM3U\n",
                )
            }),
        );
    (listen(app).await, conns)
}

/// The first `n` bytes of a streamed GET.
async fn read_some(url: &str, n: usize) -> (u16, Option<String>, Vec<u8>) {
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build_http::<http_body_util::Empty<axum::body::Bytes>>();
    let res = client.get(url.parse().unwrap()).await.unwrap();
    let ct = res
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string());
    let status = res.status().as_u16();
    let mut body = res.into_body();
    let mut out = vec![];
    while out.len() < n {
        match tokio::time::timeout(Duration::from_secs(5), body.frame()).await {
            Ok(Some(Ok(f))) => out.extend(f.into_data().unwrap_or_default()),
            _ => break,
        }
    }
    (status, ct, out)
}

#[tokio::test]
async fn direct_tees_one_upstream_and_packages_a_manifest() {
    let e = live_engine(json!({}), json!({})).await;
    let (up, conns) = provider().await;
    let direct = json!({ "directPlay": true });
    let a = open(
        &e,
        open_req(
            "8",
            vec![upstream(&format!("{up}/live.ts"), 0)],
            direct.clone(),
            "alice",
            "t",
        ),
    )
    .await;
    let b = open(
        &e,
        open_req(
            "8",
            vec![upstream(&format!("{up}/live.ts"), 0)],
            direct.clone(),
            "bob",
            "t2",
        ),
    )
    .await;
    assert_eq!(
        (a["mode"].clone(), a["dvrWindowSeconds"].clone()),
        (json!("direct"), json!(0.0))
    );
    assert_eq!(
        a["playPath"],
        format!("/api/livetv/sessions/{}/direct.ts", sid(&a))
    );
    assert_eq!(b["capacityToken"], "t");
    let (sa, sb) = (sid(&a), sid(&b));
    let ua = format!(
        "{}/api/livetv/sessions/{sa}/direct.ts?token=alice-jwt",
        e.base
    );
    let ub = format!(
        "{}/api/livetv/sessions/{sb}/direct.ts?token=bob-jwt",
        e.base
    );
    let (ra, rb) = tokio::join!(read_some(&ua, 24), read_some(&ub, 24));
    for (status, ct, body) in [ra, rb] {
        assert_eq!((status, ct.as_deref()), (200, Some("video/mp2t")));
        assert!(body.len() >= 24 && body.starts_with(b"TS"), "{body:?}");
    }
    assert_eq!(
        conns.load(Ordering::SeqCst),
        1,
        "one upstream for both viewers"
    );
    // Each viewer's bytes are its own, and the engine's total holds both.
    let live = e.control("GET", "/v1/live", None).await.json();
    let served = |s: &str| {
        let v = live
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["sessionId"] == s);
        v.unwrap()["bytesServed"].as_f64().unwrap()
    };
    let node = e.control("GET", "/v1/node", None).await.json();
    assert!(served(&sa) >= 24.0 && served(&sb) >= 24.0, "{live}");
    assert!(node["egressBytes"].as_f64().unwrap() >= served(&sa) + served(&sb));
    let r = e
        .get(
            &format!("/api/livetv/sessions/{sa}/index.m3u8"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(
        (r.status, r.json()["message"].clone()),
        (404, json!("Playlist not ready yet"))
    );
    let r = e
        .get(
            &format!("/api/livetv/sessions/{sa}/seg-00000.ts"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(
        (r.status, r.json()["message"].clone()),
        (404, json!("Live TV segment not found"))
    );
    assert!(e.ffmpeg_pids().is_empty(), "direct runs no ffmpeg");

    // A playlist behind a stream's content type, or saying so, is packaged instead.
    for (ch, path) in [("10", "sniff.ts"), ("11", "list.m3u8")] {
        let url = format!("{up}/{path}");
        let m = open(
            &e,
            open_req(ch, vec![upstream(&url, 0)], direct.clone(), "alice", ch),
        )
        .await;
        assert_eq!(m["mode"], "remux", "{path}");
        assert!(m["playPath"].as_str().unwrap().ends_with("/index.m3u8"));
    }
    // A probe that names a playlist dials no connection of its own: channel 8's feed serves the
    // packaged run, which finds a stream and probes it again.
    let before = conns.load(Ordering::SeqCst);
    let mut probed = upstream(&format!("{up}/live.ts"), 0);
    probed["probedContainer"] = json!("hls");
    let m = open(&e, open_req("13", vec![probed], direct, "alice", "t13")).await;
    assert_eq!(m["mode"], "remux");
    assert_eq!(conns.load(Ordering::SeqCst), before);
}

#[tokio::test]
async fn a_vetted_upstream_refuses_internal_addresses() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let (up, _) = provider().await;
    let named = "http://localhost:9/x".to_string();
    let direct = json!({ "directPlay": true });
    for (n, url) in [format!("{up}/live.ts"), named].into_iter().enumerate() {
        let mut u = upstream(&url, 0);
        u["vetted"] = json!(true);
        let r = e
            .control(
                "POST",
                "/v1/live",
                Some(open_req(
                    &format!("v{n}"),
                    vec![u],
                    direct.clone(),
                    "alice",
                    "t",
                )),
            )
            .await;
        assert_eq!(r.status, 503, "{url}");
        let err = loop {
            if let Some((_, Some(err))) =
                attempt(&event(&mut rx, 30, |ev| attempt(ev).is_some()).await)
            {
                break err.to_string();
            }
        };
        assert!(err.contains("Refused") || err.contains("internal"), "{err}");
    }
}

/// A provider that accepts one connection at a time: `/live.ts` and `/auth.ts` (401 without
/// credentials, `/picky.ts`: 403) stream `chunk` bytes every `every`.
#[derive(Clone)]
struct Single {
    url: String,
    /// Connections accepted, and refused because one was open.
    total: Arc<AtomicUsize>,
    refused: Arc<AtomicUsize>,
    open: Arc<AtomicUsize>,
    /// Bumped to cut the open response.
    cuts: Arc<AtomicUsize>,
    silent: Arc<std::sync::atomic::AtomicBool>,
}

struct Open(Arc<AtomicUsize>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn single(chunk: usize, every: Duration) -> Single {
    let mut p = Single {
        url: String::new(),
        total: Default::default(),
        refused: Default::default(),
        open: Default::default(),
        cuts: Default::default(),
        silent: Default::default(),
    };
    let state = p.clone();
    let serve = move || {
        let p = state.clone();
        async move {
            if p.open.fetch_add(1, Ordering::SeqCst) > 0 {
                p.open.fetch_sub(1, Ordering::SeqCst);
                p.refused.fetch_add(1, Ordering::SeqCst);
                return (axum::http::StatusCode::FORBIDDEN, Body::empty());
            }
            p.total.fetch_add(1, Ordering::SeqCst);
            let (guard, born) = (Open(p.open.clone()), p.cuts.load(Ordering::SeqCst));
            let s = futures_util::stream::unfold((p, guard), move |(p, guard)| async move {
                tokio::time::sleep(every).await;
                while p.silent.load(Ordering::SeqCst) {
                    tokio::time::sleep(every).await;
                }
                let mut bytes = vec![b'x'; chunk];
                bytes[0] = 0x47;
                (p.cuts.load(Ordering::SeqCst) == born)
                    .then_some((Ok::<_, std::io::Error>(bytes), (p, guard)))
            });
            (axum::http::StatusCode::OK, Body::from_stream(s))
        }
    };
    let app = Router::new()
        .route("/live.ts", get(serve.clone()))
        .route(
            "/auth.ts",
            get(|| async { axum::http::StatusCode::UNAUTHORIZED }),
        )
        .route(
            "/picky.ts",
            get(|| async { axum::http::StatusCode::FORBIDDEN }),
        );
    p.url = listen(app).await;
    p
}

/// A live `direct.ts` response, read as the test asks.
struct Watch(hyper::body::Incoming);

impl Watch {
    async fn start(e: &Engine, sid: &str, token: &str) -> Self {
        let url = format!(
            "{}/api/livetv/sessions/{sid}/direct.ts?token={token}",
            e.base
        );
        let client =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build_http::<http_body_util::Empty<axum::body::Bytes>>();
        let res = client.get(url.parse().unwrap()).await.unwrap();
        assert_eq!(res.status(), 200);
        Self(res.into_body())
    }

    /// Reads `n` more bytes; panics if the stream ends or stalls first.
    async fn read(&mut self, n: usize) -> Vec<u8> {
        let mut got = vec![];
        while got.len() < n {
            let f = tokio::time::timeout(Duration::from_secs(10), self.0.frame()).await;
            let f = f.expect("stalled").expect("stream ended").unwrap();
            got.extend(f.into_data().unwrap_or_default());
        }
        got
    }
}

/// A channel never probed.
fn unprobed(url: &str) -> Value {
    json!({ "url": url, "priority": 0 })
}

async fn pipes(e: &Engine) -> Vec<Value> {
    let r = e.control("GET", "/v1/live/pipes", None).await;
    assert_eq!(r.status, 200, "{}", r.text());
    r.json().as_array().unwrap().clone()
}

#[tokio::test]
async fn one_connection_feeds_every_mode_quality_and_probe() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let p = single(188, Duration::from_millis(20)).await;
    let url = format!("{}/live.ts", p.url);
    let mut sids = vec![];
    for (n, caps) in [
        json!({}),
        json!({ "directPlay": true }),
        json!({ "directPlay": false, "maxBitrateBps": 1000000 }),
        json!({ "directPlay": false, "maxBitrateBps": 3000000, "useTs": true }),
    ]
    .into_iter()
    .enumerate()
    {
        let a = open(
            &e,
            open_req("1", vec![unprobed(&url)], caps, "alice", &format!("t{n}")),
        )
        .await;
        sids.push(sid(&a));
    }
    Watch::start(&e, &sids[1], "alice-jwt")
        .await
        .read(600)
        .await;
    assert_eq!(
        (
            p.total.load(Ordering::SeqCst),
            p.refused.load(Ordering::SeqCst)
        ),
        (1, 0),
        "probes, runs and viewers share the connection"
    );
    let list = pipes(&e).await;
    assert_eq!(list.len(), 4, "{list:?}");
    let connection = list[0]["connection"].clone();
    assert!(connection.is_string(), "{list:?}");
    for pipe in &list {
        assert_eq!(pipe["connection"], connection, "{list:?}");
        assert_eq!(pipe["viewers"], 1);
    }
    let snaps = e.control("GET", "/v1/live", None).await.json();
    assert!(
        snaps
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["connection"] == connection),
        "{snaps}"
    );
    let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    let EngineEvent::LiveAttempt {
        connection: named, ..
    } = &ok
    else {
        unreachable!()
    };
    assert_eq!(named.as_deref(), connection.as_str());
    // ffmpeg reads the loopback feed, without reconnecting and past no proxy.
    for dir in live_dirs(&e) {
        let argv = std::fs::read_to_string(dir.join("argv.log")).unwrap();
        assert!(argv.contains("\"http://127.0.0.1:"), "{argv}");
        assert!(
            !argv.contains(&url) && !argv.contains("-reconnect"),
            "{argv}"
        );
    }

    // At capacity, the running connection is still joined; an idle pipe stays listed.
    let mut full = unprobed(&url);
    full["atCapacity"] = json!(true);
    let mut req = open_req("2", vec![full], json!({}), "bob", "t9");
    req["atCapacity"] = json!(true);
    open(&e, req).await;
    assert_eq!(
        e.control("DELETE", &format!("/v1/sessions/{}", sids[0]), None)
            .await
            .status,
        204
    );
    let list = pipes(&e).await;
    let idle = list.iter().find(|p| p["capacityToken"] == "t0").unwrap();
    assert_eq!(
        (idle["viewers"].clone(), idle["connection"].clone()),
        (json!(0), connection)
    );
    assert_eq!(p.total.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn three_cuts_are_invisible_to_the_pipe() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let p = single(188, Duration::from_millis(20)).await;
    let a = open(
        &e,
        open_req(
            "1",
            vec![unprobed(&format!("{}/live.ts", p.url))],
            json!({ "directPlay": true }),
            "alice",
            "t",
        ),
    )
    .await;
    let mut viewer = Watch::start(&e, &sid(&a), "alice-jwt").await;
    viewer.read(600).await;
    let connection = pipes(&e).await[0]["connection"].clone();
    for cut in 1..=3 {
        p.cuts.fetch_add(1, Ordering::SeqCst);
        until("reconnected", 20, || p.total.load(Ordering::SeqCst) > cut).await;
        // Past the backlog's worth of the old connection.
        viewer.read(2000).await;
    }
    let snap = e.control("GET", "/v1/live", None).await.json();
    assert_eq!(
        (snap[0]["connection"].clone(), snap[0]["restarts"].clone()),
        (connection, json!(0))
    );
    while let Ok(ev) = rx.try_recv() {
        assert!(attempt(&ev).is_none_or(|(_, err)| err.is_none()), "{ev:?}");
    }
}

#[tokio::test]
async fn a_feed_gone_silent_fails_over() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let (one, two) = (
        single(188, Duration::from_millis(20)).await,
        single(188, Duration::from_millis(20)).await,
    );
    let ups = vec![
        unprobed(&format!("{}/live.ts", one.url)),
        json!({ "url": format!("{}/live.ts", two.url), "priority": 1 }),
    ];
    let a = open(
        &e,
        open_req("1", ups, json!({ "directPlay": true }), "alice", "t"),
    )
    .await;
    let first = event(&mut rx, 5, |ev| attempt(ev) == Some((0, None))).await;
    let mut viewer = Watch::start(&e, &sid(&a), "alice-jwt").await;
    viewer.read(600).await;
    one.silent.store(true, Ordering::SeqCst);
    let failed = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&failed), Some((0, Some("no data for 15 s"))));
    let ok = event(&mut rx, 30, |ev| attempt(ev) == Some((1, None))).await;
    let id = |ev: &EngineEvent| match ev {
        EngineEvent::LiveAttempt { connection, .. } => connection.clone(),
        _ => None,
    };
    assert_eq!(id(&failed), id(&first));
    assert_ne!(id(&ok), id(&first));
    // The same response goes on with the next upstream.
    viewer.read(2000).await;
}

#[tokio::test]
async fn a_direct_joiner_is_not_dropped_by_its_own_backlog() {
    let e = live_engine(json!({}), json!({})).await;
    // 64 KiB every 20 ms: the 4 MiB backlog is full after 1.3 s.
    let p = single(64 << 10, Duration::from_millis(20)).await;
    let direct = json!({ "directPlay": true });
    let url = format!("{}/live.ts", p.url);
    let req = |owner: &str| open_req("1", vec![unprobed(&url)], direct.clone(), owner, owner);
    let a = open(&e, req("alice")).await;
    let mut first = Watch::start(&e, &sid(&a), "alice-jwt").await;
    let reading = tokio::spawn(async move {
        loop {
            first.read(1 << 20).await;
        }
    });
    tokio::time::sleep(Duration::from_secs(2)).await;
    let b = open(&e, req("bob")).await;
    let mut joiner = Watch::start(&e, &sid(&b), "bob-jwt").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The backlog at once, then the live bytes.
    joiner.read(8 << 20).await;
    reading.abort();
    assert_eq!(p.total.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_refused_status_leaves_the_url_and_its_credentials_to_ffmpeg() {
    let p = single(188, Duration::from_millis(20)).await;
    for path in ["auth.ts", "picky.ts"] {
        let e = live_engine(json!({}), json!({})).await;
        let mut rx = e.rt.events.subscribe();
        let url = format!("{}/{path}", p.url).replace("http://", "http://user:pass@");
        open(
            &e,
            open_req("1", vec![upstream(&url, 0)], json!({}), "alice", "t"),
        )
        .await;
        let ok = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
        assert_eq!(attempt(&ok), Some((0, None)));
        assert_eq!(arg_after(&runs(&e)[0], "-i"), Some(url));
        assert!(pipes(&e).await[0]["connection"].is_string());
    }
}

#[tokio::test]
async fn a_vetted_upstream_takes_no_unvetted_feed() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let p = single(188, Duration::from_millis(20)).await;
    let url = format!("{}/live.ts", p.url);
    open(
        &e,
        open_req("1", vec![upstream(&url, 0)], json!({}), "alice", "lan"),
    )
    .await;
    let mut vetted = upstream(&url, 0);
    vetted["vetted"] = json!(true);
    for (ch, caps) in [("2", json!({})), ("3", json!({ "directPlay": true }))] {
        let req = open_req(ch, vec![vetted.clone()], caps, "alice", ch);
        let r = e.control("POST", "/v1/live", Some(req)).await;
        assert_eq!(r.status, 503, "{}", r.text());
        let failed = event(&mut rx, 30, |ev| matches!(attempt(ev), Some((_, Some(_))))).await;
        let err = attempt(&failed).unwrap().1.unwrap();
        assert!(err.contains("internal"), "{err}");
    }
    assert_eq!(p.total.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn playlist_pipes_each_keep_a_connection_of_their_own() {
    let base = playlists().await;
    let e = live_engine(json!({}), json!({})).await;
    let url = format!("{base}/manifest-dies/master.m3u8");
    for caps in [json!({}), json!({ "useTs": true })] {
        open(
            &e,
            open_req("1", vec![upstream(&url, 0)], caps, "alice", "t"),
        )
        .await;
    }
    let list = pipes(&e).await;
    assert_eq!(list.len(), 2);
    assert_ne!(list[0]["connection"], list[1]["connection"], "{list:?}");
}

/// `url` as the first upstream, `backup` as the second.
fn backed(url: &str, backup: &Single) -> Vec<Value> {
    vec![
        upstream(url, 0),
        upstream(&format!("{}/live.ts", backup.url), 1),
    ]
}

#[tokio::test]
async fn a_provider_serving_clips_fails_over_after_four() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let total = Arc::new(AtomicUsize::new(0));
    let t = total.clone();
    let app = Router::new().route(
        "/clip.ts",
        get(move || {
            t.fetch_add(1, Ordering::SeqCst);
            let s = futures_util::stream::iter([Ok::<_, std::io::Error>(vec![0x47u8; 1880])]);
            async move { Body::from_stream(s) }
        }),
    );
    let url = format!("{}/clip.ts", listen(app).await);
    let backup = single(188, Duration::from_millis(20)).await;
    let direct = json!({ "directPlay": true });
    open(
        &e,
        open_req("1", backed(&url, &backup), direct, "alice", "t"),
    )
    .await;
    let failed = event(&mut rx, 30, |ev| matches!(attempt(ev), Some((_, Some(_))))).await;
    assert_eq!(attempt(&failed), Some((0, Some("upstream closed"))));
    event(&mut rx, 10, |ev| attempt(ev) == Some((1, None))).await;
    assert_eq!(total.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn a_failover_at_start_releases_the_probed_connection_first() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let p = single(188, Duration::from_millis(20)).await;
    let ups = vec![
        unprobed(&format!("{}/live.ts?q=1", p.url)),
        json!({ "url": format!("{}/live.ts?q=2", p.url), "priority": 1 }),
    ];
    open(&e, open_req("firstfails", ups, json!({}), "alice", "t")).await;
    let failed = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert!(matches!(attempt(&failed), Some((0, Some(_)))));
    event(&mut rx, 30, |ev| attempt(ev) == Some((1, None))).await;
    assert_eq!(
        (
            p.total.load(Ordering::SeqCst),
            p.refused.load(Ordering::SeqCst)
        ),
        (2, 0)
    );
}

#[tokio::test]
async fn a_playlist_arriving_after_the_sniff_window_fails_over() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let app = Router::new().route(
        "/late.ts",
        get(|| async {
            let s = futures_util::stream::once(async {
                tokio::time::sleep(Duration::from_secs(6)).await;
                Ok::<_, std::io::Error>("#EXTM3U\n#EXT-X-TARGETDURATION:2\n")
            });
            Body::from_stream(s.chain(futures_util::stream::pending()))
        }),
    );
    let url = format!("{}/late.ts", listen(app).await);
    let backup = single(188, Duration::from_millis(20)).await;
    let direct = json!({ "directPlay": true });
    let a = open(
        &e,
        open_req("1", backed(&url, &backup), direct, "alice", "t"),
    )
    .await;
    let mut viewer = Watch::start(&e, &sid(&a), "alice-jwt").await;
    let failed = event(&mut rx, 30, |ev| matches!(attempt(ev), Some((_, Some(_))))).await;
    assert_eq!(attempt(&failed), Some((0, Some("upstream is a playlist"))));
    viewer.read(600).await;
}

#[tokio::test]
async fn an_hls_open_asks_for_the_playlist_no_more_than_it_must() {
    let direct = json!({ "directPlay": true });
    // Stored as HLS: the run's own read. Unknown: the feed's look first, once for the whole open.
    for (path, stored, caps, requests) in [
        ("manifest", true, json!({}), 1),
        ("manifest", false, json!({}), 2),
        ("noprobe/manifest", false, direct, 1),
    ] {
        // A provider per case: the earlier engines' pipes go on reading theirs.
        let total = Arc::new(AtomicUsize::new(0));
        let t = total.clone();
        let app = Router::new().route(
            &format!("/{path}/index.m3u8"),
            get(move || {
                t.fetch_add(1, Ordering::SeqCst);
                async { "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg1.ts\n" }
            }),
        );
        let url = format!("{}/{path}/index.m3u8", listen(app).await);
        let e = live_engine(json!({}), json!({})).await;
        let mut u = unprobed(&url);
        if stored {
            u["probedVideoCodec"] = json!("h264");
            u["probedContainer"] = json!("hls");
        }
        open(&e, open_req("1", vec![u], caps, "alice", "t")).await;
        assert_eq!(total.load(Ordering::SeqCst), requests, "{path} {stored}");
    }
}

#[tokio::test]
async fn a_packaged_feed_gone_silent_fails_over() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let one = single(188, Duration::from_millis(20)).await;
    let backup = single(188, Duration::from_millis(20)).await;
    let url = format!("{}/live.ts", one.url);
    open(
        &e,
        open_req("1", backed(&url, &backup), json!({}), "alice", "t"),
    )
    .await;
    event(&mut rx, 5, |ev| attempt(ev) == Some((0, None))).await;
    one.silent.store(true, Ordering::SeqCst);
    let failed = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&failed), Some((0, Some("no data for 15 s"))));
    event(&mut rx, 30, |ev| attempt(ev) == Some((1, None))).await;
}

#[tokio::test]
async fn a_provider_refusing_every_reconnect_fails_over() {
    let e = live_engine(json!({}), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let total = Arc::new(AtomicUsize::new(0));
    let t = total.clone();
    let app = Router::new().route(
        "/once.ts",
        get(move || {
            let first = t.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                let s = futures_util::stream::iter([Ok::<_, std::io::Error>(vec![0x47u8; 1880])]);
                match first {
                    true => (axum::http::StatusCode::OK, Body::from_stream(s)),
                    false => (axum::http::StatusCode::FORBIDDEN, Body::empty()),
                }
            }
        }),
    );
    let url = format!("{}/once.ts", listen(app).await);
    let backup = single(188, Duration::from_millis(20)).await;
    open(
        &e,
        open_req("1", backed(&url, &backup), json!({}), "alice", "t"),
    )
    .await;
    event(&mut rx, 30, |ev| attempt(ev) == Some((0, None))).await;
    let failed = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&failed), Some((0, Some("upstream closed"))));
    event(&mut rx, 30, |ev| attempt(ev) == Some((1, None))).await;
    let asked = total.load(Ordering::SeqCst);
    assert!((3..=8).contains(&asked), "backing off, then over: {asked}");
}

#[tokio::test]
async fn a_header_only_or_sized_answer_is_the_openers_and_ffmpegs_own() {
    let app = Router::new()
        .route(
            "/stream.flv",
            get(|| async {
                let head = futures_util::stream::iter([b"FLV\x01\x05\0\0\0\x09".to_vec()]);
                let rest = futures_util::stream::unfold((), |()| async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Some((vec![b'x'; 188], ()))
                });
                Body::from_stream(head.chain(rest).map(Ok::<_, std::io::Error>))
            }),
        )
        .route("/file.ts", get(|| async { vec![0x47u8; 188 * 100] }));
    let base = listen(app).await;
    for (path, head) in [("stream.flv", &b"FLV"[..]), ("file.ts", &[0x47][..])] {
        let e = live_engine(json!({}), json!({})).await;
        let url = format!("{base}/{path}");
        let direct = json!({ "directPlay": true });
        let a = open(
            &e,
            open_req("1", vec![upstream(&url, 0)], direct, "alice", "a"),
        )
        .await;
        let got = Watch::start(&e, &sid(&a), "alice-jwt")
            .await
            .read(1000)
            .await;
        assert!(got.starts_with(head), "{path}: {:?}", &got[..9]);
        let req = open_req("2", vec![upstream(&url, 0)], json!({}), "alice", "b");
        open(&e, req).await;
        assert_eq!(arg_after(&runs(&e)[0], "-i"), Some(url), "{path}");
        let list = pipes(&e).await;
        assert_ne!(list[0]["connection"], list[1]["connection"], "{list:?}");
    }
}

#[tokio::test]
async fn conversion_off_refuses_a_channel_to_convert_and_skips_such_a_failover() {
    let e = live_engine(json!({}), json!({})).await;
    let mut config = e.control("GET", "/v1/config", None).await.json();
    config["revision"] = json!(3);
    config["streaming"]["videoConversionMaxHeight"] = json!(0);
    let put = e.control("PUT", "/v1/config", Some(config)).await;
    assert_eq!(put.status, 200, "{}", put.text());
    let hevc = |priority| json!({ "url": "http://up/hevc", "priority": priority, "probedVideoCodec": "hevc" });
    let body = open_req("30", vec![hevc(0)], json!({}), "alice", "t");
    let r = e.control("POST", "/v1/live", Some(body)).await;
    assert_eq!(r.status, 409, "{}", r.text());
    assert_eq!(r.json()["code"], "live_conversion_off");
    assert!(live_dirs(&e).is_empty());

    let mut rx = e.rt.events.subscribe();
    let ups = vec![
        upstream("http://up/dies", 0),
        hevc(1),
        upstream("http://up/ok", 2),
    ];
    let asked = json!({ "maxBitrateBps": 3e6 });
    let a = open(&e, open_req("31", ups, asked, "alice", "t")).await;
    assert_eq!(a["mode"], "remux");
    let first = event(&mut rx, 30, |ev| attempt(ev).is_some()).await;
    assert_eq!(attempt(&first), Some((0, None)));
    std::fs::write(live_dirs(&e)[0].join("die"), b"").unwrap();
    loop {
        let next = event(&mut rx, 60, |ev| attempt(ev).is_some()).await;
        if attempt(&next) == Some((2, None)) {
            break;
        }
    }
    let runs = runs(&e);
    assert!(
        runs.iter()
            .all(|r| !r.contains(&"http://up/hevc".to_string())),
        "{runs:?}"
    );
}
