//! The node role: a worker engine with a node listener, in process, against a fake host.
//! Spec: `docs/spec/nodes.md` P2-P4, P20.
#![cfg(unix)]
mod runtime_common;
use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
use fliks_engine::lock::Locked;
use fliks_engine::node::{self, NodePace, NodeRole};
use fliks_engine::runtime::Runtime;
use fliks_engine_core::api::{
    HwAccel, OpenSessionRequest, UPLOAD_CHUNK_BYTES, WorkerHelloResponse,
};
use runtime_common::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const FIXTURE: &str =
    include_str!("../../../fixtures/decide/web-chrome-hevc-hdr10-mkv-nvenc-auto.json");
const SID: &str = "0123456789abcdef0123456789abcdef";
const OTHER_SID: &str = "fedcba9876543210fedcba9876543210";

/// The fake host: answers hello from a script (`n`th hello -> status and body) and long-polls leases.
struct Host {
    plan: Box<dyn Fn(usize) -> (u16, Value) + Send + Sync>,
    hellos: Mutex<Vec<Value>>,
    leases: AtomicUsize,
}

fn settings() -> Value {
    json!({
        "leaseS": 60, "heartbeatS": 15, "longPollS": 1, "uploadChunkBytes": UPLOAD_CHUNK_BYTES
    })
}

/// A hello answer: `token` is the node token, `jobs` the role's lease switch.
fn answer(token: Option<&str>, jobs: Option<bool>) -> (u16, Value) {
    let mut body = json!({ "settings": settings(), "abandon": [] });
    if let Some(t) = token {
        body["nodeToken"] = t.into();
    }
    if let Some(j) = jobs {
        body["jobs"] = j.into();
    }
    (200, body)
}

async fn hello(State(h): State<Arc<Host>>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    let n = {
        let mut seen = h.hellos.locked();
        seen.push(body);
        seen.len() - 1
    };
    let (status, body) = (h.plan)(n);
    (StatusCode::from_u16(status).unwrap(), Json(body))
}

