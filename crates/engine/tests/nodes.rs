//! The front's registry of playback nodes: adoption, version check, config projection, poll and
//! health, `GET /v1/nodes`. Fake nodes answer what a node answers; one real node listener checks
//! the contract end to end. Spec: `docs/spec/nodes.md` P13, P16, P18-P20.
#![cfg(unix)]
mod runtime_common;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::get,
};
use fliks_engine::lock::Locked;
use fliks_engine::node::{self, NodeIdentity, NodeRole};
use fliks_engine::nodes::NodesPace;
use fliks_engine::runtime::Runtime;
use fliks_engine_core::api::{EngineEvent, HostCaps, HwAccel, JobKind, LeasedJob, MediaInfo};
use runtime_common::*;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const TOKEN_T: &str = "fkn_node";

/// What a node answers, with switches to make it misbehave.
struct Fake {
    token: String,
    version: Mutex<String>,
    protocol: AtomicU32,
    instance: Mutex<String>,
    update: Mutex<Option<Value>>,
    /// The node's configuration revision.
    rev: AtomicU32,
    puts: Mutex<Vec<Value>>,
    polls: AtomicUsize,
    /// `GET /v1/node` is 404: an engine that predates the nodes.
    old: AtomicBool,
    /// Every route answers 500.
    broken: AtomicBool,
}

fn fake_state(token: &str) -> Arc<Fake> {
    Arc::new(Fake {
        token: token.into(),
        version: Mutex::new(VERSION.into()),
        protocol: AtomicU32::new(1),
        instance: Mutex::new("inst-1".into()),
        update: Mutex::new(None),
        rev: AtomicU32::new(0),
        puts: Mutex::new(vec![]),
        polls: AtomicUsize::new(0),
        old: AtomicBool::new(false),
        broken: AtomicBool::new(false),
    })
}

