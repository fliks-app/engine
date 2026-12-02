//! The control relay of placed sessions: heartbeat, command, invalidate, the node's job stats and
//! events, expiry and revive, reconcile when a node connects. Spec: `docs/spec/nodes.md` P14.
#![cfg(unix)]
mod runtime_common;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::sse::{Event, Sse},
    routing::{delete, get, post},
};
use fliks_engine::nodes::NodesPace;
use fliks_engine::runtime::JobKind;
use fliks_engine_core::api::{EngineEvent, HostCaps, HwAccel};
use runtime_common::*;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const TOKEN_T: &str = "fkn_node";
const TRANSCODE: &str =
    include_str!("../../../fixtures/decide/web-chrome-hevc-hdr10-mkv-nvenc-auto.json");

/// A node that answers what a node answers and records what it is sent.
struct Fake {
    canned: Value,
    /// Open answers 500 while set.
    refuse_open: AtomicBool,
    /// `GET /v1/sessions` answers this.
    held: Mutex<Vec<Value>>,
    beats: Mutex<Vec<(String, Value)>>,
    /// Heartbeats answer `sessionLost`.
    lost: AtomicBool,
    commands: Mutex<Vec<(String, Value)>>,
    command_status: AtomicU16,
    invalidates: Mutex<Vec<u64>>,
    deletes: Mutex<Vec<String>>,
    events: broadcast::Sender<String>,
    /// Every route answers 401 while set: a node that does not know the token.
    unauthorized: AtomicBool,
    /// Every route answers 500 while set.
    broken: AtomicBool,
    /// Event streams opened so far.
    connects: AtomicU32,
}

