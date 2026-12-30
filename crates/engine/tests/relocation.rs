//! Pinned sessions of a lost node: they keep their sid and are placed again, a request waits
//! meanwhile, a node that still holds the session re-attaches it, and the init guard restarts a
//! download whose init changed. Spec: `docs/spec/nodes.md` P16, P17.
#![cfg(unix)]
mod runtime_common;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{delete, get, post},
};
use fliks_engine::lock::Locked;
use fliks_engine::nodes::NodesPace;
use fliks_engine_core::api::{EngineEvent, HostCaps, HwAccel};
use runtime_common::*;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const TOKEN_T: &str = "fkn_node";
const TRANSCODE: &str =
    include_str!("../../../fixtures/decide/web-chrome-hevc-hdr10-mkv-nvenc-auto.json");

/// A node that answers what a node answers and records what it is sent.
struct Fake {
    canned: Value,
    instance: Mutex<String>,
    /// Opens answer 500 while set.
    refuse_open: AtomicBool,
    /// This many opens answer 409 (a stale copy of the sid).
    conflicts: AtomicU32,
    /// Opens answer 409 `video_conversion_off` while set.
    conversion_off: AtomicBool,
    opens: Mutex<Vec<Value>>,
    held: Mutex<Vec<Value>>,
    deletes: Mutex<Vec<String>>,
    /// The bytes of every init of this node.
    init: Mutex<Vec<u8>>,
    /// Every route answers 500 while set.
    broken: AtomicBool,
    /// Heartbeats answer `sessionLost` after this many milliseconds.
    lost_after_ms: AtomicU32,
    /// An open takes this many milliseconds to answer.
    open_delay_ms: AtomicU32,
    /// Opens being answered now, and the most there were at once.
    opening: AtomicU32,
    most_opening: AtomicU32,
    /// Inits answer 500 while set.
    init_broken: AtomicBool,
}