async fn lease(State(h): State<Arc<Host>>) -> StatusCode {
    h.leases.fetch_add(1, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    StatusCode::NO_CONTENT
}

struct Node {
    rt: Arc<Runtime>,
    /// The node listener.
    base: String,
    host: Arc<Host>,
    root: TempDir,
}

/// A node engine on its own cache, whose host answers hello with `plan`; `keepalive_ms` is its
/// hello period without a lease loop and `refused_ms` the wait after a 401.
async fn node_with(
    plan: impl Fn(usize) -> (u16, Value) + Send + Sync + 'static,
    ffmpeg: &str,
    (keepalive_ms, refused_ms): (u64, u64),
) -> Node {
    let host = Arc::new(Host {
        plan: Box::new(plan),
        hellos: Mutex::new(vec![]),
        leases: AtomicUsize::new(0),
    });
    let host_url = listen(
        Router::new()
            .route("/engine/workers/hello", post(hello))
            .route("/engine/jobs/lease", post(lease))
            .with_state(host.clone()),
    )
    .await;
    let root = temp_dir("node");
    let rt = Runtime::with_tools(
        cpu_only(),
        fliks_engine::cache::Cache::new(root.to_path_buf(), None),
        ffmpeg.into(),
        "ffprobe".into(),
        "fpcalc".into(),
    );
    rt.set_remote(host_url, "worker-secret".into());
    *rt.node_pace.locked() = NodePace {
        keepalive: Duration::from_millis(keepalive_ms),
        refused: Duration::from_millis(refused_ms),
    };
    let addr = node::listen(&rt, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    rt.start();
    Node {
        rt,
        base: format!("http://{addr}"),
        host,
        root,
    }
}

fn cpu_only() -> Arc<fliks_engine::hw::Hw> {
    host(HwAccel::None, "/dev/dri/renderD128", "signal")
}

/// A playback-only node whose token is `T`, ready to be dialled.
async fn ready(ffmpeg: &str) -> Node {
    let n = node_with(|_| answer(Some("T"), Some(false)), ffmpeg, (60_000, 60_000)).await;
    until("the node holds its token", 10, || {
        n.rt.node.locked().is_some()
    })
    .await;
    n.put_config(json!({})).await;
    n
}

impl Node {
    async fn call(
        &self,
        token: Option<&str>,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Res {
        let auth = token.map(|t| format!("Bearer {t}"));
        let mut headers = vec![];
        if let Some(a) = &auth {
            headers.push(("authorization", a.as_str()));
        }
        http(method, &format!("{}{path}", self.base), &headers, body).await
    }

    async fn put_config(&self, extra: Value) {
        let mut cfg = json!({ "revision": 1 });
        for (k, v) in extra.as_object().unwrap() {
            cfg[k] = v.clone();
        }
        let r = self.call(Some("T"), "PUT", "/v1/config", Some(cfg)).await;
        assert_eq!(r.status, 200, "{}", r.text());
    }

    /// What the front sends: the fixture's decide request and the front's sid.
    fn open_body(sid: &str, extra: Value) -> Value {
        let f: Value = serde_json::from_str(FIXTURE).unwrap();
        let mut decide = f["input"].clone();
        decide["media"]["path"] = "/media/x.mkv".into();
        let mut body = json!({ "decide": decide, "ownerId": "alice", "sid": sid });
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        body
    }

    async fn open(&self, sid: &str, extra: Value) -> Res {
        self.call(
            Some("T"),
            "POST",
            "/v1/sessions",
            Some(Self::open_body(sid, extra)),
        )
        .await
    }
}

#[tokio::test]
async fn the_listener_answers_401_until_the_host_hands_out_a_token() {
    let n = node_with(|_| (503, json!({})), "/bin/false", (60_000, 60_000)).await;
    for t in [None, Some("T"), Some("")] {
        assert_eq!(n.call(t, "GET", "/v1/hello", None).await.status, 401);
    }
    let n = ready("/bin/false").await;
    assert_eq!(
        n.call(Some("T"), "GET", "/v1/hello", None).await.status,
        200
    );
    for t in [None, Some("U"), Some("")] {
        assert_eq!(
            n.call(t, "GET", "/v1/hello", None).await.status,
            401,
            "{t:?}"
        );
    }
    assert_eq!(
        n.rt.node.locked().as_ref().map(|i| i.role),
        Some(NodeRole::Playback)
    );
}

#[tokio::test]
async fn the_listener_serves_its_allow_list_and_nothing_else() {
    let n = ready("/bin/false").await;
    let served = [
        ("GET", "/v1/hello"),
        ("GET", "/v1/config"),
        ("GET", "/v1/capabilities"),
        ("GET", "/v1/node"),
        ("GET", "/v1/sessions"),
    ];
    for (m, p) in served {
        let r = n.call(Some("T"), m, p, None).await;
        assert_eq!(r.status, 200, "{m} {p}");
    }
    let r = n
        .call(
            Some("T"),
            "POST",
            "/v1/invalidate",
            Some(json!({"mediaFileId": 9})),
        )
        .await;
    assert_eq!(r.status, 200);
    let sid = format!("/v1/sessions/{SID}");
    for (m, p) in [("GET", sid.clone()), ("DELETE", sid.clone())] {
        let r = n.call(Some("T"), m, &p, None).await;
        assert!(matches!(r.status, 204 | 404), "{m} {p}: {}", r.status);
    }
    let r = n
        .call(
            Some("T"),
            "POST",
            &format!("{sid}/heartbeat"),
            Some(json!({})),
        )
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["sessionLost"], true);
    let r = n
        .call(
            Some("T"),
            "POST",
            &format!("{sid}/command"),
            Some(json!({"action": "stop"})),
        )
        .await;
    assert_eq!(r.status, 404);
    // The HLS data plane of a session answers (410: no such session), no other route does.
    for p in [
        "/api/stream/1/master.m3u8",
        "/api/stream/1/720p/index.m3u8",
        "/api/stream/1/720p/seg-0000.m4s",
        "/api/stream/1/remux/seg-0000.m4s",
        "/api/stream/1/audio/0/index.m3u8",
        "/api/stream/1/audio/0/seg-0000.m4s",
    ] {
        let r = n
            .call(Some("T"), "GET", &format!("{p}?sid={SID}"), None)
            .await;
        assert_eq!(r.status, 410, "{p}");
    }
    let hidden = [
        ("POST", "/v1/probe"),
        ("POST", "/v1/decide"),
        ("POST", "/v1/estimate-sizes"),
        ("POST", "/v1/revoke"),
        ("POST", "/v1/intro-detect"),
        ("GET", "/v1/nodes"),
        ("GET", "/v1/jobs"),
        ("POST", "/v1/jobs"),
        ("GET", "/v1/models"),
        ("GET", "/v1/cache"),
        ("DELETE", "/v1/cache"),
        ("GET", "/v1/live"),
        ("POST", "/v1/live"),
        ("GET", "/v1/covers/1"),
        ("GET", "/api/stream/1"),
        ("GET", "/api/speedtest"),
        ("GET", "/api/livetv/sessions/s/index.m3u8"),
        ("GET", "/cred/T/api/stream/1/master.m3u8"),
        ("GET", "/"),
    ];
    // Two-segment tails fall to the rung routes, whose handlers refuse a name that is no rung.
    for p in [
        "/api/stream/1/parts/0",
        "/api/stream/1/item/index.m3u8",
        "/api/stream/1/iframe/index.m3u8",
        "/api/stream/1/iframe/seg-0.ts",
        "/api/stream/1/thumbnails/a.jpg",
        "/api/stream/1/subtitles/embedded/0",
        "/api/stream/1/subtitles/3",
    ] {
        let r = n
            .call(Some("T"), "GET", &format!("{p}?sid={SID}"), None)
            .await;
        assert!(matches!(r.status, 400 | 404), "{p}: {}", r.status);
    }
    for (m, p) in hidden {
        let r = n.call(Some("T"), m, &format!("{p}?sid={SID}"), None).await;
        assert_eq!(r.status, 404, "{m} {p}");
    }
}

#[tokio::test]
async fn a_playback_node_leases_nothing_and_says_hello_every_keepalive() {
    let n = node_with(
        |_| answer(Some("T"), Some(false)),
        "/bin/false",
        (50, 60_000),
    )
    .await;
    until("three hellos", 10, || n.host.hellos.locked().len() >= 3).await;
    assert_eq!(n.host.leases.load(Ordering::SeqCst), 0);
    // The same instance says hello again: that is the keepalive.
    let seen = n.host.hellos.locked().clone();
    assert_eq!(seen[0]["instanceId"], seen[2]["instanceId"]);
}

#[tokio::test]
async fn a_both_node_keeps_its_token_and_leases() {
    let n = node_with(|_| answer(Some("T"), None), "/bin/false", (60_000, 60_000)).await;
    until("a lease", 10, || n.host.leases.load(Ordering::SeqCst) > 0).await;
    assert_eq!(
        n.call(Some("T"), "GET", "/v1/hello", None).await.status,
        200
    );
    assert_eq!(
        n.rt.node.locked().as_ref().map(|i| i.role),
        Some(NodeRole::Both)
    );
}

#[tokio::test]
async fn a_401_clears_the_token_and_the_next_hello_brings_a_new_one() {
    let n = node_with(
        |i| match i {
            0 => answer(Some("T"), Some(false)),
            1 => (401, json!({})),
            _ => answer(Some("U"), Some(false)),
        },
        "/bin/false",
        (50, 700),
    )
    .await;
    until("the first token", 10, || n.rt.node.locked().is_some()).await;
    until_async("the token is refused and cleared", 10, || async {
        n.call(Some("T"), "GET", "/v1/hello", None).await.status == 401
    })
    .await;
    assert!(n.rt.node.locked().is_none());
    until_async("the new token works", 10, || async {
        n.call(Some("U"), "GET", "/v1/hello", None).await.status == 200
    })
    .await;
    assert_eq!(
        n.call(Some("T"), "GET", "/v1/hello", None).await.status,
        401
    );
}

#[tokio::test]
async fn a_token_less_answer_drops_the_token_of_a_role_that_changed() {
    let n = node_with(
        |i| match i {
            0 => answer(Some("T"), Some(false)),
            _ => answer(None, None),
        },
        "/bin/false",
        (50, 60_000),
    )
    .await;
    until("the first token", 10, || n.rt.node.locked().is_some()).await;
    until("the token is dropped", 10, || n.rt.node.locked().is_none()).await;
    assert_eq!(
        n.call(Some("T"), "GET", "/v1/hello", None).await.status,
        401
    );
}

#[tokio::test]
async fn an_open_takes_the_front_sid_and_a_known_sid_is_409() {
    let n = ready("/bin/false").await;
    let r = n.open(SID, json!({})).await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json()["sessionId"], SID);
    let list = n.call(Some("T"), "GET", "/v1/sessions", None).await.json();
    assert_eq!(list[0]["sessionId"], SID);
    let r = n.open(SID, json!({})).await;
    assert_eq!(r.status, 409);
    assert_eq!(r.json()["code"], "session_exists");
    // Another sid is another session; a stopped one frees its sid.
    assert_eq!(n.open(OTHER_SID, json!({})).await.status, 200);
    let r = n
        .call(Some("T"), "DELETE", &format!("/v1/sessions/{SID}"), None)
        .await;
    assert_eq!(r.status, 204);
    assert_eq!(n.open(SID, json!({})).await.status, 200);
}

#[tokio::test]
async fn a_tombstoned_sid_is_409_too() {
    let n = ready("/bin/false").await;
    n.put_config(json!({ "revision": 2, "lifetime": { "liveSessionTtlMs": 100 } }))
        .await;
    assert_eq!(n.open(SID, json!({})).await.status, 200);
    tokio::time::sleep(Duration::from_millis(250)).await;
    n.rt.gc_tick().await;
    assert!(n.rt.peek(SID).is_none() && n.rt.lookup(SID).is_some());
    let r = n.open(SID, json!({})).await;
    assert_eq!(r.status, 409);
    assert_eq!(r.json()["code"], "session_exists");
}

#[tokio::test]
async fn an_open_needs_a_front_sid_and_valid_inputs() {
    let n = ready("/bin/false").await;
    let mut no_sid = Node::open_body(SID, json!({}));
    no_sid.as_object_mut().unwrap().remove("sid");
    let r = n
        .call(Some("T"), "POST", "/v1/sessions", Some(no_sid))
        .await;
    assert_eq!(r.status, 400);
    for bad in [
        "",
        "abc",
        &SID.to_uppercase(),
        &format!("{SID}0"),
        &SID.replace('0', "g"),
    ] {
        assert_eq!(n.open(bad, json!({})).await.status, 400, "sid {bad:?}");
    }
    for url in ["file:///etc/passwd", "concat:a|b", "/media/x.mkv"] {
        let r = n.open(SID, json!({ "inputUrl": url })).await;
        assert_eq!(r.status, 400, "inputUrl {url}");
    }
    let r = n
        .open(
            SID,
            json!({ "inputUrl": "http://front/x", "inputToken": "a\r\nb" }),
        )
        .await;
    assert_eq!(r.status, 400);
}

#[tokio::test]
async fn fork_job_suffixes_the_job_key_and_the_host_listener_ignores_the_node_fields() {
    let n = ready("/bin/false").await;
    let plain = n.open(SID, json!({})).await.json();
    let forked = n.open(OTHER_SID, json!({ "forkJob": true })).await.json();
    let hash = |v: &Value| v["profileHash"].as_str().unwrap().to_string();
    // The second session is also a local sibling of the first (same owner, file, profile).
    assert!(!hash(&plain).contains("~i"), "{plain}");
    assert!(hash(&forked).contains("~i01234567") || hash(&forked).contains("~ifedcba98"));
    let alone = n
        .open(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            json!({ "ownerId": "bob", "forkJob": true }),
        )
        .await;
    assert!(
        hash(&alone.json()).contains("~iaaaaaaaa"),
        "{}",
        alone.text()
    );

    // The host's own listener never lets a request choose its sid or a source.
    let rt = n.rt.clone();
    let host_base = listen(fliks_engine::router(TOKEN.into(), rt)).await;
    let mut body = Node::open_body(
        SID,
        json!({ "inputUrl": "http://front/x", "inputToken": "t" }),
    );
    body["sid"] = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into();
    body["ownerId"] = "carol".into();
    let r = http(
        "POST",
        &format!("{host_base}/v1/sessions"),
        &[("authorization", &format!("Bearer {TOKEN}"))],
        Some(body),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_ne!(r.json()["sessionId"], "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
}

async fn master(n: &Node, token: Option<&str>, query: impl AsRef<str>) -> Res {
    let path = format!("/api/stream/1/master.m3u8{}", query.as_ref());
    n.call(token, "GET", &path, None).await
}

#[tokio::test]
async fn the_data_plane_grants_the_session_of_its_sid_to_the_node_token() {
    let n = ready("/bin/false").await;
    assert_eq!(n.open(SID, json!({})).await.status, 200);
    let r = master(&n, Some("T"), format!("?sid={SID}")).await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(r.text().starts_with("#EXTM3U"));
    // No credential is read: a user token in the query changes nothing.
    assert_eq!(
        master(&n, Some("T"), format!("?sid={SID}&token=user"))
            .await
            .status,
        200
    );
    assert_eq!(master(&n, None, format!("?sid={SID}")).await.status, 401);
    assert_eq!(
        master(&n, Some("U"), format!("?sid={SID}")).await.status,
        401
    );
    // The sid is validated before any lookup, and the session decides the file.
    for q in [
        "".to_string(),
        "?sid=".into(),
        "?sid=abc".into(),
        format!("?sid={}", SID.to_uppercase()),
    ] {
        assert_eq!(master(&n, Some("T"), q.clone()).await.status, 400, "{q}");
    }
    assert_eq!(
        master(&n, Some("T"), format!("?sid={OTHER_SID}"))
            .await
            .status,
        410
    );
    let r = n
        .call(
            Some("T"),
            "GET",
            &format!("/api/stream/2/master.m3u8?sid={SID}"),
            None,
        )
        .await;
    assert_eq!(r.status, 403);
    // A stopped session is gone for the data plane too.
    n.call(Some("T"), "DELETE", &format!("/v1/sessions/{SID}"), None)
        .await;
    assert_eq!(
        master(&n, Some("T"), format!("?sid={SID}")).await.status,
        410
    );
}

#[tokio::test]
async fn the_trust_marker_of_the_node_listener_is_not_forgeable_on_the_host_plane() {
    let n = ready("/bin/false").await;
    assert_eq!(n.open(SID, json!({})).await.status, 200);
    let e = engine_with(cpu_only(), "/bin/false", json!({})).await;
    // A host plane session of the same shape: the resolver denies an unknown credential.
    let f: Value = serde_json::from_str(FIXTURE).unwrap();
    let mut decide = f["input"].clone();
    decide["media"]["path"] = "/media/x.mkv".into();
    let r = e
        .control(
            "POST",
            "/v1/sessions",
            Some(json!({ "decide": decide, "ownerId": "alice" })),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let sid = r.json()["sessionId"].as_str().unwrap().to_string();
    let path = format!("/api/stream/1/master.m3u8?sid={sid}");
    let plain = e.get(&path, "nobody", &[]).await;
    assert_eq!(plain.status, 403);
    let forged = e.get(&path, "nobody", &[("x-engine-node", "1")]).await;
    assert_eq!(forged.status, 403);
}

#[tokio::test]
async fn get_node_reports_identity_and_load_with_nothing_saturated() {
    let n = ready("/bin/false").await;
    let r = n.call(Some("T"), "GET", "/v1/node", None).await;
    assert_eq!(r.status, 200);
    let v = r.json();
    assert_eq!(v["engineVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(v["protocolVersion"], 1);
    assert_eq!(v["devices"], json!([]));
    assert_eq!(v["cpu"]["playbackRuns"], 0);
    assert_eq!(v["cpu"]["slotsUsed"], 0);
    assert_eq!(v["cpu"]["saturated"], false);
    assert!(v["cpu"]["ffmpegSlots"].as_u64().unwrap() >= 1);
    assert!(v.get("update").is_none() && v.get("sessions").is_none());
    // Any engine answers it on its own plane, with the same instance id.
    let base = listen(fliks_engine::router(TOKEN.into(), n.rt.clone())).await;
    let r = http(
        "GET",
        &format!("{base}/v1/node"),
        &[("authorization", &format!("Bearer {TOKEN}"))],
        None,
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["instanceId"], v["instanceId"]);
    let hello = http(
        "GET",
        &format!("{base}/v1/hello"),
        &[("authorization", &format!("Bearer {TOKEN}"))],
        None,
    )
    .await;
    assert_eq!(hello.json()["instanceId"], v["instanceId"]);
}

#[tokio::test]
async fn a_gpu_node_reports_its_devices() {
    let hw = host(HwAccel::Vaapi, "/dev/dri/renderD128", "signal");
    let root = temp_dir("node-gpu");
    let rt = Runtime::with_tools(
        hw,
        fliks_engine::cache::Cache::new(root.to_path_buf(), None),
        "/bin/false".into(),
        "ffprobe".into(),
        "fpcalc".into(),
    );
    *rt.node.locked() = Some(node::NodeIdentity {
        token: "T".into(),
        role: NodeRole::Playback,
    });
    let addr = node::listen(&rt, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let r = http(
        "GET",
        &format!("http://{addr}/v1/node"),
        &[("authorization", "Bearer T")],
        None,
    )
    .await;
    let v = r.json();
    assert_eq!(v["devices"][0]["id"], "gpu0");
    assert_eq!(v["devices"][0]["hwAccel"], "vaapi");
    assert_eq!(v["devices"][0]["playbackReads"], 0);
    assert_eq!(v["devices"][0]["optimizeRuns"], 0);
    assert_eq!(v["devices"][0]["usable"], true);
    assert_eq!(v["devices"][0]["saturated"], false);
}

#[test]
fn the_tokens_never_show_in_debug() {
    let f: Value = serde_json::from_str(FIXTURE).unwrap();
    let req: OpenSessionRequest = serde_json::from_value(json!({
        "decide": f["input"], "inputUrl": "http://front/x", "inputToken": "secret-input"
    }))
    .unwrap();
    let shown = format!("{req:?}");
    assert!(
        !shown.contains("secret-input") && shown.contains("http://front/x"),
        "{shown}"
    );
    let hello: WorkerHelloResponse = serde_json::from_value(json!({
        "settings": settings(), "nodeToken": "secret-node"
    }))
    .unwrap();
    assert!(!format!("{hello:?}").contains("secret-node"));
    let id = node::NodeIdentity {
        token: "secret-node".into(),
        role: NodeRole::Both,
    };
    assert!(!format!("{id:?}").contains("secret-node"));
}

/// ffmpeg reads the session's file over `inputUrl` with the per-session bearer, never the node
/// token: the fake ffmpeg records the argv it was started with.
#[tokio::test]
async fn ffmpeg_reads_the_source_url_with_the_session_token() {
    let n = ready("/bin/false").await;
    let dir = temp_dir("fake-ffmpeg");
    let argv = dir.join("argv");
    let script = dir.join("ffmpeg");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexit 1\n",
            argv.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let rt = Runtime::with_tools(
        cpu_only(),
        fliks_engine::cache::Cache::new(n.root.join("recorder"), None),
        script.to_string_lossy().into_owned(),
        "ffprobe".into(),
        "fpcalc".into(),
    );
    *rt.node.locked() = Some(node::NodeIdentity {
        token: "T".into(),
        role: NodeRole::Playback,
    });
    let addr = node::listen(&rt, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let call = |path: &str, body: Value| {
        let url = format!("http://{addr}{path}");
        async move { http("PUT", &url, &[("authorization", "Bearer T")], Some(body)).await }
    };
    assert_eq!(
        call("/v1/config", json!({ "revision": 1 })).await.status,
        200
    );
    let url = format!("http://front.example/api/stream/1?sid={SID}");
    let mut body = Node::open_body(
        SID,
        json!({ "inputUrl": url, "inputToken": "per-session-token" }),
    );
    body["decide"]["media"]["path"] = "".into();
    let r = http(
        "POST",
        &format!("http://{addr}/v1/sessions"),
        &[("authorization", "Bearer T")],
        Some(body),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text());
    // An `auto` session starts its run on the first segment request.
    let seg_url = format!("http://{addr}/api/stream/1/1080p/seg-0000.m4s?sid={SID}");
    let seg = http("GET", &seg_url, &[("authorization", "Bearer T")], None);
    let _ = tokio::time::timeout(Duration::from_secs(15), seg).await;
    until("ffmpeg ran", 20, || argv.exists()).await;
    let args: Vec<String> = std::fs::read_to_string(&argv)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    let at = args.iter().position(|a| *a == "-i").expect("an input");
    assert_eq!(args[at + 1], url, "{args:?}");
    let headers = args.iter().position(|a| a == "-headers").expect("headers") + 1;
    assert!(
        args[headers].starts_with("Authorization: Bearer per-session-token"),
        "{args:?}"
    );
    assert!(headers < at, "input options precede the input: {args:?}");
    assert!(args.iter().all(|a| !a.contains("Bearer T")), "{args:?}");
}

#[tokio::test]
async fn a_text_or_file_burn_in_needs_a_node_that_shares_the_paths() {
    let n = ready("/bin/false").await;
    let on_url = |burn: Value| json!({ "inputUrl": "http://front/x", "burnIn": burn });
    for burn in [
        json!({ "type": "text", "text": { "ordinal": 0 } }),
        json!({ "type": "text", "text": { "path": "/media/x.srt" } }),
        json!({ "type": "image", "path": "/media/x.sup" }),
    ] {
        let r = n.open(SID, on_url(burn.clone())).await;
        assert_eq!(r.status, 400, "{burn}: {}", r.text());
    }
    // An image track by stream index is read from the input: allowed.
    let r = n
        .open(SID, on_url(json!({ "type": "image", "streamIndex": 3 })))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    // The same text burn-in on a node that shares the paths is fine; a track not in `info` is not.
    let text =
        |ordinal: u32| json!({ "burnIn": { "type": "text", "text": { "ordinal": ordinal } } });
    let r = n.open(OTHER_SID, text(2)).await;
    assert_eq!(r.status, 400, "{}", r.text());
    let r = n.open(OTHER_SID, text(0)).await;
    assert_eq!(r.status, 200, "{}", r.text());
}

#[tokio::test]
async fn get_node_reads_the_cache_size_of_the_last_scan_and_never_walks() {
    let n = ready("/bin/false").await;
    // The boot scan has run by now.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let dir = n.rt.cache.entry_dir(Some("alice"), 1, "abc");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.m4s"), vec![0u8; 1000]).unwrap();
    let used = || async {
        n.call(Some("T"), "GET", "/v1/node", None).await.json()["cacheUsedBytes"]
            .as_f64()
            .unwrap()
    };
    assert_eq!(used().await, 0.0, "no scan since the file was written");
    n.rt.cache_gc().await;
    assert_eq!(used().await, 1000.0);
    std::fs::write(dir.join("b.m4s"), vec![0u8; 500]).unwrap();
    assert_eq!(used().await, 1000.0, "the handler does not walk the cache");
    n.rt.cache_gc().await;
    assert_eq!(used().await, 1500.0);
}