fn guard(f: &Fake, h: &HeaderMap) -> Result<(), StatusCode> {
    if f.broken.load(Ordering::SeqCst) {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let authed =
        h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN_T}"));
    if f.unauthorized.load(Ordering::SeqCst) || !authed {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(())
}

type St = State<Arc<Fake>>;

async fn f_load(State(f): St, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    guard(&f, &h)?;
    let caps = serde_json::to_value(HostCaps::default()).unwrap();
    Ok(Json(json!({
        "instanceId": "inst-1", "engineVersion": VERSION, "protocolVersion": 1, "devices": [],
        "cpu": { "hostCaps": caps, "playbackRuns": 0, "ffmpegSlots": 4, "saturated": false },
        "cacheUsedBytes": 0.0
    })))
}

async fn f_hello(State(f): St, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    guard(&f, &h)?;
    Ok(Json(json!({
        "engineVersion": VERSION, "protocolVersion": 1, "features": [],
        "instanceId": "inst-1", "jobFamilies": []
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
) -> Result<Json<Value>, StatusCode> {
    guard(&f, &h)?;
    if f.refuse_open.load(Ordering::SeqCst) {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let mut answer = f.canned.clone();
    answer["sessionId"] = body["sid"].clone();
    // A node holds what it opened.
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
    Path(sid): Path<String>,
    Json(b): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    guard(&f, &h)?;
    f.beats.lock().unwrap().push((sid, b));
    Ok(Json(
        json!({ "sessionLost": f.lost.load(Ordering::SeqCst) }),
    ))
}

async fn f_command(
    State(f): St,
    h: HeaderMap,
    Path(sid): Path<String>,
    Json(c): Json<Value>,
) -> StatusCode {
    if guard(&f, &h).is_err() {
        return StatusCode::UNAUTHORIZED;
    }
    f.commands.lock().unwrap().push((sid, c));
    StatusCode::from_u16(f.command_status.load(Ordering::SeqCst)).unwrap()
}

async fn f_invalidate(State(f): St, h: HeaderMap, Json(b): Json<Value>) -> StatusCode {
    if guard(&f, &h).is_err() {
        return StatusCode::UNAUTHORIZED;
    }
    f.invalidates
        .lock()
        .unwrap()
        .push(b["mediaFileId"].as_u64().unwrap());
    StatusCode::OK
}

async fn f_events(
    State(f): St,
    h: HeaderMap,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    guard(&f, &h)?;
    f.connects.fetch_add(1, Ordering::SeqCst);
    let rx = f.events.subscribe();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        let data = rx.recv().await.ok()?;
        Some((Ok(Event::default().data(data)), rx))
    });
    Ok(Sse::new(stream))
}

async fn fake(canned: Value) -> (String, Arc<Fake>) {
    let f = Arc::new(Fake {
        canned,
        refuse_open: AtomicBool::new(false),
        held: Mutex::new(vec![]),
        beats: Mutex::new(vec![]),
        lost: AtomicBool::new(false),
        commands: Mutex::new(vec![]),
        command_status: AtomicU16::new(204),
        invalidates: Mutex::new(vec![]),
        deletes: Mutex::new(vec![]),
        events: broadcast::channel(64).0,
        unauthorized: AtomicBool::new(false),
        broken: AtomicBool::new(false),
        connects: AtomicU32::new(0),
    });
    let url = listen(
        Router::new()
            .route("/v1/node", get(f_load))
            .route("/v1/hello", get(f_hello))
            .route("/v1/config", get(f_get_config).put(f_put_config))
            .route("/v1/sessions", post(f_open).get(f_list))
            .route("/v1/sessions/{sid}", delete(f_delete))
            .route("/v1/sessions/{sid}/heartbeat", post(f_beat))
            .route("/v1/sessions/{sid}/command", post(f_command))
            .route("/v1/invalidate", post(f_invalidate))
            .route("/v1/events", get(f_events))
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

/// A front with `members` adopted and up; sessions expire after `ttl_ms`.
async fn front(members: Vec<Value>, ttl_ms: u32) -> Engine {
    front_idle(members, ttl_ms, Duration::from_secs(30)).await
}

/// [`front`] whose event streams are cut after `idle` of silence.
async fn front_idle(members: Vec<Value>, ttl_ms: u32, idle: Duration) -> Engine {
    let e = engine_with(
        host(HwAccel::None, "/dev/dri/renderD128", "signal"),
        "/bin/false",
        json!({ "liveSessionTtlMs": ttl_ms }),
    )
    .await;
    e.rt.nodes.set_pace(NodesPace {
        poll: Duration::from_millis(50),
        contact: Duration::from_millis(500),
        idle,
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
                "lifetime": { "liveSessionTtlMs": ttl_ms },
                "nodes": { "policy": "only", "members": members }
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

async fn open(e: &Engine) -> String {
    let r = e
        .control(
            "POST",
            "/v1/sessions",
            Some(json!({ "decide": input(), "ownerId": "alice" })),
        )
        .await;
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

fn ended(rx: &mut broadcast::Receiver<EngineEvent>) -> Vec<(String, String)> {
    let mut out = vec![];
    while let Ok(e) = rx.try_recv() {
        if let EngineEvent::SessionEnded { session_id, reason } = e {
            out.push((session_id, reason));
        }
    }
    out
}

async fn beat(e: &Engine, sid: &str, body: Value) -> Res {
    e.control("POST", &format!("/v1/sessions/{sid}/heartbeat"), Some(body))
        .await
}

#[tokio::test]
async fn a_heartbeat_reaches_the_node_and_a_node_that_lost_the_session_ends_it() {
    let (url, node) = fake(canned().await).await;
    let e = front(vec![member("t1", &url)], 600_000).await;
    let mut rx = e.rt.events.subscribe();
    let sid = open(&e).await;
    let r = beat(
        &e,
        &sid,
        json!({ "ownerId": "alice", "positionS": 12.5, "state": "playing" }),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["sessionLost"], false);
    until("the beat reached the node", 10, || {
        !node.beats.lock().unwrap().is_empty()
    })
    .await;
    let (bsid, body) = node.beats.lock().unwrap()[0].clone();
    assert_eq!(
        (bsid.as_str(), body["positionS"].clone()),
        (sid.as_str(), json!(12.5))
    );
    assert_eq!(body["state"], "playing");
    // The node no longer holds it: a loss for that session, reported as one.
    node.lost.store(true, Ordering::SeqCst);
    beat(&e, &sid, json!({})).await;
    until("the session ended", 10, || listed(&e, &sid).is_none()).await;
    assert!(ended(&mut rx).contains(&(sid, "node_lost".into())));
}

#[tokio::test]
async fn pause_and_resume_are_the_nodes_to_answer() {
    let (url, node) = fake(canned().await).await;
    let e = front(vec![member("t1", &url)], 600_000).await;
    let sid = open(&e).await;
    let cmd = |action: &'static str| {
        let path = format!("/v1/sessions/{sid}/command");
        let e = &e;
        async move {
            e.control("POST", &path, Some(json!({ "action": action })))
                .await
        }
    };
    assert_eq!(cmd("pauseJob").await.status, 204);
    node.command_status.store(409, Ordering::SeqCst);
    assert_eq!(cmd("resumeJob").await.status, 409);
    let seen = node.commands.lock().unwrap().clone();
    assert_eq!(
        seen.iter()
            .map(|(_, c)| c["action"].clone())
            .collect::<Vec<_>>(),
        [json!("pauseJob"), json!("resumeJob")]
    );
    assert!(seen.iter().all(|(s, _)| *s == sid));
    // A stop is a DELETE on the node.
    assert_eq!(cmd("stop").await.status, 204);
    until("deleted on the node", 10, || {
        node.deletes.lock().unwrap().contains(&sid)
    })
    .await;
}

#[tokio::test]
async fn an_invalidation_goes_to_every_node_that_is_up() {
    let (a, up) = fake(canned().await).await;
    let (b, down) = fake(canned().await).await;
    let e = front(vec![member("t1", &a), member("t2", &b)], 600_000).await;
    down.broken.store(true, Ordering::SeqCst);
    until_async("t2 is down", 10, || async {
        e.control("GET", "/v1/nodes", None).await.json()[1]["state"] == "down"
    })
    .await;
    let r = e
        .control("POST", "/v1/invalidate", Some(json!({ "mediaFileId": 9 })))
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(*up.invalidates.lock().unwrap(), [9]);
    assert!(down.invalidates.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_placed_sessions_run_is_the_nodes_job_as_of_its_last_poll() {
    let (url, node) = fake(canned().await).await;
    let e = front(vec![member("t1", &url)], 600_000).await;
    let sid = open(&e).await;
    assert!(listed(&e, &sid).unwrap().get("job").is_none());
    let mut snap = listed(&e, &sid).unwrap();
    snap["job"] = json!({
        "state": "running", "quality": "720p", "requestedHw": "vaapi", "actualHw": "none",
        "startSegment": 0, "frontierSegment": 5, "transcodePercent": 10.0, "throttled": false,
        "restarts": 1, "stderrTail": []
    });
    *node.held.lock().unwrap() = vec![snap];
    until_async("the job shows", 10, || async {
        listed(&e, &sid)
            .and_then(|s| s.get("job").cloned())
            .is_some()
    })
    .await;
    let job = listed(&e, &sid).unwrap()["job"].clone();
    assert_eq!(
        (job["actualHw"].clone(), job["frontierSegment"].clone()),
        (json!("none"), json!(5))
    );
    let one = e
        .control("GET", &format!("/v1/sessions/{sid}"), None)
        .await
        .json();
    assert_eq!(one["job"]["restarts"], 1);
    assert_eq!(one["node"]["id"], "t1");
}

fn event(kind: &str, extra: Value) -> String {
    let mut v = json!({ "type": kind });
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    v.to_string()
}

#[tokio::test]
async fn only_the_events_of_sessions_placed_on_that_node_are_relayed() {
    let (a, one) = fake(canned().await).await;
    let (b, two) = fake(canned().await).await;
    one.refuse_open.store(false, Ordering::SeqCst);
    two.refuse_open.store(true, Ordering::SeqCst);
    let e = front(vec![member("t1", &a), member("t2", &b)], 600_000).await;
    let sid = open(&e).await;
    let key = e.rt.peek(&sid).unwrap().key(JobKind::Main);
    let mut rx = e.rt.events.subscribe();
    until("both event streams are open", 10, || {
        one.events.receiver_count() > 0 && two.events.receiver_count() > 0
    })
    .await;
    let send = |f: &Fake, data: String| {
        f.events.send(data).unwrap();
    };
    // From the node holding it: the relayed kinds go, the others do not.
    send(
        &one,
        event(
            "PipelineChanged",
            json!({ "sessionId": sid, "quality": "480p", "hwAccel": "vaapi" }),
        ),
    );
    send(
        &one,
        event(
            "SegmentServed",
            json!({ "sessionId": sid, "track": "video", "rung": "480p", "index": 3, "waitedMs": 1.0, "cacheHit": false }),
        ),
    );
    send(
        &one,
        event(
            "SegmentAbandoned",
            json!({ "sessionId": sid, "track": "video", "rung": "480p", "index": 4, "waitedMs": 2000.0 }),
        ),
    );
    send(
        &one,
        event(
            "JobStarted",
            json!({ "jobKey": key, "mediaFileId": 1, "quality": "480p", "startSegment": 0, "hwAccel": "vaapi" }),
        ),
    );
    send(
        &one,
        event("JobEnded", json!({ "jobKey": key, "state": "done" })),
    );
    send(
        &one,
        event(
            "HwFallback",
            json!({ "jobKey": key, "sessionId": sid, "from": "vaapi", "to": "none", "stderrTail": [] }),
        ),
    );
    send(
        &one,
        event(
            "SessionEnded",
            json!({ "sessionId": sid, "reason": "expired" }),
        ),
    );
    // An unknown sid and a job of nobody's.
    send(
        &one,
        event(
            "SegmentServed",
            json!({ "sessionId": "ffffffffffffffffffffffffffffffff", "track": "video", "rung": "1", "index": 0, "waitedMs": 0.0, "cacheHit": true }),
        ),
    );
    send(
        &one,
        event(
            "JobStarted",
            json!({ "jobKey": "7-ux-aa", "mediaFileId": 7, "quality": "480p", "startSegment": 0, "hwAccel": "none" }),
        ),
    );
    // The other node does not hold it: its events for that sid are not the front's.
    send(
        &two,
        event(
            "SegmentServed",
            json!({ "sessionId": sid, "track": "video", "rung": "480p", "index": 9, "waitedMs": 0.0, "cacheHit": true }),
        ),
    );
    tokio::time::sleep(Duration::from_millis(600)).await;
    let mut got = vec![];
    while let Ok(ev) = rx.try_recv() {
        match ev {
            EngineEvent::PipelineChanged { .. } => got.push("PipelineChanged"),
            EngineEvent::SegmentServed { index, .. } => {
                got.push(if index == 3 { "SegmentServed" } else { "WRONG" });
            }
            EngineEvent::SegmentAbandoned { .. } => got.push("SegmentAbandoned"),
            EngineEvent::JobStarted { .. } => got.push("JobStarted"),
            EngineEvent::JobEnded { .. } => got.push("JobEnded"),
            EngineEvent::HwFallback { .. } => got.push("HwFallback"),
            EngineEvent::SessionEnded { .. } => got.push("SessionEnded"),
            _ => {}
        }
    }
    assert_eq!(
        got,
        [
            "PipelineChanged",
            "SegmentServed",
            "SegmentAbandoned",
            "JobStarted",
            "JobEnded",
            "HwFallback"
        ]
    );
    // The pipeline change is the session's own state on the front.
    assert_eq!(listed(&e, &sid).unwrap()["quality"], "480p");
}

#[tokio::test]
async fn expiry_buries_the_session_without_a_delete_and_its_drop_deletes_it_on_the_node() {
    let (url, node) = fake(canned().await).await;
    let e = front(vec![member("t1", &url)], 200).await;
    let sid = open(&e).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    e.rt.gc_tick().await;
    assert!(
        listed(&e, &sid).is_none() && e.rt.lookup(&sid).is_some(),
        "a tombstone"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        node.deletes.lock().unwrap().is_empty(),
        "nothing is sent while it can revive"
    );
    // A heartbeat revives it on the front and the beat goes on to the node.
    let r = beat(&e, &sid, json!({ "ownerId": "alice" })).await;
    assert_eq!(r.json()["sessionLost"], false);
    assert!(listed(&e, &sid).is_some());
    until("the revive beat reached the node", 10, || {
        !node.beats.lock().unwrap().is_empty()
    })
    .await;
    // Buried again and past the revive window: gone for good, deleted on its node.
    tokio::time::sleep(Duration::from_millis(300)).await;
    e.rt.gc_tick().await;
    assert!(e.rt.lookup(&sid).is_some());
    e.rt.gc_at(fliks_engine::runtime::now_ms() + 3_600_000)
        .await;
    assert!(e.rt.lookup(&sid).is_none());
    until("deleted on the node", 10, || {
        node.deletes.lock().unwrap().contains(&sid)
    })
    .await;
}

#[tokio::test]
async fn a_connecting_node_is_reconciled_with_its_own_listing_by_sid_and_node() {
    let (a, one) = fake(canned().await).await;
    let (b, two) = fake(canned().await).await;
    one.refuse_open.store(true, Ordering::SeqCst);
    // A copy the front never placed there is deleted when the node first connects.
    *one.held.lock().unwrap() = vec![json!({ "sessionId": "ffffffffffffffffffffffffffffffff" })];
    let e = front(vec![member("t1", &a), member("t2", &b)], 600_000).await;
    until("the stray copy is deleted", 10, || {
        one.deletes
            .lock()
            .unwrap()
            .contains(&"ffffffffffffffffffffffffffffffff".to_string())
    })
    .await;
    // The session runs on t2; t1's list says it holds it too (a stale copy there): deleted on t1 only.
    let mut rx = e.rt.events.subscribe();
    let sid = open(&e).await;
    assert_eq!(listed(&e, &sid).unwrap()["node"]["id"], "t2");
    *one.held.lock().unwrap() = vec![json!({ "sessionId": sid })];
    *two.held.lock().unwrap() = vec![json!({ "sessionId": sid })];
    // t1 reconnects (it was refusing the token for a while): its list is judged, t2's session is not.
    one.unauthorized.store(true, Ordering::SeqCst);
    until_async("t1 is unauthorized", 10, || async {
        e.control("GET", "/v1/nodes", None).await.json()[0]["state"] == "unauthorized"
    })
    .await;
    one.unauthorized.store(false, Ordering::SeqCst);
    until("the stale copy is deleted on t1", 10, || {
        one.deletes.lock().unwrap().contains(&sid)
    })
    .await;
    assert!(
        listed(&e, &sid).is_some(),
        "t2's session is untouched by t1's list"
    );
    assert!(two.deletes.lock().unwrap().is_empty());
    // t2 reconnects without the session in its list: the front's session there is lost.
    *two.held.lock().unwrap() = vec![];
    two.unauthorized.store(true, Ordering::SeqCst);
    until_async("t2 is unauthorized", 10, || async {
        e.control("GET", "/v1/nodes", None).await.json()[1]["state"] == "unauthorized"
    })
    .await;
    assert!(
        listed(&e, &sid).is_some(),
        "an unauthorized node is not a lost one"
    );
    two.unauthorized.store(false, Ordering::SeqCst);
    until("the session is lost", 10, || listed(&e, &sid).is_none()).await;
    assert!(ended(&mut rx).contains(&(sid, "node_lost".into())));
}

#[tokio::test]
async fn a_silent_event_stream_is_cut_and_opened_again() {
    let (url, node) = fake(canned().await).await;
    let e = front_idle(
        vec![member("t1", &url)],
        600_000,
        Duration::from_millis(300),
    )
    .await;
    until("the stream opened", 10, || {
        node.connects.load(Ordering::SeqCst) >= 1
    })
    .await;
    // The node never sends a byte: a machine that vanished looks like this.
    until("the silent stream was opened again", 10, || {
        node.connects.load(Ordering::SeqCst) >= 3
    })
    .await;
    // Events sent on the new stream still go out.
    let sid = open(&e).await;
    let mut rx = e.rt.events.subscribe();
    node.events
        .send(event(
            "PipelineChanged",
            json!({ "sessionId": sid, "quality": "480p", "hwAccel": "none" }),
        ))
        .ok();
    let got = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(EngineEvent::PipelineChanged { .. }) = rx.recv().await {
                return;
            }
        }
    })
    .await;
    assert!(got.is_ok(), "relayed after the reconnect");
}