fn guard(f: &Fake, h: &HeaderMap) -> Result<(), StatusCode> {
    if f.broken.load(Ordering::SeqCst) {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let authed =
        h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN_T}"));
    if authed {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

type St = State<Arc<Fake>>;

async fn f_load(State(f): St, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    guard(&f, &h)?;
    let caps = serde_json::to_value(HostCaps::default()).unwrap();
    Ok(Json(json!({
        "instanceId": f.instance.lock().unwrap().clone(), "engineVersion": VERSION,
        "protocolVersion": 1, "devices": [],
        "cpu": { "hostCaps": caps, "playbackRuns": 0, "ffmpegSlots": 4, "saturated": false },
        "cacheUsedBytes": 0.0
    })))
}

async fn f_hello(State(f): St, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    guard(&f, &h)?;
    Ok(Json(json!({
        "engineVersion": VERSION, "protocolVersion": 1, "features": [],
        "instanceId": f.instance.lock().unwrap().clone(), "jobFamilies": []
    })))
}

async fn f_get_config(State(f): St, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    guard(&f, &h)?;
    Ok(Json(json!({ "revision": 0 })))
}

async fn f_put_config(
    State(f): St,
    h: HeaderMap,
    Json(c): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    guard(&f, &h)?;
    Ok(Json(c))
}

async fn f_open(
    State(f): St,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let no = |status| (status, Json(Value::Null));
    guard(&f, &h).map_err(no)?;
    f.opens.lock().unwrap().push(body.clone());
    let now = f.opening.fetch_add(1, Ordering::SeqCst) + 1;
    f.most_opening.fetch_max(now, Ordering::SeqCst);
    let wait = f.open_delay_ms.load(Ordering::SeqCst);
    if wait > 0 {
        tokio::time::sleep(Duration::from_millis(u64::from(wait))).await;
    }
    f.opening.fetch_sub(1, Ordering::SeqCst);
    if f.refuse_open.load(Ordering::SeqCst) {
        return Err(no(StatusCode::INTERNAL_SERVER_ERROR));
    }
    if f.conversion_off.load(Ordering::SeqCst) {
        let body = Json(json!({ "code": "video_conversion_off" }));
        return Err((StatusCode::CONFLICT, body));
    }
    if f.conflicts
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok()
    {
        return Err(no(StatusCode::CONFLICT));
    }
    let mut answer = f.canned.clone();
    answer["sessionId"] = body["sid"].clone();
    f.held
        .lock()
        .unwrap()
        .push(json!({ "sessionId": body["sid"] }));
    Ok(Json(answer))
}

async fn f_list(State(f): St, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    guard(&f, &h)?;
    Ok(Json(Value::Array(f.held.lock().unwrap().clone())))
}

async fn f_delete(State(f): St, h: HeaderMap, Path(sid): Path<String>) -> StatusCode {
    if guard(&f, &h).is_err() {
        return StatusCode::UNAUTHORIZED;
    }
    f.held
        .lock()
        .unwrap()
        .retain(|s| s["sessionId"] != sid.as_str());
    f.deletes.lock().unwrap().push(sid);
    StatusCode::NO_CONTENT
}

async fn f_beat(
    State(f): St,
    h: HeaderMap,
    Json(_): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    guard(&f, &h)?;
    let wait = f.lost_after_ms.load(Ordering::SeqCst);
    if wait > 0 {
        tokio::time::sleep(Duration::from_millis(u64::from(wait))).await;
    }
    Ok(Json(json!({ "sessionLost": wait > 0 })))
}

/// Playlists name the request's query; segments and inits are bytes.
async fn f_playlist(State(f): St, h: HeaderMap) -> Result<impl IntoResponse, StatusCode> {
    guard(&f, &h)?;
    Ok((
        [("content-type", "application/vnd.apple.mpegurl")],
        "#EXTM3U\n".to_string(),
    ))
}

async fn f_file(
    State(f): St,
    h: HeaderMap,
    Path((_id, _q, seg)): Path<(String, String, String)>,
) -> Result<impl IntoResponse, StatusCode> {
    guard(&f, &h)?;
    let bytes = if seg == "init.mp4" {
        if f.init_broken.load(Ordering::SeqCst) {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        f.init.lock().unwrap().clone()
    } else {
        b"segment".to_vec()
    };
    Ok(([("content-type", "video/mp4")], bytes))
}

async fn fake(canned: Value) -> (String, Arc<Fake>) {
    let f = Arc::new(Fake {
        canned,
        instance: Mutex::new("inst-1".into()),
        refuse_open: AtomicBool::new(false),
        conflicts: AtomicU32::new(0),
        conversion_off: AtomicBool::new(false),
        opens: Mutex::new(vec![]),
        held: Mutex::new(vec![]),
        deletes: Mutex::new(vec![]),
        init: Mutex::new(b"INIT-A".to_vec()),
        broken: AtomicBool::new(false),
        lost_after_ms: AtomicU32::new(0),
        open_delay_ms: AtomicU32::new(0),
        opening: AtomicU32::new(0),
        most_opening: AtomicU32::new(0),
        init_broken: AtomicBool::new(false),
    });
    let url = listen(
        Router::new()
            .route("/v1/node", get(f_load))
            .route("/v1/hello", get(f_hello))
            .route("/v1/config", get(f_get_config).put(f_put_config))
            .route("/v1/sessions", post(f_open).get(f_list))
            .route("/v1/sessions/{sid}", delete(f_delete))
            .route("/v1/sessions/{sid}/heartbeat", post(f_beat))
            .route("/v1/events", get(|| async { StatusCode::NOT_FOUND }))
            .route("/api/stream/{id}/master.m3u8", get(f_playlist))
            .route("/api/stream/{id}/{q}/index.m3u8", get(f_playlist))
            .route("/api/stream/{id}/{q}/{seg}", get(f_file))
            .with_state(f.clone()),
    )
    .await;
    (url, f)
}

fn input() -> Value {
    let f: Value = serde_json::from_str(TRANSCODE).unwrap();
    let mut i = f["input"].clone();
    i["media"]["path"] = "/media/x.mkv".into();
    i
}

fn member(id: &str, url: &str) -> Value {
    json!({
        "id": id, "name": format!("node {id}"), "url": url, "token": TOKEN_T,
        "pathAccess": "shared", "pathMappings": []
    })
}

/// A node that reads the source over the front.
fn none_member(id: &str, url: &str) -> Value {
    let mut m = member(id, url);
    m["pathAccess"] = "none".into();
    m
}

/// A front on the stub host with `members` up; a relocation round lasts 100 ms and a request of
/// a relocating session waits 300 ms.
async fn front(policy: &str, members: Vec<Value>) -> Engine {
    let e = engine_with(
        host(HwAccel::None, "/dev/dri/renderD128", "signal"),
        "/bin/false",
        json!({ "liveSessionTtlMs": 600_000 }),
    )
    .await;
    e.rt.nodes.set_pace(NodesPace {
        poll: Duration::from_millis(50),
        contact: Duration::from_millis(400),
        relocate: Duration::from_millis(100),
        relocating_wait: Duration::from_millis(300),
        ..NodesPace::default()
    });
    let c = e.rt.current_config();
    let n = members.len();
    let r = e
        .control(
            "PUT",
            "/v1/config",
            Some(json!({
                "revision": 2, "hostUrl": c.host_url, "hostToken": c.host_token,
                "lifetime": { "liveSessionTtlMs": 600_000, "pinnedSessionTtlMs": 600_000 },
                "nodes": { "policy": policy, "members": members, "sourceUrl": e.base }
            })),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    until_async("every node is up", 10, || async {
        let v = e.control("GET", "/v1/nodes", None).await.json();
        v.as_array().unwrap().len() == n && v.as_array().unwrap().iter().all(|m| m["state"] == "up")
    })
    .await;
    e.stub.grant("alice-jwt", "alice");
    e.stub.file(1, std::path::Path::new("/media/x.mkv"));
    e
}

async fn open(e: &Engine, extra: Value) -> String {
    let mut body = json!({ "decide": input(), "ownerId": "alice" });
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    let r = e.control("POST", "/v1/sessions", Some(body)).await;
    assert_eq!(r.status, 200, "{}", r.text());
    r.json()["sessionId"].as_str().unwrap().to_string()
}

async fn canned() -> Value {
    let e = engine().await;
    let r = e
        .control(
            "POST",
            "/v1/sessions",
            Some(json!({ "decide": input(), "ownerId": "alice" })),
        )
        .await;
    r.json()
}

fn listed(e: &Engine, sid: &str) -> Option<Value> {
    e.rt.list(None, None)
        .into_iter()
        .find(|s| s.session_id == sid)
        .map(|s| serde_json::to_value(s).unwrap())
}

async fn on_node(e: &Engine, sid: &str, node: &str) -> bool {
    listed(e, sid).is_some_and(|s| s["node"]["id"] == node)
}

/// A node that refuses opens is where a session does not land.
fn closed(f: &Fake) {
    f.refuse_open.store(true, Ordering::SeqCst);
}

async fn get_data(e: &Engine, path: &str, sid: &str) -> Res {
    e.get(&format!("{path}?sid={sid}"), "alice-jwt", &[]).await
}

async fn node_state(e: &Engine, i: usize) -> Value {
    e.control("GET", "/v1/nodes", None).await.json()[i].clone()
}

#[tokio::test]
async fn a_pinned_session_of_a_lost_node_keeps_its_sid_and_is_placed_again_without_an_event() {
    let (a, one) = fake(canned().await).await;
    let (b, two) = fake(canned().await).await;
    closed(&two);
    let e = front("only", vec![member("t1", &a), member("t2", &b)]).await;
    let playing = open(&e, json!({})).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    assert!(on_node(&e, &pinned, "t1").await && on_node(&e, &playing, "t1").await);
    // The client fetched segment 4: the run restarts at the one after it.
    let seg = get_data(&e, "/api/stream/1/720p/seg-0004.m4s", &pinned).await;
    assert_eq!(seg.status, 200, "{}", seg.text());

    let mut rx = e.rt.events.subscribe();
    two.refuse_open.store(false, Ordering::SeqCst);
    one.broken.store(true, Ordering::SeqCst);
    until("the playing session ended", 10, || {
        listed(&e, &playing).is_none()
    })
    .await;
    // The pinned one is not ended: it is counted against its last node and has no node meanwhile
    // or is already on the other one.
    until_async("the pinned session is on t2", 10, || async {
        on_node(&e, &pinned, "t2").await
    })
    .await;
    let mut ended = vec![];
    let mut opened = vec![];
    while let Ok(ev) = rx.try_recv() {
        match ev {
            EngineEvent::SessionEnded { session_id, reason } => ended.push((session_id, reason)),
            EngineEvent::SessionOpened { session } => opened.push(session.session_id),
            _ => {}
        }
    }
    assert!(ended.contains(&(playing, "node_lost".into())), "{ended:?}");
    assert!(
        ended.iter().all(|(s, _)| *s != pinned),
        "no end for the pinned one: {ended:?}"
    );
    assert!(!opened.contains(&pinned), "no reopen event either");
    let reopen = two.opens.lock().unwrap().last().unwrap().clone();
    assert_eq!(reopen["sid"], pinned, "the same sid");
    assert_eq!(reopen["pinned"], true);
    let start = reopen["startAtS"].as_f64().unwrap();
    assert!(
        (start - 15.0).abs() < 0.1,
        "the first segment past the fifth, on the 3 s grid: {start}"
    );
}

#[tokio::test]
async fn the_session_counts_against_its_last_node_while_it_waits_and_lists_no_node() {
    let (a, one) = fake(canned().await).await;
    let e = front("only", vec![member("t1", &a)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    one.broken.store(true, Ordering::SeqCst);
    until_async("the node is down", 10, || async {
        node_state(&e, 0).await["state"] == "down"
    })
    .await;
    let s = listed(&e, &pinned).expect("still listed");
    assert!(s.get("node").is_none(), "{s}");
    assert_eq!(node_state(&e, 0).await["sessions"], 1, "counted against t1");
    // Nothing to place it on: it waits, it does not end.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(listed(&e, &pinned).is_some());
}

#[tokio::test]
async fn a_request_of_a_relocating_session_waits_then_answers_503_retry_after_ten() {
    let (a, one) = fake(canned().await).await;
    let e = front("only", vec![member("t1", &a)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    one.broken.store(true, Ordering::SeqCst);
    until_async("the node is down", 10, || async {
        node_state(&e, 0).await["state"] == "down"
    })
    .await;
    let t0 = std::time::Instant::now();
    let r = get_data(&e, "/api/stream/1/720p/index.m3u8", &pinned).await;
    assert_eq!(r.status, 503);
    assert_eq!(r.header("retry-after").as_deref(), Some("10"));
    assert!(
        t0.elapsed() >= Duration::from_millis(300),
        "it waited: {:?}",
        t0.elapsed()
    );
}

#[tokio::test]
async fn a_node_that_still_holds_the_session_under_the_same_instance_re_attaches_it() {
    let (a, one) = fake(canned().await).await;
    let e = front("only", vec![member("t1", &a)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    // The client holds an init.
    let init = get_data(&e, "/api/stream/1/720p/init.mp4", &pinned).await;
    assert_eq!(init.body.as_ref(), b"INIT-A");
    one.broken.store(true, Ordering::SeqCst);
    until_async("the node is down", 10, || async {
        node_state(&e, 0).await["state"] == "down"
    })
    .await;
    assert!(listed(&e, &pinned).unwrap().get("node").is_none());
    // Back, same instance, the session still in its list.
    one.broken.store(false, Ordering::SeqCst);
    until_async("re-attached", 10, || async {
        on_node(&e, &pinned, "t1").await
    })
    .await;
    assert_eq!(one.opens.lock().unwrap().len(), 1, "no new open");
    // Its init is the one the client holds: segments flow without a restart.
    let seg = get_data(&e, "/api/stream/1/720p/seg-0001.m4s", &pinned).await;
    assert_eq!(seg.status, 200, "{}", seg.text());
}

#[tokio::test]
async fn a_node_back_under_a_new_instance_is_asked_to_open_it_again() {
    let (a, one) = fake(canned().await).await;
    let e = front("only", vec![member("t1", &a)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    one.broken.store(true, Ordering::SeqCst);
    until_async("the node is down", 10, || async {
        node_state(&e, 0).await["state"] == "down"
    })
    .await;
    *one.instance.lock().unwrap() = "inst-2".into();
    one.held.lock().unwrap().clear();
    one.broken.store(false, Ordering::SeqCst);
    until("opened again on the same node", 10, || {
        one.opens.lock().unwrap().len() == 2
    })
    .await;
    until_async("placed again", 10, || async {
        on_node(&e, &pinned, "t1").await
    })
    .await;
    assert_eq!(one.opens.lock().unwrap()[1]["sid"], pinned);
}

#[tokio::test]
async fn a_409_on_the_re_placement_deletes_the_stale_copy_and_the_next_round_takes_it() {
    let (a, one) = fake(canned().await).await;
    let (b, two) = fake(canned().await).await;
    closed(&two);
    let e = front("only", vec![member("t1", &a), member("t2", &b)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    two.refuse_open.store(false, Ordering::SeqCst);
    two.conflicts.store(1, Ordering::SeqCst);
    one.broken.store(true, Ordering::SeqCst);
    until("the stale copy is deleted on t2", 10, || {
        two.deletes.lock().unwrap().contains(&pinned)
    })
    .await;
    until_async("placed on t2", 10, || async {
        on_node(&e, &pinned, "t2").await
    })
    .await;
    assert!(two.opens.lock().unwrap().len() >= 2);
}

#[tokio::test]
async fn a_node_that_refuses_the_conversion_gives_way_to_the_next_place() {
    let (a, one) = fake(canned().await).await;
    let (b, two) = fake(canned().await).await;
    closed(&two);
    let e = front("prefer", vec![member("t1", &a), member("t2", &b)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    two.refuse_open.store(false, Ordering::SeqCst);
    two.conversion_off.store(true, Ordering::SeqCst);
    one.broken.store(true, Ordering::SeqCst);
    until("the front takes it back", 10, || {
        e.rt.peek(&pinned)
            .is_some_and(|s| s.node().is_none() && !s.relocating())
    })
    .await;
    assert!(two.deletes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_front_short_of_memory_does_not_take_a_4k_conversion_back() {
    let (a, one) = fake(canned().await).await;
    let e = front("prefer", vec![member("t1", &a)]).await;
    let mut film = input();
    film["info"]["video"][0]["width"] = json!(3840);
    film["info"]["video"][0]["height"] = json!(2160);
    let pinned = open(&e, json!({ "pinned": true, "decide": film })).await;
    *e.rt.memory_limit.locked() = Some(1 << 30);
    one.broken.store(true, Ordering::SeqCst);
    until("it waits for a node", 10, || {
        e.rt.peek(&pinned).is_some_and(|s| s.relocating())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(e.rt.peek(&pinned).unwrap().relocating());
}

#[tokio::test]
async fn an_init_that_changed_restarts_the_download_on_segments_and_playlists_until_refetched() {
    let (a, one) = fake(canned().await).await;
    let (b, two) = fake(canned().await).await;
    closed(&two);
    *two.init.lock().unwrap() = b"INIT-B".to_vec();
    let e = front("only", vec![member("t1", &a), member("t2", &b)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    let init = get_data(&e, "/api/stream/1/720p/init.mp4", &pinned).await;
    assert_eq!(init.body.as_ref(), b"INIT-A");
    two.refuse_open.store(false, Ordering::SeqCst);
    one.broken.store(true, Ordering::SeqCst);
    until_async("on t2", 10, || async { on_node(&e, &pinned, "t2").await }).await;
    // The run under it writes another init: the client must start again.
    let seg = get_data(&e, "/api/stream/1/720p/seg-0001.m4s", &pinned).await;
    assert_eq!(
        (seg.status, seg.json()["code"].clone()),
        (409, json!("download_restart"))
    );
    let variant = get_data(&e, "/api/stream/1/720p/index.m3u8", &pinned).await;
    assert_eq!(variant.status, 409, "the variant playlist answers it too");
    let master = get_data(&e, "/api/stream/1/master.m3u8", &pinned).await;
    assert_eq!(
        master.status, 409,
        "and the master (an iOS probe asks for it)"
    );
    // Still refused until the init is fetched again.
    assert_eq!(
        get_data(&e, "/api/stream/1/720p/seg-0002.m4s", &pinned)
            .await
            .status,
        409
    );
    let init = get_data(&e, "/api/stream/1/720p/init.mp4", &pinned).await;
    assert_eq!(init.body.as_ref(), b"INIT-B");
    assert_eq!(
        get_data(&e, "/api/stream/1/720p/seg-0001.m4s", &pinned)
            .await
            .status,
        200
    );
    assert_eq!(
        get_data(&e, "/api/stream/1/master.m3u8", &pinned)
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn an_identical_init_after_a_relocation_lets_the_segments_flow() {
    let (a, one) = fake(canned().await).await;
    let (b, two) = fake(canned().await).await;
    closed(&two);
    let e = front("only", vec![member("t1", &a), member("t2", &b)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    get_data(&e, "/api/stream/1/720p/init.mp4", &pinned).await;
    two.refuse_open.store(false, Ordering::SeqCst);
    one.broken.store(true, Ordering::SeqCst);
    until_async("on t2", 10, || async { on_node(&e, &pinned, "t2").await }).await;
    let seg = get_data(&e, "/api/stream/1/720p/seg-0001.m4s", &pinned).await;
    assert_eq!(seg.status, 200, "{}", seg.text());
}

#[tokio::test]
async fn adopting_only_moves_a_pinned_session_to_a_node_under_its_sid_and_drops_the_buried() {
    let (b, two) = fake(canned().await).await;
    let e = front("local", vec![member("t2", &b)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    let playing = open(&e, json!({ "ownerId": "carol" })).await;
    assert!(
        listed(&e, &pinned).unwrap().get("node").is_none(),
        "opened on the front"
    );
    let mut rx = e.rt.events.subscribe();
    let c = e.rt.current_config();
    let r = e
        .control(
            "PUT",
            "/v1/config",
            Some(json!({
                "revision": 3, "hostUrl": c.host_url, "hostToken": c.host_token,
                "lifetime": { "liveSessionTtlMs": 600_000, "pinnedSessionTtlMs": 600_000 },
                "nodes": { "policy": "only", "members": [member("t2", &b)] }
            })),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    until_async("the pinned session is on the node", 10, || async {
        on_node(&e, &pinned, "t2").await
    })
    .await;
    assert_eq!(two.opens.lock().unwrap().last().unwrap()["sid"], pinned);
    assert!(listed(&e, &playing).is_none(), "the playing one ended");
    let mut ended = vec![];
    while let Ok(ev) = rx.try_recv() {
        if let EngineEvent::SessionEnded { session_id, reason } = ev {
            ended.push((session_id, reason));
        }
    }
    assert!(ended.contains(&(playing, "node_lost".into())), "{ended:?}");
    assert!(ended.iter().all(|(s, _)| *s != pinned), "{ended:?}");
}

#[tokio::test]
async fn a_late_session_lost_from_the_old_node_does_not_end_the_relocated_session() {
    let (a, one) = fake(canned().await).await;
    let (b, two) = fake(canned().await).await;
    closed(&two);
    let e = front("only", vec![member("t1", &a), member("t2", &b)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    // A heartbeat goes out and its answer, "I do not hold it", comes back late.
    one.lost_after_ms.store(1500, Ordering::SeqCst);
    let r = e
        .control(
            "POST",
            &format!("/v1/sessions/{pinned}/heartbeat"),
            Some(json!({})),
        )
        .await;
    assert_eq!(r.status, 200);
    two.refuse_open.store(false, Ordering::SeqCst);
    one.broken.store(true, Ordering::SeqCst);
    until_async("relocated to t2", 10, || async {
        on_node(&e, &pinned, "t2").await
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1800)).await;
    assert!(
        on_node(&e, &pinned, "t2").await,
        "the stale answer ended nothing"
    );
}

/// The node restarted: a new instance with nothing in its list.
async fn restart(e: &Engine, f: &Fake) {
    f.broken.store(true, Ordering::SeqCst);
    until_async("the node is down", 10, || async {
        node_state(e, 0).await["state"] == "down"
    })
    .await;
    *f.instance.lock().unwrap() = "inst-2".into();
    f.held.lock().unwrap().clear();
    f.broken.store(false, Ordering::SeqCst);
}

#[tokio::test]
async fn a_session_is_placed_again_on_a_node_its_own_count_fills() {
    let (a, one) = fake(canned().await).await;
    let mut m = member("t1", &a);
    m["maxSessions"] = 1.into();
    let e = front("only", vec![m]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    restart(&e, &one).await;
    until_async("placed again on the capped node", 10, || async {
        one.opens.lock().unwrap().len() == 2 && on_node(&e, &pinned, "t1").await
    })
    .await;
}

#[tokio::test]
async fn a_replacing_open_on_a_full_node_counts_the_replaced_session_as_freed() {
    let (a, _one) = fake(canned().await).await;
    let mut m = member("t1", &a);
    m["maxSessions"] = 1.into();
    let e = front("only", vec![m]).await;
    let first = open(&e, json!({})).await;
    // `replaces` frees the one slot of the node for the next open.
    let second = open(&e, json!({ "replaces": first })).await;
    assert!(on_node(&e, &second, "t1").await && listed(&e, &first).is_none());
}

#[tokio::test]
async fn segments_do_not_flow_while_the_init_of_the_new_run_cannot_be_read() {
    let (a, one) = fake(canned().await).await;
    let (b, two) = fake(canned().await).await;
    closed(&two);
    let e = front("only", vec![member("t1", &a), member("t2", &b)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    get_data(&e, "/api/stream/1/720p/init.mp4", &pinned).await;
    two.init_broken.store(true, Ordering::SeqCst);
    two.refuse_open.store(false, Ordering::SeqCst);
    one.broken.store(true, Ordering::SeqCst);
    until_async("on t2", 10, || async { on_node(&e, &pinned, "t2").await }).await;
    let seg = get_data(&e, "/api/stream/1/720p/seg-0001.m4s", &pinned).await;
    assert_eq!(seg.status, 503, "{}", seg.text());
    assert_eq!(seg.header("retry-after").as_deref(), Some("10"));
    two.init_broken.store(false, Ordering::SeqCst);
    let seg = get_data(&e, "/api/stream/1/720p/seg-0001.m4s", &pinned).await;
    assert_eq!(seg.status, 200, "{}", seg.text());
}

#[tokio::test]
async fn two_rounds_of_one_session_never_open_it_on_a_node_at_once() {
    let (a, one) = fake(canned().await).await;
    let e = front("only", vec![member("t1", &a)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    // An open lasts three rounds.
    one.open_delay_ms.store(350, Ordering::SeqCst);
    restart(&e, &one).await;
    until_async("placed again", 10, || async {
        on_node(&e, &pinned, "t1").await
    })
    .await;
    assert_eq!(one.most_opening.load(Ordering::SeqCst), 1);
    assert_eq!(one.opens.lock().unwrap().len(), 2);
    assert!(one.deletes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_node_that_re_attached_the_session_meanwhile_keeps_it_and_the_other_copy_goes() {
    let (a, one) = fake(canned().await).await;
    let (b, two) = fake(canned().await).await;
    closed(&two);
    let e = front("only", vec![member("t1", &a), member("t2", &b)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    one.broken.store(true, Ordering::SeqCst);
    until_async("t1 is down", 10, || async {
        node_state(&e, 0).await["state"] == "down"
    })
    .await;
    // The open on t2 is slow; t1 comes back with the session in its list before it ends.
    two.open_delay_ms.store(1200, Ordering::SeqCst);
    two.refuse_open.store(false, Ordering::SeqCst);
    until("the open on t2 started", 10, || {
        !two.opens.lock().unwrap().is_empty()
    })
    .await;
    one.broken.store(false, Ordering::SeqCst);
    until_async("re-attached on t1", 10, || async {
        on_node(&e, &pinned, "t1").await
    })
    .await;
    until("the copy on t2 is deleted", 10, || {
        two.deletes.lock().unwrap().contains(&pinned)
    })
    .await;
    assert!(on_node(&e, &pinned, "t1").await);
}

#[tokio::test]
async fn a_none_node_reads_the_source_during_the_open_of_a_relocation() {
    let src = std::env::temp_dir().join(format!("reloc-src-{}", std::process::id()));
    std::fs::create_dir_all(&src).unwrap();
    let file = src.join("x.mkv");
    std::fs::write(&file, b"0123456789").unwrap();
    let (a, one) = fake(canned().await).await;
    let e = front("only", vec![none_member("t1", &a)]).await;
    e.stub.file(1, &file);
    let mut decide = input();
    decide["media"]["path"] = file.to_string_lossy().as_ref().into();
    let pinned = open(&e, json!({ "pinned": true, "decide": decide })).await;
    one.open_delay_ms.store(800, Ordering::SeqCst);
    restart(&e, &one).await;
    until("the relocation open reached the node", 10, || {
        one.opens.lock().unwrap().len() == 2
    })
    .await;
    let token = one.opens.lock().unwrap()[1]["inputToken"]
        .as_str()
        .unwrap()
        .to_string();
    let url = format!("{}/api/stream/1?sid={pinned}", e.base);
    let r = http(
        "GET",
        &url,
        &[("authorization", &format!("Bearer {token}"))],
        None,
    )
    .await;
    assert_eq!(r.status, 200, "granted while the session is not placed yet");
    let _ = std::fs::remove_dir_all(&src);
}

#[tokio::test]
async fn a_pinned_session_goes_back_to_the_front_when_no_node_is_configured_any_more() {
    let (a, _one) = fake(canned().await).await;
    let e = front("local", vec![member("t1", &a)]).await;
    let pinned = open(&e, json!({ "pinned": true, "ownerId": "alice" })).await;
    // Moved to a node by hand: the policy `only` first, then no nodes at all.
    let c = e.rt.current_config();
    let r = e
        .control(
            "PUT",
            "/v1/config",
            Some(json!({
                "revision": 3, "hostUrl": c.host_url, "hostToken": c.host_token,
                "lifetime": { "liveSessionTtlMs": 600_000, "pinnedSessionTtlMs": 600_000 },
                "nodes": { "policy": "only", "members": [member("t1", &a)] }
            })),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    until_async("on the node", 10, || async {
        on_node(&e, &pinned, "t1").await
    })
    .await;
    let r = e
        .control(
            "PUT",
            "/v1/config",
            Some(json!({
                "revision": 4, "hostUrl": c.host_url, "hostToken": c.host_token,
                "lifetime": { "liveSessionTtlMs": 600_000, "pinnedSessionTtlMs": 600_000 }
            })),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    until("the front runs it again", 10, || {
        e.rt.peek(&pinned)
            .is_some_and(|s| s.node().is_none() && !s.relocating())
    })
    .await;
    assert!(listed(&e, &pinned).is_some());
}

async fn served(e: &Engine, sid: &str) -> f64 {
    let s = e
        .control("GET", &format!("/v1/sessions/{sid}"), None)
        .await
        .json();
    s["bytesServed"].as_f64().unwrap()
}

#[tokio::test]
async fn a_session_placed_again_under_its_sid_keeps_one_byte_counter_on_the_front() {
    let (a, one) = fake(canned().await).await;
    let (b, two) = fake(canned().await).await;
    closed(&two);
    let e = front("only", vec![member("t1", &a), member("t2", &b)]).await;
    let pinned = open(&e, json!({ "pinned": true })).await;
    let seg = get_data(&e, "/api/stream/1/720p/seg-0004.m4s", &pinned).await;
    assert_eq!((seg.status, seg.body.len()), (200, 7));
    assert_eq!(served(&e, &pinned).await, 7.0);

    two.refuse_open.store(false, Ordering::SeqCst);
    one.broken.store(true, Ordering::SeqCst);
    until_async("the pinned session is on t2", 10, || async {
        on_node(&e, &pinned, "t2").await
    })
    .await;
    assert_eq!(
        served(&e, &pinned).await,
        7.0,
        "the new copy of the session keeps the count"
    );
    until_async("a segment flows from t2", 10, || async {
        get_data(&e, "/api/stream/1/720p/seg-0005.m4s", &pinned)
            .await
            .status
            == 200
    })
    .await;
    assert_eq!(
        served(&e, &pinned).await,
        14.0,
        "counted once, on the front"
    );
    let node = e.control("GET", "/v1/node", None).await.json();
    assert_eq!(node["egressBytes"], 14.0);
}
