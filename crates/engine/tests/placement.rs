//! Placing sessions on nodes: the reservation, the open forwarded under a budget, the data plane
//! of a placed session, the source grant, node loss and the adoption of `only`.
//! Spec: `docs/spec/nodes.md` P5, P7, P8, P10, P11, P15, P16.
#![cfg(unix)]
mod runtime_common;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
    routing::{delete, get, post},
};
use fliks_engine::lock::Locked;
use fliks_engine::node::{self, NodeIdentity, NodeRole};
use fliks_engine::nodes::NodesPace;
use fliks_engine::runtime::Runtime;
use fliks_engine_core::api::{EngineEvent, HostCaps, HwAccel};
use runtime_common::*;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const TOKEN_T: &str = "fkn_node";
const TRANSCODE: &str =
    include_str!("../../../fixtures/decide/web-chrome-hevc-hdr10-mkv-nvenc-auto.json");
const DIRECT: &str =
    include_str!("../../../fixtures/decide/android-tv-av1-10bit-mkv-cpu-auto.json");

/// A data-plane request a fake node saw: uri, `authorization`, `cookie`.
type DataRequest = (String, Option<String>, Option<String>, Option<String>);

const SEGMENT_BYTES: usize = 123_456;

/// How a fake node answers `POST /v1/sessions`.
#[derive(Clone, Copy)]
enum Open {
    Ok,
    Fail,
    /// 409: a stale copy of the sid.
    Conflict,
    /// No answer for this long.
    Hang(u64),
    /// An answer after this long.
    Slow(u64),
    /// The request itself is refused (400) with these words.
    Reject(&'static str),
}

/// A node that answers what a node answers and records what it is sent.
struct Fake {
    open: Mutex<Open>,
    /// The open answer of an engine, its `sessionId` swapped for the asked sid.
    canned: Value,
    opens: Mutex<Vec<Value>>,
    deletes: Mutex<Vec<String>>,
    /// `(uri, authorization, cookie, credential source)` of every data-plane request.
    reqs: Mutex<Vec<DataRequest>>,
    broken: AtomicBool,
    /// `/v1/node` and `/v1/hello` fail (the poll), the rest works.
    poll_broken: AtomicBool,
    /// The data plane answers 401: a node that does not know the front's token.
    refuse_data: AtomicBool,
    /// `GET /v1/sessions` lists the opened sids with this `kind` (`None`: it fails).
    list_kind: Mutex<Option<&'static str>>,
    lists: AtomicUsize,
}

fn ok_or_500(f: &Fake, h: &HeaderMap) -> Result<(), StatusCode> {
    let authed =
        h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN_T}"));
    if f.broken.load(Ordering::SeqCst) {
        Err(StatusCode::INTERNAL_SERVER_ERROR)
    } else if authed {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

async fn f_load(State(f): State<Arc<Fake>>, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    ok_or_500(&f, &h)?;
    if f.poll_broken.load(Ordering::SeqCst) {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let caps = serde_json::to_value(HostCaps::default()).unwrap();
    Ok(Json(json!({
        "instanceId": "inst-1", "engineVersion": VERSION, "protocolVersion": 1, "devices": [],
        "cpu": { "hostCaps": caps, "playbackRuns": 0, "ffmpegSlots": 4, "saturated": false },
        "cacheUsedBytes": 0.0
    })))
}

async fn f_hello(State(f): State<Arc<Fake>>, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    ok_or_500(&f, &h)?;
    if f.poll_broken.load(Ordering::SeqCst) {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    Ok(Json(json!({
        "engineVersion": VERSION, "protocolVersion": 1, "features": [],
        "instanceId": "inst-1", "jobFamilies": []
    })))
}

async fn f_get_config(State(f): State<Arc<Fake>>, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    ok_or_500(&f, &h)?;
    Ok(Json(json!({ "revision": 0 })))
}

async fn f_put_config(
    State(f): State<Arc<Fake>>,
    h: HeaderMap,
    Json(c): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    ok_or_500(&f, &h)?;
    Ok(Json(c))
}

async fn f_open(
    State(f): State<Arc<Fake>>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, String)> {
    ok_or_500(&f, &h).map_err(|c| (c, String::new()))?;
    f.opens.lock().unwrap().push(body.clone());
    let mode = *f.open.lock().unwrap();
    match mode {
        Open::Fail => return Err((StatusCode::INTERNAL_SERVER_ERROR, String::new())),
        Open::Conflict => return Err((StatusCode::CONFLICT, String::new())),
        Open::Reject(why) => return Err((StatusCode::BAD_REQUEST, why.into())),
        Open::Hang(ms) | Open::Slow(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
        Open::Ok => {}
    }
    let sid = body["sid"].as_str().unwrap();
    let mut answer = f.canned.clone();
    answer["sessionId"] = sid.into();
    Ok(Json(answer))
}

async fn f_list(State(f): State<Arc<Fake>>, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    ok_or_500(&f, &h)?;
    let kind = (*f.list_kind.lock().unwrap()).ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    f.lists.fetch_add(1, Ordering::SeqCst);
    let held: Vec<Value> = f
        .opens
        .lock()
        .unwrap()
        .iter()
        .map(|o| json!({ "sessionId": o["sid"], "kind": kind }))
        .collect();
    Ok(Json(json!(held)))
}

async fn f_delete(State(f): State<Arc<Fake>>, h: HeaderMap, Path(sid): Path<String>) -> StatusCode {
    if ok_or_500(&f, &h).is_err() {
        return StatusCode::UNAUTHORIZED;
    }
    f.deletes.lock().unwrap().push(sid);
    StatusCode::NO_CONTENT
}

/// A playlist naming the request's own `token` and `sid`, as a node builds its URIs.
async fn f_master(State(f): State<Arc<Fake>>, uri: Uri, h: HeaderMap) -> impl IntoResponse {
    if f.refuse_data.load(Ordering::SeqCst) {
        return (
            StatusCode::UNAUTHORIZED,
            [("content-type", "text/plain")],
            String::new(),
        );
    }
    let get = |n: &str| h.get(n).and_then(|v| v.to_str().ok()).map(String::from);
    f.reqs.lock().unwrap().push((
        uri.to_string(),
        get("authorization"),
        get("cookie"),
        get("x-engine-credential-source"),
    ));
    let q = uri.query().unwrap_or_default();
    (
        StatusCode::OK,
        [("content-type", "application/vnd.apple.mpegurl")],
        format!("#EXTM3U\n/api/stream/1/720p/index.m3u8?{q}\n"),
    )
}

/// A segment that sends its first bytes and then stays silent.
async fn f_stall() -> impl IntoResponse {
    let stream = futures_util::stream::unfold(0u8, |n| async move {
        if n == 0 {
            Some((
                Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(b"head")),
                1,
            ))
        } else {
            std::future::pending::<()>().await;
            None
        }
    });
    (
        [("content-type", "video/mp4")],
        axum::body::Body::from_stream(stream),
    )
}

/// A segment of `SEGMENT_BYTES`.
async fn f_segment() -> impl IntoResponse {
    ([("content-type", "video/mp4")], vec![7u8; SEGMENT_BYTES])
}

async fn fake(open: Open, canned: Value) -> (String, Arc<Fake>) {
    let f = Arc::new(Fake {
        open: Mutex::new(open),
        canned,
        opens: Mutex::new(vec![]),
        deletes: Mutex::new(vec![]),
        reqs: Mutex::new(vec![]),
        broken: AtomicBool::new(false),
        poll_broken: AtomicBool::new(false),
        refuse_data: AtomicBool::new(false),
        list_kind: Mutex::new(None),
        lists: AtomicUsize::new(0),
    });
    let url = listen(
        Router::new()
            .route("/v1/node", get(f_load))
            .route("/v1/hello", get(f_hello))
            .route("/v1/config", get(f_get_config).put(f_put_config))
            .route("/v1/sessions", post(f_open).get(f_list))
            .route("/v1/sessions/{sid}", delete(f_delete))
            .route("/api/stream/{id}/master.m3u8", get(f_master))
            .route("/api/stream/{id}/{q}/seg-0.m4s", get(f_segment))
            .route("/api/stream/{id}/{q}/{seg}", get(f_stall))
            .with_state(f.clone()),
    )
    .await;
    (url, f)
}

/// A real node engine behind a node listener: `(url, runtime, cache root)`.
async fn real_node() -> (String, Arc<Runtime>, TempDir) {
    let root = temp_dir("real-node");
    let rt = Runtime::with_tools(
        host(HwAccel::None, "/dev/dri/renderD128", "signal"),
        fliks_engine::cache::Cache::new(root.to_path_buf(), None),
        "/bin/false".into(),
        "ffprobe".into(),
        "fpcalc".into(),
    );
    *rt.node.locked() = Some(NodeIdentity {
        token: TOKEN_T.into(),
        role: NodeRole::Playback,
    });
    let addr = node::listen(&rt, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    (format!("http://{addr}"), rt, root)
}

fn input(fixture: &str) -> Value {
    let f: Value = serde_json::from_str(fixture).unwrap();
    let mut i = f["input"].clone();
    i["media"]["path"] = "/media/x.mkv".into();
    i
}

fn member(id: &str, url: &str, access: &str) -> Value {
    json!({
        "id": id, "name": format!("node {id}"), "url": url, "token": TOKEN_T,
        "pathAccess": access, "pathMappings": []
    })
}

/// A front on the stub host with `members` adopted and every one of them up.
async fn front(policy: &str, members: Vec<Value>, source_is_front: bool) -> Engine {
    let e = engine_with(
        host(HwAccel::None, "/dev/dri/renderD128", "signal"),
        "/bin/false",
        json!({ "liveSessionTtlMs": 600_000 }),
    )
    .await;
    e.rt.nodes.set_pace(NodesPace {
        poll: Duration::from_millis(50),
        contact: Duration::from_millis(500),
        ..NodesPace::default()
    });
    let c = e.rt.current_config();
    let mut nodes = json!({ "policy": policy, "members": members });
    if source_is_front {
        nodes["sourceUrl"] = e.base.clone().into();
    }
    set_config(
        &e,
        2,
        json!({ "hostUrl": c.host_url, "hostToken": c.host_token, "nodes": nodes }),
    )
    .await;
    let n = members_len(&e).await;
    until_async("every node is up", 10, || async {
        let v = e.control("GET", "/v1/nodes", None).await.json();
        v.as_array().unwrap().len() == n && v.as_array().unwrap().iter().all(|m| m["state"] == "up")
    })
    .await;
    e.stub.grant("alice-jwt", "alice");
    e.stub.grant("session=alice-cookie", "alice");
    e.stub.grant("Bearer user-secret", "alice");
    e.stub.file(1, std::path::Path::new("/media/x.mkv"));
    e
}

async fn members_len(e: &Engine) -> usize {
    e.rt.current_config()
        .nodes
        .as_ref()
        .map_or(0, |n| n.members.len())
}

async fn set_config(e: &Engine, revision: u32, mut cfg: Value) {
    cfg["revision"] = revision.into();
    cfg["lifetime"] = json!({ "liveSessionTtlMs": 600_000 });
    let r = e.control("PUT", "/v1/config", Some(cfg)).await;
    assert_eq!(r.status, 200, "{}", r.text());
}

async fn open(e: &Engine, fixture: &str, extra: Value) -> Res {
    let mut body = json!({ "decide": input(fixture), "ownerId": "alice" });
    for (k, v) in extra.as_object().unwrap() {
        match k.as_str() {
            "path" => body["decide"]["media"]["path"] = v.clone(),
            _ => body[k] = v.clone(),
        }
    }
    e.control("POST", "/v1/sessions", Some(body)).await
}

/// An open answer of an engine for the transcode fixture, as a node returns it.
async fn canned() -> Value {
    let e = engine().await;
    let r = open(&e, TRANSCODE, json!({})).await;
    assert_eq!(r.status, 200, "{}", r.text());
    r.json()
}

fn session_of(e: &Engine, sid: &str) -> Option<Value> {
    e.rt.list(None, None)
        .into_iter()
        .find(|s| s.session_id == sid)
        .map(|s| serde_json::to_value(s).unwrap())
}

fn events_of(rx: &mut tokio::sync::broadcast::Receiver<EngineEvent>) -> Vec<(String, String)> {
    let mut out = vec![];
    while let Ok(e) = rx.try_recv() {
        if let EngineEvent::SessionEnded { session_id, reason } = e {
            out.push((session_id, reason));
        }
    }
    out
}

#[tokio::test]
async fn prefer_places_the_session_on_the_node_with_the_nodes_answer() {
    let (url, node, _root) = real_node().await;
    let e = front("prefer", vec![member("t1", &url, "shared")], false).await;
    let mut rx = e.rt.events.subscribe();
    let r = open(&e, TRANSCODE, json!({ "ownerId": "alice" })).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let sid = r.json()["sessionId"].as_str().unwrap().to_string();
    assert_eq!(sid.len(), 32);
    // The node holds the very sid, the front lists it on that node.
    assert!(node.peek(&sid).is_some());
    let on_front = session_of(&e, &sid).expect("listed");
    assert_eq!(on_front["node"]["id"], "t1");
    assert_eq!(on_front["node"]["name"], "node t1");
    assert_eq!(on_front["decision"], r.json()["decision"]);
    let n = &e.control("GET", "/v1/nodes", None).await.json()[0];
    assert_eq!(
        (n["sessions"].clone(), n["transcodes"].clone()),
        (json!(1), json!(1))
    );
    let mut seen = vec![];
    while let Ok(ev) = rx.try_recv() {
        if let EngineEvent::SessionOpened { session } = ev {
            seen.push(session.session_id);
        }
    }
    assert_eq!(
        seen,
        std::slice::from_ref(&sid),
        "one SessionOpened, after the node answered"
    );
    // Stopping it on the front ends it on the node.
    let r = e
        .control("DELETE", &format!("/v1/sessions/{sid}"), None)
        .await;
    assert_eq!(r.status, 204);
    until("the node dropped it", 10, || node.peek(&sid).is_none()).await;
}

#[tokio::test]
async fn a_node_placed_session_holds_the_nodes_lanes_not_the_fronts() {
    let (url, node, _root) = real_node().await;
    let e = front("prefer", vec![member("t1", &url, "shared")], false).await;
    let r = open(&e, TRANSCODE, json!({})).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let sid = r.json()["sessionId"].as_str().unwrap().to_string();
    assert!(node.peek(&sid).is_some());
    assert!(node.slots.held(), "the node reads the file");
    assert!(!e.rt.slots.held(), "the front reads nothing");
}

#[tokio::test]
async fn local_keeps_the_session_on_the_front_when_no_gpu_wants_it() {
    let (url, node, _root) = real_node().await;
    let e = front("local", vec![member("t1", &url, "shared")], false).await;
    let r = open(&e, TRANSCODE, json!({})).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let sid = r.json()["sessionId"].as_str().unwrap().to_string();
    assert!(session_of(&e, &sid).unwrap().get("node").is_none());
    assert!(node.peek(&sid).is_none());
}

#[tokio::test]
async fn only_refuses_with_no_playback_node_and_leaves_direct_play_local() {
    let e = front("only", vec![], false).await;
    let r = open(&e, TRANSCODE, json!({})).await;
    assert_eq!(r.status, 503);
    assert_eq!(r.json()["code"], "no_playback_node");
    assert!(r.header("retry-after").is_none());
    // Direct Play never goes to a node.
    let r = open(&e, DIRECT, json!({})).await;
    assert_eq!(r.status, 200, "{}", r.text());
    // The refused open left nothing behind.
    assert_eq!(e.rt.list(None, None).len(), 1);
}

#[tokio::test]
async fn a_front_short_of_memory_refuses_a_4k_conversion_no_node_took() {
    let (bad, _node) = fake(Open::Fail, canned().await).await;
    let e = front("prefer", vec![member("t1", &bad, "shared")], false).await;
    *e.rt.memory_limit.locked() = Some(1 << 30);
    let mut film = input(TRANSCODE);
    film["info"]["video"][0]["width"] = json!(3840);
    film["info"]["video"][0]["height"] = json!(2160);
    let r = open(&e, TRANSCODE, json!({ "decide": film })).await;
    assert_eq!(
        (r.status, r.json()["code"].clone()),
        (409, json!("video_conversion_off"))
    );
    assert_eq!(e.rt.list(None, None).len(), 0);
}

#[tokio::test]
async fn a_failing_node_gives_way_to_the_next_and_then_to_the_front() {
    let (bad, bad_node) = fake(Open::Fail, canned().await).await;
    let (url, node, _root) = real_node().await;
    let e = front(
        "prefer",
        vec![member("t1", &bad, "shared"), member("t2", &url, "shared")],
        false,
    )
    .await;
    let r = open(&e, TRANSCODE, json!({})).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let sid = r.json()["sessionId"].as_str().unwrap().to_string();
    assert_eq!(session_of(&e, &sid).unwrap()["node"]["id"], "t2");
    assert!(node.peek(&sid).is_some());
    assert!(bad_node.opens.lock().unwrap().len() <= 1);
    // Every node failing: `prefer` opens on the front, `only` is refused.
    let e = front("prefer", vec![member("t1", &bad, "shared")], false).await;
    let r = open(&e, TRANSCODE, json!({})).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let sid = r.json()["sessionId"].as_str().unwrap().to_string();
    assert!(session_of(&e, &sid).unwrap().get("node").is_none());
    assert_eq!(e.rt.list(None, None).len(), 1, "the reservation is gone");
    let e = front("only", vec![member("t1", &bad, "shared")], false).await;
    let r = open(&e, TRANSCODE, json!({})).await;
    assert_eq!(
        (r.status, r.json()["code"].clone()),
        (503, json!("no_playback_node"))
    );
    assert_eq!(e.rt.list(None, None).len(), 0);
}

#[tokio::test]
async fn a_node_that_never_answers_costs_the_open_four_seconds() {
    let (url, _node) = fake(Open::Hang(60_000), canned().await).await;
    let e = front("prefer", vec![member("t1", &url, "shared")], false).await;
    let t0 = Instant::now();
    let r = open(&e, TRANSCODE, json!({})).await;
    let took = t0.elapsed();
    assert_eq!(r.status, 200, "{}", r.text());
    let sid = r.json()["sessionId"].as_str().unwrap().to_string();
    assert!(
        session_of(&e, &sid).unwrap().get("node").is_none(),
        "opened on the front"
    );
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(7),
        "the node budget, then the local open: {took:?}"
    );
    // The node may have opened it and lost the answer: its copy is deleted.
    let sent = _node.opens.lock().unwrap()[0]["sid"]
        .as_str()
        .unwrap()
        .to_string();
    until("the copy is deleted", 10, || {
        _node.deletes.lock().unwrap().contains(&sent)
    })
    .await;
}

#[tokio::test]
async fn a_known_sid_on_the_node_is_dropped_there_and_the_next_is_tried() {
    let (url, node) = fake(Open::Conflict, canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let r = open(&e, TRANSCODE, json!({})).await;
    assert_eq!(r.status, 503);
    let sent = node.opens.lock().unwrap()[0]["sid"]
        .as_str()
        .unwrap()
        .to_string();
    until("the stale copy is deleted", 10, || {
        node.deletes.lock().unwrap().contains(&sent)
    })
    .await;
}

#[tokio::test]
async fn the_reservation_counts_against_the_owners_limit_while_the_node_answers() {
    let (url, _node) = fake(Open::Slow(1500), canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let one = |device: &str| {
        open(
            &e,
            TRANSCODE,
            json!({ "ownerLimit": 1, "deviceKey": device }),
        )
    };
    let (a, b) = tokio::join!(one("tv"), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        one("phone").await
    });
    assert_eq!(a.status, 200, "{}", a.text());
    assert_eq!(b.status, 409, "{}", b.text());
    assert_eq!(b.json()["code"], "owner_at_capacity");
    assert_eq!(e.rt.list(None, None).len(), 1);
}

#[tokio::test]
async fn the_forwarded_open_keeps_the_session_and_leaves_the_fronts_limits_home() {
    let (url, node) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let r = open(
        &e,
        TRANSCODE,
        json!({
            "ownerLimit": 3, "deviceKey": "tv", "transcodeLimit": 2, "rateBps": 100, "maxConcurrent": 1,
            "tags": { "user": "alice" }, "pinned": true, "startAtS": 12.5, "maxHeight": 720,
            "maxBitrateBps": 4_000_000
        }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let first = r.json()["sessionId"].as_str().unwrap().to_string();
    let r2 = open(&e, TRANSCODE, json!({ "replaces": first, "ownerLimit": 3 })).await;
    assert_eq!(r2.status, 200, "{}", r2.text());
    let opens = node.opens.lock().unwrap().clone();
    let body = &opens[0];
    for k in [
        "ownerLimit",
        "deviceKey",
        "transcodeLimit",
        "rateBps",
        "maxConcurrent",
        "replaces",
        "inputUrl",
        "inputToken",
    ] {
        assert!(body.get(k).is_none(), "{k} stays on the front: {body}");
    }
    assert!(body["tags"].as_object().is_none_or(|t| t.is_empty()));
    assert_eq!(body["sid"], first);
    assert_eq!(body["ownerId"], "alice");
    assert_eq!(body["pinned"], true);
    assert_eq!(body["startAtS"], 12.5);
    assert_eq!(body["maxHeight"], 720);
    assert_eq!(body["maxBitrateBps"], 4_000_000);
    assert_eq!(body["forkJob"], false);
    assert_eq!(
        body["decide"]["media"]["path"], "/media/x.mkv",
        "shared: the host path"
    );
    // The same owner and file once more: the node is told to fork the job key.
    let second = r2.json()["sessionId"].as_str().unwrap().to_string();
    assert_eq!(opens[1]["sid"], second);
    assert_eq!(
        opens[1]["forkJob"], false,
        "the replaced session is gone by then"
    );
    let r3 = open(&e, TRANSCODE, json!({})).await;
    assert_eq!(r3.status, 200, "{}", r3.text());
    assert_eq!(node.opens.lock().unwrap()[2]["forkJob"], true);
    // The replaced session left its node.
    until("the replaced session is deleted on the node", 10, || {
        node.deletes.lock().unwrap().contains(&first)
    })
    .await;
}

#[tokio::test]
async fn a_none_node_reads_the_source_over_the_fronts_data_plane_with_the_sessions_token() {
    let src = temp_dir("source");
    let file = src.join("x.mkv");
    std::fs::write(&file, b"0123456789").unwrap();
    let (url, node) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &url, "none")], true).await;
    e.stub.file(1, &file);
    let open_it =
        |owner: &'static str| open(&e, TRANSCODE, json!({ "path": file, "ownerId": owner }));
    let sid = open_it("alice").await.json()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let body = node.opens.lock().unwrap()[0].clone();
    // The node is told where to read, with a token of this session, and no host path.
    assert_eq!(
        body["inputUrl"],
        format!("{}/api/stream/1?sid={sid}", e.base)
    );
    let token = body["inputToken"].as_str().unwrap().to_string();
    assert_eq!(token.len(), 64);
    assert_eq!(body["decide"]["media"]["path"], "");
    assert!(
        body["decide"]["media"]
            .get("parts")
            .is_none_or(|p| p == &json!([]))
    );
    let read = |sid: &str, id: u32, bearer: &str| {
        let url = format!("{}/api/stream/{id}?sid={sid}", e.base);
        let auth = format!("Bearer {bearer}");
        async move { http("GET", &url, &[("authorization", &auth)], None).await }
    };
    let calls = e.stub.calls();
    let r = read(&sid, 1, &token).await;
    assert_eq!((r.status, r.body.as_ref()), (200, &b"0123456789"[..]));
    assert_eq!(e.stub.calls(), calls, "granted before any resolver call");
    // The node's read of its source is no egress to a client.
    let node_load = e.control("GET", "/v1/node", None).await.json();
    assert_eq!(node_load["egressBytes"], 0.0);
    // Another token, another file, another session's sid: the host decides, and it denies.
    assert_eq!(read(&sid, 1, "other").await.status, 403);
    assert_eq!(read(&sid, 2, &token).await.status, 403);
    let other = open_it("bob").await.json()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(read(&other, 1, &token).await.status, 403);
    // The grant is for the raw file only: the same bearer on an HLS route goes to the host's resolver.
    let hls = format!("{}/api/stream/1/master.m3u8?sid={sid}", e.base);
    let r = http(
        "GET",
        &hls,
        &[("authorization", &format!("Bearer {token}"))],
        None,
    )
    .await;
    assert_eq!(r.status, 403);
    let sub = format!("{}/api/stream/1/subtitles/embedded/0?sid={sid}", e.base);
    let r = http(
        "GET",
        &sub,
        &[("authorization", &format!("Bearer {token}"))],
        None,
    )
    .await;
    assert_eq!(r.status, 403, "nor on a subtitle route");
    // It dies with its session.
    e.control("DELETE", &format!("/v1/sessions/{sid}"), None)
        .await;
    assert_eq!(read(&sid, 1, &token).await.status, 410);
}

#[tokio::test]
async fn an_http_playlist_of_a_placed_session_never_shows_the_user_credential_to_its_node() {
    let (url, node) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let r = open(&e, TRANSCODE, json!({})).await;
    let sid = r.json()["sessionId"].as_str().unwrap().to_string();
    let got = e
        .get(
            &format!("/api/stream/1/master.m3u8?sid={sid}&startAt=3"),
            "alice-jwt",
            &[("cookie", "session=alice-cookie")],
        )
        .await;
    assert_eq!(got.status, 200, "{}", got.text());
    assert_eq!(
        got.header("content-type").as_deref(),
        Some("application/vnd.apple.mpegurl")
    );
    // The client's next URIs carry its own token again.
    assert!(got.text().contains("token=alice-jwt"), "{}", got.text());
    let reqs = node.reqs.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1);
    let (uri, auth, cookie, source) = &reqs[0];
    assert!(source.is_none(), "not a path credential");
    assert!(uri.contains("sid=") && uri.contains("startAt=3"), "{uri}");
    assert!(
        !uri.contains("alice") && !uri.contains("alice-jwt"),
        "{uri}"
    );
    assert_eq!(
        auth.as_deref(),
        Some(&format!("Bearer {TOKEN_T}") as &str),
        "only the node token"
    );
    assert!(cookie.is_none(), "no cookie reaches the node");
    // A bearer credential of the client is not forwarded either.
    let got = e
        .get(
            &format!("/api/stream/1/master.m3u8?sid={sid}"),
            "alice-jwt",
            &[("authorization", "Bearer user-secret")],
        )
        .await;
    assert_eq!(got.status, 200, "{}", got.text());
    let reqs = node.reqs.lock().unwrap().clone();
    assert_eq!(
        reqs[1].1.as_deref(),
        Some(&format!("Bearer {TOKEN_T}") as &str)
    );
}

#[tokio::test]
async fn an_older_node_serves_a_cred_playlist_as_it_did() {
    // The fake node ignores the credential source, as an engine that does not know it.
    let (url, node) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let sid = open(&e, TRANSCODE, json!({})).await.json()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!(
        "{}/cred/alice-jwt/api/stream/1/master.m3u8?sid={sid}",
        e.base
    );
    let got = http("GET", &path, &[("cookie", "session=nobody")], None).await;
    assert_eq!(got.status, 200, "{}", got.text());
    let next = format!("\n/api/stream/1/720p/index.m3u8?token=alice-jwt&sid={sid}");
    assert!(got.text().contains(&next), "{}", got.text());
    let reqs = node.reqs.lock().unwrap().clone();
    let (uri, _, cookie, source) = &reqs[0];
    assert!(!uri.contains("alice-jwt") && cookie.is_none(), "{uri}");
    assert_eq!(source.as_deref(), Some("path"));
}

#[tokio::test]
async fn a_lost_node_ends_its_sessions_node_lost() {
    let (url, node) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let mut rx = e.rt.events.subscribe();
    let r = open(&e, TRANSCODE, json!({})).await;
    let sid = r.json()["sessionId"].as_str().unwrap().to_string();
    let pinned = open(&e, TRANSCODE, json!({ "pinned": true })).await;
    let pin = pinned.json()["sessionId"].as_str().unwrap().to_string();
    node.broken.store(true, Ordering::SeqCst);
    until_async("the node is down", 10, || async {
        e.control("GET", "/v1/nodes", None).await.json()[0]["state"] == "down"
    })
    .await;
    until("the playing session ended", 10, || {
        session_of(&e, &sid).is_none()
    })
    .await;
    let ended = events_of(&mut rx);
    assert!(
        ended.contains(&(sid.clone(), "node_lost".into())),
        "{ended:?}"
    );
    // A pinned session is not ended: it waits to be placed again (P17).
    assert!(ended.iter().all(|(s, _)| *s != pin), "{ended:?}");
    assert!(session_of(&e, &pin).is_some());
    let gone = e
        .get(
            &format!("/api/stream/1/master.m3u8?sid={sid}"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(gone.status, 410);
    assert_eq!(gone.json()["code"], "session_expired");
}

#[tokio::test]
async fn a_member_dropped_from_the_config_ends_its_sessions_too() {
    let (url, _node) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let r = open(&e, TRANSCODE, json!({})).await;
    let sid = r.json()["sessionId"].as_str().unwrap().to_string();
    let c = e.rt.current_config();
    set_config(
        &e,
        3,
        json!({ "hostUrl": c.host_url, "hostToken": c.host_token,
                "nodes": { "policy": "only", "members": [] } }),
    )
    .await;
    until("the session ended", 10, || session_of(&e, &sid).is_none()).await;
}

#[tokio::test]
async fn a_node_at_its_cap_is_left_out_of_the_placement() {
    let (url, node, _root) = real_node().await;
    let mut m = member("t1", &url, "shared");
    m["maxSessions"] = 1.into();
    let e = front("prefer", vec![m], false).await;
    let a = open(&e, TRANSCODE, json!({})).await;
    let first = a.json()["sessionId"].as_str().unwrap().to_string();
    let b = open(&e, TRANSCODE, json!({ "ownerId": "bob" })).await;
    let second = b.json()["sessionId"].as_str().unwrap().to_string();
    assert!(node.peek(&first).is_some() && node.peek(&second).is_none());
    assert!(
        session_of(&e, &second).unwrap().get("node").is_none(),
        "the front took it"
    );
}

#[tokio::test]
async fn adopting_only_ends_what_the_front_runs_and_a_late_hls_request_ends_the_rest() {
    let (url, _node) = fake(Open::Ok, canned().await).await;
    let e = front("local", vec![member("t1", &url, "shared")], false).await;
    let mut rx = e.rt.events.subscribe();
    let live = open(&e, TRANSCODE, json!({})).await.json()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let pinned = open(&e, TRANSCODE, json!({ "pinned": true, "ownerId": "bob" }))
        .await
        .json()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let direct = open(&e, DIRECT, json!({})).await.json()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let c = e.rt.current_config();
    set_config(
        &e,
        3,
        json!({ "hostUrl": c.host_url, "hostToken": c.host_token,
                "nodes": { "policy": "only", "members": [member("t1", &url, "shared")] } }),
    )
    .await;
    // The playing HLS session is gone; a pinned one and a Direct Play one are not (yet) touched.
    assert!(session_of(&e, &live).is_none());
    assert!(session_of(&e, &pinned).is_some() && session_of(&e, &direct).is_some());
    assert!(events_of(&mut rx).contains(&(live, "node_lost".into())));
    // A Direct Play sid whose client falls back to HLS under `only` ends there.
    let late = e
        .get(
            &format!("/api/stream/1/master.m3u8?sid={direct}"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(late.status, 410);
    assert_eq!(late.json()["code"], "session_expired");
    assert!(session_of(&e, &direct).is_none());
    assert!(events_of(&mut rx).contains(&(direct, "node_lost".into())));
}

#[tokio::test]
async fn the_opens_hints_and_scan_are_the_fronts_not_the_nodes() {
    let (url, _node) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let r = open(&e, TRANSCODE, json!({})).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["hints"]["scanMissing"], true);
}

#[tokio::test]
async fn two_opens_cannot_both_take_the_last_place_of_a_node() {
    let (url, node) = fake(Open::Slow(800), canned().await).await;
    let mut m = member("t1", &url, "shared");
    m["maxSessions"] = 1.into();
    let e = front("only", vec![m], false).await;
    e.stub.grant("bob-jwt", "bob");
    let as_owner = |owner: &str| open(&e, TRANSCODE, json!({ "ownerId": owner }));
    let (a, b) = tokio::join!(as_owner("alice"), as_owner("bob"));
    let mut got = [a.status, b.status];
    got.sort_unstable();
    assert_eq!(got, [200, 503], "{} / {}", a.text(), b.text());
    assert_eq!(
        node.opens.lock().unwrap().len(),
        1,
        "the loser never reached the node"
    );
    assert_eq!(
        e.control("GET", "/v1/nodes", None).await.json()[0]["sessions"],
        1
    );
}

#[tokio::test]
async fn a_node_that_refuses_the_request_answers_its_words_and_no_other_is_tried() {
    let (a, one) = fake(Open::Reject("the file is gone"), canned().await).await;
    let (b, two) = fake(Open::Reject("the file is gone"), canned().await).await;
    let e = front(
        "only",
        vec![member("t1", &a, "shared"), member("t2", &b, "shared")],
        false,
    )
    .await;
    let r = open(&e, TRANSCODE, json!({})).await;
    assert_eq!(r.status, 400);
    assert!(r.text().contains("refused the request"), "{}", r.text());
    assert!(
        !r.text().contains("the file is gone"),
        "the node's words stay in the log"
    );
    let tried = one.opens.lock().unwrap().len() + two.opens.lock().unwrap().len();
    assert_eq!(tried, 1, "one node was asked");
    assert!(e.rt.list(None, None).is_empty());
}

#[tokio::test]
async fn a_node_that_goes_down_while_it_answers_does_not_keep_the_session() {
    let (url, node) = fake(Open::Slow(1500), canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let down = node.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        down.poll_broken.store(true, Ordering::SeqCst);
    });
    let r = open(&e, TRANSCODE, json!({})).await;
    assert_eq!(
        (r.status, r.json()["code"].clone()),
        (503, json!("no_playback_node")),
        "{}",
        r.text()
    );
    assert!(e.rt.list(None, None).is_empty());
    let sent = node.opens.lock().unwrap()[0]["sid"]
        .as_str()
        .unwrap()
        .to_string();
    until("its copy is deleted", 10, || {
        node.deletes.lock().unwrap().contains(&sent)
    })
    .await;
}

#[tokio::test]
async fn a_member_that_changes_url_is_a_lost_node_for_its_sessions() {
    let (a, _one) = fake(Open::Ok, canned().await).await;
    let (b, _two) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &a, "shared")], false).await;
    let sid = open(&e, TRANSCODE, json!({})).await.json()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let c = e.rt.current_config();
    set_config(
        &e,
        3,
        json!({ "hostUrl": c.host_url, "hostToken": c.host_token,
                "nodes": { "policy": "only", "members": [member("t1", &b, "shared")] } }),
    )
    .await;
    until("the session ended", 10, || session_of(&e, &sid).is_none()).await;
}

#[tokio::test]
async fn a_node_that_refuses_the_token_on_the_data_plane_is_not_relayed_to_the_player() {
    let (url, node) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let sid = open(&e, TRANSCODE, json!({})).await.json()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let mut rx = e.rt.events.subscribe();
    node.refuse_data.store(true, Ordering::SeqCst);
    let r = e
        .get(
            &format!("/api/stream/1/master.m3u8?sid={sid}"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(r.status, 503, "the player must not read a 401");
    assert!(r.header("retry-after").is_some());
    let mut states = vec![];
    while let Ok(ev) = rx.try_recv() {
        if let EngineEvent::NodeStateChanged { state, .. } = ev {
            states.push(serde_json::to_value(state).unwrap());
        }
    }
    assert!(states.contains(&json!("unauthorized")), "{states:?}");
    assert!(
        session_of(&e, &sid).is_some(),
        "an unauthorized node is not a lost one"
    );
}

#[tokio::test]
async fn a_legacy_filter_burn_in_does_not_go_to_a_node_that_cannot_read_paths() {
    let (url, node) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &url, "none")], true).await;
    let r = open(
        &e,
        TRANSCODE,
        json!({ "burnIn": { "type": "image", "streamIndex": 3, "filter": "overlay" } }),
    )
    .await;
    assert_eq!(r.status, 503, "{}", r.text());
    assert!(node.opens.lock().unwrap().is_empty());
    // An image by stream index alone is read from the input: any node takes it.
    let r = open(
        &e,
        TRANSCODE,
        json!({ "burnIn": { "type": "image", "streamIndex": 3 } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text());
}

#[tokio::test]
async fn a_session_revoked_while_a_node_opens_it_is_gone_not_retried() {
    let (url, node) = fake(Open::Slow(1000), canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let (r, _) = tokio::join!(open(&e, TRANSCODE, json!({})), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        e.control("POST", "/v1/revoke", Some(json!({ "ownerId": "alice" })))
            .await
    });
    assert_eq!(
        (r.status, r.json()["code"].clone()),
        (410, json!("session_revoked")),
        "{}",
        r.text()
    );
    let sent = node.opens.lock().unwrap()[0]["sid"]
        .as_str()
        .unwrap()
        .to_string();
    until("the node's copy is deleted", 10, || {
        node.deletes.lock().unwrap().contains(&sent)
    })
    .await;
}

#[tokio::test]
async fn a_replacement_is_not_refused_by_the_node_it_frees() {
    let (url, node) = fake(Open::Ok, canned().await).await;
    let mut m = member("t1", &url, "shared");
    m["maxSessions"] = 1.into();
    let e = front("only", vec![m], false).await;
    let first = open(&e, TRANSCODE, json!({})).await.json()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    // Another owner still finds the node full.
    e.stub.grant("bob-jwt", "bob");
    let other = open(&e, TRANSCODE, json!({ "ownerId": "bob" })).await;
    assert_eq!(other.status, 503, "{}", other.text());
    // The next episode replaces the running one: the node counts without it.
    let next = open(&e, TRANSCODE, json!({ "replaces": first })).await;
    assert_eq!(next.status, 200, "{}", next.text());
    assert_eq!(e.rt.list(None, None).len(), 1);
    until("the replaced one is deleted on the node", 10, || {
        node.deletes.lock().unwrap().contains(&first)
    })
    .await;
}

#[tokio::test]
async fn a_relayed_body_that_stalls_is_cut() {
    let (url, _node) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    e.rt.nodes.set_pace(NodesPace {
        poll: Duration::from_millis(50),
        contact: Duration::from_millis(5000),
        idle: Duration::from_millis(300),
        ..NodesPace::default()
    });
    let sid = open(&e, TRANSCODE, json!({})).await.json()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let client = fliks_engine::http_client::client();
    let req = axum::http::Request::get(format!(
        "{}/api/stream/1/720p/seg-0001.m4s?sid={sid}&token=alice-jwt",
        e.base
    ))
    .body(http_body_util::Full::new(axum::body::Bytes::new()))
    .unwrap();
    let res = client.request(req).await.unwrap();
    assert_eq!(res.status(), 200);
    use http_body_util::BodyExt;
    let read = tokio::time::timeout(Duration::from_secs(5), res.into_body().collect()).await;
    assert!(
        read.expect("the stall is cut, not waited out").is_err(),
        "the body ends in an error"
    );
}

#[tokio::test]
async fn a_placed_sessions_segment_is_counted_on_the_front() {
    let (url, _node) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let r = open(&e, TRANSCODE, json!({})).await;
    let sid = r.json()["sessionId"].as_str().unwrap().to_string();
    let seg = e
        .get(
            &format!("/api/stream/1/720p/seg-0.m4s?sid={sid}"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!((seg.status, seg.body.len()), (200, SEGMENT_BYTES));
    let session = e
        .control("GET", &format!("/v1/sessions/{sid}"), None)
        .await
        .json();
    assert_eq!(session["bytesServed"], SEGMENT_BYTES as f64, "{session}");
    let node = e.control("GET", "/v1/node", None).await.json();
    assert_eq!(node["egressBytes"], SEGMENT_BYTES as f64);
}

#[tokio::test]
async fn spill_places_on_a_node_once_the_front_cpu_is_saturated() {
    let (url, node, _root) = real_node().await;
    let e = front("spill", vec![member("t1", &url, "shared")], false).await;
    let a = open(&e, TRANSCODE, json!({})).await;
    let first = a.json()["sessionId"].as_str().unwrap().to_string();
    assert!(session_of(&e, &first).unwrap().get("node").is_none());
    let behind = [fliks_engine_core::session::PlayingRun {
        device: None,
        behind: true,
    }];
    e.rt.slots
        .note_saturation(fliks_engine::runtime::now_ms(), &behind);
    let b = open(&e, TRANSCODE, json!({ "ownerId": "bob" })).await;
    let second = b.json()["sessionId"].as_str().unwrap().to_string();
    assert_eq!(session_of(&e, &second).unwrap()["node"]["id"], "t1");
    assert!(node.peek(&second).is_some() && node.peek(&first).is_none());
}

#[tokio::test]
async fn a_prefer_session_the_front_took_stays_there_when_the_node_frees_up() {
    let (url, node, _root) = real_node().await;
    let mut m = member("t1", &url, "shared");
    m["maxSessions"] = 1.into();
    let e = front("prefer", vec![m], false).await;
    let a = open(&e, TRANSCODE, json!({})).await;
    let first = a.json()["sessionId"].as_str().unwrap().to_string();
    let b = open(&e, TRANSCODE, json!({ "ownerId": "bob" })).await;
    let second = b.json()["sessionId"].as_str().unwrap().to_string();
    assert_eq!(session_of(&e, &first).unwrap()["node"]["id"], "t1");
    assert!(session_of(&e, &second).unwrap().get("node").is_none());
    let r = e
        .control("DELETE", &format!("/v1/sessions/{first}"), None)
        .await;
    assert_eq!(r.status, 204);
    until("the node is free", 10, || node.peek(&first).is_none()).await;
    // Master and a rung of the session stay on the front.
    e.stub.grant("bob-jwt", "bob");
    let base = format!("{}/api/stream/1", e.base);
    let master = format!("{base}/master.m3u8?sid={second}&token=bob-jwt");
    let rung = format!("{base}/720p/index.m3u8?sid={second}&token=bob-jwt");
    let master = http("GET", &master, &[], None).await;
    let rung = http("GET", &rung, &[], None).await;
    assert_eq!((master.status, rung.status), (200, 200));
    assert!(node.peek(&second).is_none());
    assert!(session_of(&e, &second).unwrap().get("node").is_none());
}

#[tokio::test]
async fn a_node_snapshots_kind_is_ignored_by_the_front() {
    let (url, node) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let r = open(&e, TRANSCODE, json!({})).await;
    let sid = r.json()["sessionId"].as_str().unwrap().to_string();
    assert_eq!(session_of(&e, &sid).unwrap()["kind"], "transcode");
    // The node now lists the session as a remux: the front reads the listing and keeps its own.
    *node.list_kind.lock().unwrap() = Some("remux");
    until("the listing was read", 10, || {
        node.lists.load(Ordering::SeqCst) >= 3
    })
    .await;
    assert_eq!(session_of(&e, &sid).unwrap()["kind"], "transcode");
}

#[tokio::test]
async fn a_gateway_front_forwarding_to_an_upstream_engine_reaches_the_node_through_it() {
    let (url, node) = fake(Open::Ok, canned().await).await;
    let e = front("only", vec![member("t1", &url, "shared")], false).await;
    let sid = open(&e, TRANSCODE, json!({})).await.json()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let host = listen(Router::new()).await;
    let gateway = listen(fliks_engine::gateway::router_remote(
        fliks_engine::gateway::RouteTable::fliks(),
        fliks_engine::gateway::Upstream::parse(&host).unwrap(),
        fliks_engine::gateway::Upstream::parse(&e.base).unwrap(),
    ))
    .await;
    let got = http(
        "GET",
        &format!("{gateway}/api/stream/1/master.m3u8?sid={sid}&token=alice-jwt"),
        &[],
        None,
    )
    .await;
    assert_eq!(got.status, 200, "{}", got.text());
    assert!(got.text().contains("token=alice-jwt"), "{}", got.text());
    let reqs = node.reqs.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1);
    assert!(!reqs[0].0.contains("alice-jwt"), "{}", reqs[0].0);
    assert_eq!(
        reqs[0].1.as_deref(),
        Some(&format!("Bearer {TOKEN_T}") as &str)
    );
}