fn auth(f: &Fake, h: &HeaderMap) -> Result<(), StatusCode> {
    if f.broken.load(Ordering::SeqCst) {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    match h.get("authorization").and_then(|v| v.to_str().ok()) {
        Some(v) if v == format!("Bearer {}", f.token) => Ok(()),
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

fn caps(hw: HwAccel) -> Value {
    let mut c = serde_json::to_value(HostCaps::default()).unwrap();
    c["hwAccel"] = serde_json::to_value(hw).unwrap();
    c
}

async fn node_route(State(f): State<Arc<Fake>>, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    auth(&f, &h)?;
    f.polls.fetch_add(1, Ordering::SeqCst);
    if f.old.load(Ordering::SeqCst) {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut v = json!({
        "instanceId": f.instance.lock().unwrap().clone(),
        "engineVersion": f.version.lock().unwrap().clone(),
        "protocolVersion": f.protocol.load(Ordering::SeqCst),
        "devices": [{
            "id": "gpu0", "name": "RTX", "hwAccel": "nvenc", "hostCaps": caps(HwAccel::Nvenc),
            "playbackReads": 2, "saturated": false, "usable": true
        }],
        "cpu": { "hostCaps": caps(HwAccel::None), "playbackRuns": 1, "ffmpegSlots": 4, "saturated": false },
        "cacheUsedBytes": 1234.0
    });
    if let Some(u) = f.update.lock().unwrap().clone() {
        v["update"] = u;
    }
    Ok(Json(v))
}

async fn hello_route(State(f): State<Arc<Fake>>, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    auth(&f, &h)?;
    Ok(Json(json!({
        "engineVersion": f.version.lock().unwrap().clone(),
        "protocolVersion": f.protocol.load(Ordering::SeqCst),
        "features": [], "instanceId": f.instance.lock().unwrap().clone(), "jobFamilies": []
    })))
}

async fn get_config(State(f): State<Arc<Fake>>, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    auth(&f, &h)?;
    Ok(Json(json!({ "revision": f.rev.load(Ordering::SeqCst) })))
}

async fn put_config(
    State(f): State<Arc<Fake>>,
    h: HeaderMap,
    Json(c): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    auth(&f, &h)?;
    let rev = c["revision"].as_u64().unwrap() as u32;
    if rev < f.rev.load(Ordering::SeqCst) {
        return Err(StatusCode::CONFLICT);
    }
    f.rev.store(rev, Ordering::SeqCst);
    f.puts.lock().unwrap().push(c.clone());
    Ok(Json(c))
}

/// A fake node on a listener: `(url, state)`.
async fn fake(token: &str) -> (String, Arc<Fake>) {
    let f = fake_state(token);
    let url = listen(
        Router::new()
            .route("/v1/node", get(node_route))
            .route("/v1/hello", get(hello_route))
            .route("/v1/config", get(get_config).put(put_config))
            .with_state(f.clone()),
    )
    .await;
    (url, f)
}

struct Front {
    rt: Arc<Runtime>,
    base: String,
    _root: TempDir,
}

/// A front engine whose nodes are polled every 50 ms and called down after 400 ms of silence.
async fn front() -> Front {
    let root = temp_dir("front");
    let rt = Runtime::with_tools(
        host(HwAccel::None, "/dev/dri/renderD128", "signal"),
        fliks_engine::cache::Cache::new(root.to_path_buf(), None),
        "/bin/false".into(),
        "ffprobe".into(),
        "fpcalc".into(),
    );
    rt.nodes.set_pace(NodesPace {
        poll: Duration::from_millis(50),
        contact: Duration::from_millis(400),
        ..NodesPace::default()
    });
    let base = listen(fliks_engine::router(TOKEN.into(), rt.clone())).await;
    Front {
        rt,
        base,
        _root: root,
    }
}

fn member(id: &str, url: &str, token: &str) -> Value {
    json!({
        "id": id, "name": format!("node {id}"), "url": url, "token": token,
        "pathAccess": "shared",
        "pathMappings": [{ "from": "/media", "to": "/mnt/media" }],
        "maxSessions": 4,
        "settings": { "ffmpegSlots": 3 }
    })
}

impl Front {
    async fn put(&self, revision: u32, members: Vec<Value>, streaming: Value) {
        let r = http(
            "PUT",
            &format!("{}/v1/config", self.base),
            &[("authorization", &format!("Bearer {TOKEN}"))],
            Some(json!({
                "revision": revision,
                "hostUrl": "http://host.example", "hostToken": "host-secret",
                "worker": true, "logEvents": true, "downloadsTotalRateBps": 1000,
                "streaming": streaming,
                "lifetime": { "liveSessionTtlMs": 1234, "maxSessionsPerOwner": 2 },
                "nodes": { "policy": "prefer", "members": members }
            })),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.text());
    }

    async fn nodes(&self) -> Value {
        let r = http(
            "GET",
            &format!("{}/v1/nodes", self.base),
            &[("authorization", &format!("Bearer {TOKEN}"))],
            None,
        )
        .await;
        assert_eq!(r.status, 200);
        r.json()
    }

    async fn state(&self, i: usize) -> String {
        self.nodes().await[i]["state"].as_str().unwrap_or("").into()
    }

    async fn until_state(&self, i: usize, state: &str) {
        until_async(&format!("node {i} is {state}"), 10, || async {
            self.state(i).await == state
        })
        .await;
    }
}

/// The `NodeStateChanged` events received so far: `(id, state, error)`.
fn changes(
    rx: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
) -> Vec<(String, String, Option<String>)> {
    let mut out = vec![];
    while let Ok(e) = rx.try_recv() {
        if let EngineEvent::NodeStateChanged { id, state, error } = e {
            out.push((
                id,
                serde_json::to_value(state)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .into(),
                error,
            ));
        }
    }
    out
}

#[tokio::test]
async fn a_front_without_nodes_lists_none() {
    let f = front().await;
    assert_eq!(f.nodes().await, json!([]));
}

#[tokio::test]
async fn a_matching_node_goes_up_and_is_told_the_projection() {
    let (url, node) = fake(TOKEN_T).await;
    let f = front().await;
    let mut rx = f.rt.events.subscribe();
    f.put(
        1,
        vec![member("t1", &url, TOKEN_T)],
        json!({ "segmentDuration": 6.0, "ffmpegSlots": 99 }),
    )
    .await;
    f.until_state(0, "up").await;
    let n = &f.nodes().await[0];
    assert_eq!(n["id"], "t1");
    assert_eq!(n["name"], "node t1");
    assert_eq!(n["url"], url);
    assert_eq!(n["engineVersion"], VERSION);
    assert_eq!(n["instanceId"], "inst-1");
    assert_eq!(n["maxSessions"], 4);
    assert_eq!(
        (n["sessions"].clone(), n["transcodes"].clone()),
        (json!(0), json!(0))
    );
    assert_eq!(n["cacheUsedBytes"], 1234.0);
    assert_eq!(
        n["cpu"],
        json!({ "playbackRuns": 1, "ffmpegSlots": 4, "saturated": false })
    );
    let d = &n["devices"][0];
    assert_eq!(
        (d["id"].clone(), d["playbackReads"].clone()),
        (json!("gpu0"), json!(2))
    );
    assert_eq!(
        d["encoders"],
        json!([
            "hevc_nvenc",
            "hevc_nvenc_main10",
            "hevc_nvenc_hlg",
            "av1_nvenc",
            "av1_nvenc_hdr10",
            "av1_nvenc_hlg",
            "h264_nvenc"
        ])
    );
    let now = fliks_engine::runtime::now_ms() as f64;
    let at = n["lastContactMs"].as_f64().unwrap();
    assert!(
        now - at < 5000.0 && at <= now,
        "epoch ms of the last contact: {at} vs {now}"
    );
    assert!(n.get("error").is_none() && n.get("update").is_none());

    let puts = node.puts.lock().unwrap().clone();
    assert_eq!(puts.len(), 1, "{puts:?}");
    let c = &puts[0];
    assert_eq!(c["revision"], 1);
    assert_eq!(c["streaming"]["segmentDuration"], 6.0);
    assert_eq!(
        c["streaming"]["ffmpegSlots"], 3,
        "the member's, not the front's"
    );
    assert_eq!(c["lifetime"]["liveSessionTtlMs"], 1234);
    assert_eq!(c["lifetime"]["maxSessionsPerOwner"], u32::MAX);
    assert_eq!(
        c["pathMappings"],
        json!([{ "from": "/media", "to": "/mnt/media" }])
    );
    for k in [
        "hostUrl",
        "hostToken",
        "worker",
        "logEvents",
        "downloadsTotalRateBps",
        "nodes",
    ] {
        assert!(c.get(k).is_none(), "{k} stays on the front: {c}");
    }
    assert_eq!(changes(&mut rx), [("t1".into(), "up".into(), None)]);
}

#[tokio::test]
async fn a_changed_front_config_is_projected_again_with_the_next_revision() {
    let (url, node) = fake(TOKEN_T).await;
    let f = front().await;
    f.put(1, vec![member("t1", &url, TOKEN_T)], json!({})).await;
    f.until_state(0, "up").await;
    f.put(
        2,
        vec![member("t1", &url, TOKEN_T)],
        json!({ "segmentDuration": 4.0 }),
    )
    .await;
    until("the second push", 10, || {
        node.puts.lock().unwrap().len() == 2
    })
    .await;
    let puts = node.puts.lock().unwrap().clone();
    assert_eq!(
        (
            puts[1]["revision"].clone(),
            puts[1]["streaming"]["segmentDuration"].clone()
        ),
        (json!(2), json!(4.0))
    );
    // An input the node does not hold changes nothing for it.
    f.put(
        3,
        vec![member("t1", &url, TOKEN_T)],
        json!({ "segmentDuration": 4.0 }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(node.puts.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_member_edit_keeps_its_link_and_a_new_token_or_url_makes_a_new_one() {
    let (url, node) = fake(TOKEN_T).await;
    let f = front().await;
    let mut rx = f.rt.events.subscribe();
    f.put(1, vec![member("t1", &url, TOKEN_T)], json!({})).await;
    f.until_state(0, "up").await;
    let mut edited = member("t1", &url, TOKEN_T);
    edited["maxSessions"] = 9.into();
    edited["settings"] = json!({ "ffmpegSlots": 7 });
    f.put(2, vec![edited], json!({})).await;
    until_async("the edit shows", 10, || async {
        f.nodes().await[0]["maxSessions"] == 9
    })
    .await;
    until("the new settings are pushed", 10, || {
        node.puts.lock().unwrap().len() == 2
    })
    .await;
    assert_eq!(node.puts.lock().unwrap()[1]["streaming"]["ffmpegSlots"], 7);
    assert_eq!(
        changes(&mut rx).len(),
        1,
        "no state change: still the one link"
    );
    // Another token: the node refuses it.
    f.put(3, vec![member("t1", &url, "fkn_other")], json!({}))
        .await;
    f.until_state(0, "unauthorized").await;
    assert!(f.nodes().await[0].get("error").is_none());
    // Back to the right one: connecting again, up again, the config pushed again.
    f.put(4, vec![member("t1", &url, TOKEN_T)], json!({})).await;
    f.until_state(0, "up").await;
    assert_eq!(node.puts.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn a_dropped_member_stops_being_polled() {
    let (url, node) = fake(TOKEN_T).await;
    let f = front().await;
    f.put(1, vec![member("t1", &url, TOKEN_T)], json!({})).await;
    f.until_state(0, "up").await;
    f.put(2, vec![], json!({})).await;
    assert_eq!(f.nodes().await, json!([]));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let seen = node.polls.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        node.polls.load(Ordering::SeqCst),
        seen,
        "no poll after the drop"
    );
}

#[tokio::test]
async fn members_keep_the_config_order() {
    let (a, _) = fake(TOKEN_T).await;
    let (b, _) = fake(TOKEN_T).await;
    let f = front().await;
    f.put(
        1,
        vec![member("t2", &b, TOKEN_T), member("t1", &a, TOKEN_T)],
        json!({}),
    )
    .await;
    let ids: Vec<Value> = f
        .nodes()
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].clone())
        .collect();
    assert_eq!(ids, [json!("t2"), json!("t1")]);
}

#[tokio::test]
async fn a_refused_connection_is_down_at_once_and_a_bad_url_is_misconfigured() {
    let unused = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let f = front().await;
    let mut rx = f.rt.events.subscribe();
    f.put(
        1,
        vec![
            member("t1", &unused, TOKEN_T),
            member("t2", "ftp://node", TOKEN_T),
        ],
        json!({}),
    )
    .await;
    f.until_state(0, "down").await;
    let n = f.nodes().await;
    assert!(
        n[0]["error"]
            .as_str()
            .unwrap()
            .starts_with("connection failed"),
        "{n}"
    );
    assert!(n[0].get("lastContactMs").is_none());
    assert_eq!(n[1]["state"], "misconfigured");
    assert!(n[1]["error"].is_string());
    let ev = changes(&mut rx);
    assert!(
        ev.iter().any(|e| e.0 == "t2" && e.1 == "misconfigured"),
        "{ev:?}"
    );
}

#[tokio::test]
async fn silence_is_down_after_the_contact_window_and_a_return_is_pushed_again() {
    let (url, node) = fake(TOKEN_T).await;
    let f = front().await;
    let mut rx = f.rt.events.subscribe();
    f.put(1, vec![member("t1", &url, TOKEN_T)], json!({})).await;
    f.until_state(0, "up").await;
    node.broken.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(f.state(0).await, "up", "one failed poll is not yet a loss");
    f.until_state(0, "down").await;
    assert!(f.nodes().await[0]["error"].is_string());
    node.broken.store(false, Ordering::SeqCst);
    f.until_state(0, "up").await;
    assert_eq!(
        node.puts.lock().unwrap().len(),
        2,
        "a node that came back is configured again"
    );
    let states: Vec<String> = changes(&mut rx).into_iter().map(|e| e.1).collect();
    assert_eq!(states, ["up", "down", "up"]);
}

#[tokio::test]
async fn a_new_instance_is_a_loss_then_a_return() {
    let (url, node) = fake(TOKEN_T).await;
    let f = front().await;
    let mut rx = f.rt.events.subscribe();
    f.put(1, vec![member("t1", &url, TOKEN_T)], json!({})).await;
    f.until_state(0, "up").await;
    *node.instance.lock().unwrap() = "inst-2".into();
    until("configured again", 10, || {
        node.puts.lock().unwrap().len() == 2
    })
    .await;
    f.until_state(0, "up").await;
    assert_eq!(f.nodes().await[0]["instanceId"], "inst-2");
    let ev = changes(&mut rx);
    assert_eq!(
        ev.iter()
            .map(|e| (e.1.as_str(), e.2.as_deref()))
            .collect::<Vec<_>>(),
        [("up", None), ("down", Some("restarted")), ("up", None)]
    );
}

#[tokio::test]
async fn a_409_refetches_the_nodes_revision_and_pushes_the_next() {
    let (url, node) = fake(TOKEN_T).await;
    node.rev.store(7, Ordering::SeqCst);
    let f = front().await;
    f.put(1, vec![member("t1", &url, TOKEN_T)], json!({})).await;
    f.until_state(0, "up").await;
    assert_eq!(node.rev.load(Ordering::SeqCst), 8);
}

#[tokio::test]
async fn another_version_is_updating_while_it_downloads_else_incompatible() {
    let (url, node) = fake(TOKEN_T).await;
    *node.version.lock().unwrap() = "0.0.1".into();
    let f = front().await;
    let mut rx = f.rt.events.subscribe();
    f.put(1, vec![member("t1", &url, TOKEN_T)], json!({})).await;
    f.until_state(0, "incompatible").await;
    assert_eq!(f.nodes().await[0]["error"], "version_mismatch");
    assert_eq!(f.nodes().await[0]["engineVersion"], "0.0.1");

    *node.update.lock().unwrap() = Some(json!({ "target": VERSION, "state": "downloading" }));
    f.until_state(0, "updating").await;
    let n = f.nodes().await;
    assert!(n[0].get("error").is_none(), "{n}");
    assert_eq!(n[0]["update"]["state"], "downloading");

    *node.update.lock().unwrap() =
        Some(json!({ "target": VERSION, "state": "off", "reason": "container" }));
    f.until_state(0, "incompatible").await;
    assert_eq!(f.nodes().await[0]["error"], "container");

    *node.update.lock().unwrap() = Some(json!({ "target": VERSION, "state": "failed" }));
    until_async("failed", 10, || async {
        f.nodes().await[0]["error"] == "failed"
    })
    .await;

    *node.update.lock().unwrap() = Some(
        json!({ "target": VERSION, "state": "unavailable", "reason": "front_version_unpinned" }),
    );
    until_async("unpinned", 10, || async {
        f.nodes().await[0]["error"] == "front_version_unpinned"
    })
    .await;
    assert!(
        node.puts.lock().unwrap().is_empty(),
        "nothing is projected onto a node that is not adopted"
    );

    // It caught up: adopted, configured.
    *node.version.lock().unwrap() = VERSION.into();
    *node.update.lock().unwrap() = None;
    f.until_state(0, "up").await;
    assert_eq!(node.puts.lock().unwrap().len(), 1);
    let ev = changes(&mut rx);
    assert_eq!(ev.last().unwrap().1, "up");
}

#[tokio::test]
async fn another_protocol_and_an_engine_without_the_node_route_are_incompatible() {
    let (url, node) = fake(TOKEN_T).await;
    node.protocol.store(2, Ordering::SeqCst);
    let f = front().await;
    f.put(1, vec![member("t1", &url, TOKEN_T)], json!({})).await;
    f.until_state(0, "incompatible").await;
    assert_eq!(f.nodes().await[0]["error"], "version_mismatch");
    node.protocol.store(1, Ordering::SeqCst);
    f.until_state(0, "up").await;
    // An older engine has no `/v1/node`: its hello names the version.
    node.old.store(true, Ordering::SeqCst);
    *node.version.lock().unwrap() = "1.0.0".into();
    f.until_state(0, "incompatible").await;
    let n = f.nodes().await;
    assert_eq!(
        (n[0]["error"].clone(), n[0]["engineVersion"].clone()),
        (json!("version_mismatch"), json!("1.0.0"))
    );
}

/// The real node listener answers what the front reads: same contract, end to end.
#[tokio::test]
async fn a_real_node_is_adopted_and_configured() {
    let root = temp_dir("real-node");
    let node = Runtime::with_tools(
        host(HwAccel::None, "/dev/dri/renderD128", "signal"),
        fliks_engine::cache::Cache::new(root.to_path_buf(), None),
        "/bin/false".into(),
        "ffprobe".into(),
        "fpcalc".into(),
    );
    *node.node.locked() = Some(NodeIdentity {
        token: TOKEN_T.into(),
        role: NodeRole::Playback,
    });
    let addr = node::listen(&node, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let f = front().await;
    f.put(
        1,
        vec![member("t1", &format!("http://{addr}"), TOKEN_T)],
        json!({ "segmentDuration": 5.0 }),
    )
    .await;
    f.until_state(0, "up").await;
    let n = &f.nodes().await[0];
    assert_eq!(n["engineVersion"], VERSION);
    assert_eq!(n["instanceId"].as_str().unwrap().len(), 16);
    assert_eq!(n["devices"], json!([]));
    assert!(n["cpu"]["ffmpegSlots"].as_u64().unwrap() >= 1);
    let cfg = node.current_config();
    assert_eq!(cfg.streaming.segment_duration, 5.0);
    assert_eq!(cfg.streaming.ffmpeg_slots, Some(3));
    assert_eq!(cfg.lifetime.max_sessions_per_owner, u32::MAX);
    assert!(cfg.host_url.is_none() && cfg.nodes.is_none() && !cfg.worker && !cfg.log_events);
    assert_eq!(cfg.revision, 1);
}

#[test]
fn an_optimize_payloads_token_never_shows_in_debug() {
    let kind: JobKind = serde_json::from_value(json!({ "type": "Optimize", "payload": {
        "info": { "video": [], "audio": [], "subtitles": [] },
        "plan": { "level": "remux", "streams": [] },
        "inputUrl": "http://host/x", "inputToken": "secret-payload-token"
    } }))
    .unwrap();
    let shown = format!("{kind:?}");
    assert!(
        !shown.contains("secret-payload-token") && shown.contains("http://host/x"),
        "{shown}"
    );
}

#[test]
fn a_leased_jobs_token_never_shows_in_debug() {
    let kind = JobKind::Separate {
        info: MediaInfo::default(),
        model: None,
        vocals: None,
        instrumental: None,
        guide: None,
        guide_vocals_gain: None,
        bitrate_kbps: None,
        providers: None,
        model_version: None,
    };
    let job: LeasedJob = serde_json::from_value(json!({
        "id": 1, "attempt": 1, "leaseS": 60, "kind": kind,
        "inputUrl": "http://host/x", "inputToken": "secret-job-token"
    }))
    .unwrap();
    let shown = format!("{job:?}");
    assert!(
        !shown.contains("secret-job-token") && shown.contains("http://host/x"),
        "{shown}"
    );
}
