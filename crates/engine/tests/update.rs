//! Node self-update: a node engine in process against a fake host and a local https release
//! server whose CA the engine trusts through `SSL_CERT_FILE`. Spec: `docs/spec/nodes.md` P18.
#![cfg(unix)]
mod runtime_common;
use axum::{
    Json, Router,
    extract::{Path as UrlPath, State},
    http::StatusCode,
    routing::post,
};
use fliks_engine::lock::Locked;
use fliks_engine::node;
use fliks_engine::runtime::Runtime;
use fliks_engine::update::{Env, Step, first_step};
use fliks_engine_core::api::{HwAccel, NodeUpdateState, UPLOAD_CHUNK_BYTES};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use runtime_common::*;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::rustls::{ServerConfig, pki_types::PrivateKeyDer};

// A platform with packs: the unit has `tools/` and `karaoke/`.
const PLATFORM: &str = "darwin-arm64";

fn sha(bytes: &[u8]) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, bytes);
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// What a release path answers.
#[derive(Clone)]
enum Route {
    Body(Vec<u8>),
    Status(u16),
    Redirect(String),
    /// 503 `n` times.
    Flaky(u32, Vec<u8>),
    /// Announces the whole body, sends `n` bytes once and hangs up.
    Cut(usize, Vec<u8>),
}

/// An https release server: `/rel/v<version>/<asset>` and the requests it saw.
struct Release {
    port: u16,
    routes: Arc<Mutex<HashMap<String, Route>>>,
    seen: Arc<Mutex<Vec<String>>>,
    /// While closed, requests wait before they are answered.
    open: Arc<AtomicBool>,
}

static CA: Once = Once::new();
static LEAF: Mutex<Option<(Vec<u8>, Vec<u8>)>> = Mutex::new(None);

impl Release {
    async fn start() -> Self {
        CA.call_once(|| {
            let mut ca = CertificateParams::new(vec![]).unwrap();
            ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
            let key = KeyPair::generate().unwrap();
            let leaf = CertificateParams::new(vec!["localhost".into()])
                .unwrap()
                .signed_by(&key, &ca)
                .unwrap();
            let dir = temp_dir("update-ca");
            let file = dir.join("ca.pem");
            std::fs::write(&file, ca.pem()).unwrap();
            std::mem::forget(dir);
            // SAFETY: every test starts with this call, before any client of this binary exists.
            unsafe { std::env::set_var("SSL_CERT_FILE", &file) };
            *LEAF.locked() = Some((leaf.der().to_vec(), key.serialize_der()));
        });
        let (cert, key) = LEAF.locked().clone().unwrap();
        #[allow(deprecated)] // rustls has no non-deprecated ring provider
        let config = ServerConfig::builder_with_provider(
            tokio_rustls::rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.into()], PrivateKeyDer::try_from(key).unwrap())
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let this = Self {
            port,
            routes: Arc::default(),
            seen: Arc::default(),
            open: Arc::new(AtomicBool::new(true)),
        };
        let (routes, seen, open) = (this.routes.clone(), this.seen.clone(), this.open.clone());
        tokio::spawn(async move {
            loop {
                let (tcp, _) = l.accept().await.unwrap();
                let (acceptor, routes, seen, open) =
                    (acceptor.clone(), routes.clone(), seen.clone(), open.clone());
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut head = vec![];
                    while !head.ends_with(b"\r\n\r\n") {
                        let mut b = [0u8; 1];
                        if tls.read(&mut b).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(b[0]);
                    }
                    while !open.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    let head = String::from_utf8_lossy(&head).to_string();
                    let path = head.split(' ').nth(1).unwrap_or("").to_string();
                    let range = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("range: bytes=")
                                .map(str::to_string)
                        })
                        .and_then(|r| r.trim_end_matches('-').parse::<usize>().ok());
                    seen.locked().push(match range {
                        Some(r) => format!("{path} range={r}"),
                        None => path.clone(),
                    });
                    let route = {
                        let mut routes = routes.locked();
                        match routes.get_mut(&path) {
                            Some(Route::Flaky(n, body)) if *n > 0 => {
                                *n -= 1;
                                let _ = body;
                                Route::Status(503)
                            }
                            Some(Route::Flaky(_, body)) => Route::Body(body.clone()),
                            Some(Route::Cut(n, body)) => {
                                let cut = Route::Cut(*n, body.clone());
                                let whole = Route::Body(body.clone());
                                routes.insert(path.clone(), whole);
                                cut
                            }
                            Some(r) => r.clone(),
                            None => Route::Status(404),
                        }
                    };
                    let reply = match route {
                        Route::Status(s) => format!(
                            "HTTP/1.1 {s} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .into_bytes(),
                        Route::Redirect(to) => format!(
                            "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .into_bytes(),
                        Route::Body(body) => {
                            let from = range.unwrap_or(0).min(body.len());
                            let (status, extra) = if range.is_some() {
                                ("206 Partial Content", format!(
                                    "Content-Range: bytes {from}-{}/{}\r\n", body.len() - 1, body.len()))
                            } else {
                                ("200 OK", String::new())
                            };
                            let mut r = format!(
                                "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len() - from
                            )
                            .into_bytes();
                            r.extend_from_slice(&body[from..]);
                            r
                        }
                        Route::Cut(n, body) => {
                            let mut r = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                            .into_bytes();
                            r.extend_from_slice(&body[..n]);
                            r
                        }
                        Route::Flaky(..) => unreachable!(),
                    };
                    let _ = tls.write_all(&reply).await;
                    let _ = tls.flush().await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        this
    }

    fn set(&self, version: &str, asset: &str, route: Route) {
        self.routes
            .locked()
            .insert(format!("/rel/v{version}/{asset}"), route);
    }

    /// The asset and its `.sha256`, each saying what is true of `body` unless overridden.
    fn publish(&self, version: &str, asset: &str, body: &[u8]) {
        self.set(version, asset, Route::Body(body.to_vec()));
        self.set(
            version,
            &format!("{asset}.sha256"),
            Route::Body(format!("{}  {asset}\n", sha(body)).into_bytes()),
        );
    }

    fn requests(&self, needle: &str) -> usize {
        self.seen
            .locked()
            .iter()
            .filter(|p| p.contains(needle))
            .count()
    }
}

/// A binary that says it is `version`; `pad` makes it big enough to cut mid-transfer.
fn binary(version: &str, pad: usize) -> Vec<u8> {
    let mut b = format!("#!/bin/sh\necho 'fliks-engine {version}'\n#").into_bytes();
    b.extend(std::iter::repeat_n(b'x', pad));
    b
}

/// `<part>.tar.gz` holding `<part>/id`, and `extra` run in the directory before archiving.
fn archive(part: &str, id: &str, extra: &str) -> Vec<u8> {
    let dir = temp_dir("update-tar");
    std::fs::create_dir(dir.join(part)).unwrap();
    std::fs::write(dir.join(part).join("id"), id).unwrap();
    if !extra.is_empty() {
        let ok = std::process::Command::new("sh")
            .arg("-c")
            .arg(extra)
            .current_dir(dir.join(part))
            .status()
            .unwrap()
            .success();
        assert!(ok, "{extra}");
    }
    let out = dir.join("out.tar.gz");
    let ok = std::process::Command::new("tar")
        .args(["-czf"])
        .arg(&out)
        .arg("-C")
        .arg(&*dir)
        .arg(part)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    std::fs::read(out).unwrap()
}

/// A release of `version` with both packs: the offer the host hands out for it.
fn release_of(rel: &Release, version: &str, bin: &[u8]) -> Value {
    let (tools, karaoke) = (
        archive("tools", "new tools", ""),
        archive("karaoke", "new karaoke", ""),
    );
    rel.publish(version, &format!("fliks-engine-{PLATFORM}"), bin);
    rel.publish(
        version,
        &format!("fliks-engine-tools-{PLATFORM}.tar.gz"),
        &tools,
    );
    rel.publish(
        version,
        &format!("fliks-engine-karaoke-{PLATFORM}.tar.gz"),
        &karaoke,
    );
    json!({ "version": version, "sha256": sha(bin), "toolsSha256": sha(&tools),
        "karaokeSha256": sha(&karaoke) })
}

/// The fake host: hello answered by `plan(n)`, leases scripted, results and heartbeats recorded.
struct Host {
    plan: Box<dyn Fn(usize) -> Value + Send + Sync>,
    hellos: Mutex<Vec<Value>>,
    leases: Mutex<usize>,
    job: Option<Value>,
    results: Mutex<Vec<(u32, Value)>>,
    beats: Mutex<usize>,
}

async fn hello(State(h): State<Arc<Host>>, Json(body): Json<Value>) -> Json<Value> {
    let n = {
        let mut seen = h.hellos.locked();
        seen.push(body);
        seen.len() - 1
    };
    Json((h.plan)(n))
}

/// Lease 0 is the job (if any), then 204.
async fn lease(State(h): State<Arc<Host>>) -> (StatusCode, Json<Value>) {
    let n = {
        let mut l = h.leases.locked();
        *l += 1;
        *l - 1
    };
    match (&h.job, n) {
        (Some(job), 0) => (StatusCode::OK, Json(job.clone())),
        _ => {
            tokio::time::sleep(Duration::from_millis(300)).await;
            (StatusCode::NO_CONTENT, Json(json!(null)))
        }
    }
}

async fn heartbeat(State(h): State<Arc<Host>>) -> Json<Value> {
    *h.beats.locked() += 1;
    Json(json!({ "leaseUntil": 0, "cancel": false }))
}

async fn result(
    State(h): State<Arc<Host>>,
    UrlPath(id): UrlPath<u32>,
    Json(body): Json<Value>,
) -> StatusCode {
    h.results.locked().push((id, body));
    StatusCode::NO_CONTENT
}

struct Node {
    rt: Arc<Runtime>,
    host: Arc<Host>,
    /// The executable's directory.
    dir: TempDir,
    cache: TempDir,
    env: Env,
    base: String,
    /// Directories the node's job uses.
    keep: Vec<TempDir>,
}

fn settings() -> Value {
    json!({ "leaseS": 60, "heartbeatS": 1, "longPollS": 1, "uploadChunkBytes": UPLOAD_CHUNK_BYTES })
}

/// A hello answer: the node token, the role's lease switch and what the host offers.
fn answer(jobs: bool, update: Option<&Value>) -> Value {
    let mut body = json!({ "settings": settings(), "abandon": [], "nodeToken": "T", "jobs": jobs });
    if let Some(u) = update {
        body["update"] = u.clone();
    }
    body
}

/// A node at 1.0.0 with its tools and karaoke packs, hello answered by `plan`. `tweak` edits the
/// environment before the node starts.
async fn node(
    rel: &Release,
    plan: impl Fn(usize) -> Value + Send + Sync + 'static,
    job: Option<Value>,
    ffmpeg: &str,
    tweak: impl FnOnce(&mut Env),
) -> Node {
    let host = Arc::new(Host {
        plan: Box::new(plan),
        hellos: Mutex::new(vec![]),
        leases: Mutex::new(0),
        job,
        results: Mutex::new(vec![]),
        beats: Mutex::new(0),
    });
    let host_url = listen(
        Router::new()
            .route("/engine/workers/hello", post(hello))
            .route("/engine/jobs/lease", post(lease))
            .route("/engine/jobs/{id}/heartbeat", post(heartbeat))
            .route("/engine/jobs/{id}/result", post(result))
            .with_state(host.clone()),
    )
    .await;
    let dir = temp_dir("update-exe");
    std::fs::write(dir.join("fliks-engine"), "old binary").unwrap();
    for p in ["tools", "karaoke"] {
        std::fs::create_dir(dir.join(p)).unwrap();
        std::fs::write(dir.join(p).join("id"), format!("old {p}")).unwrap();
    }
    let cache = temp_dir("update-cache");
    let rt = Runtime::with_tools(
        host_of(HwAccel::None, "/dev/dri/renderD128", "signal"),
        fliks_engine::cache::Cache::new(cache.to_path_buf(), None),
        ffmpeg.into(),
        "ffprobe".into(),
        "fpcalc".into(),
    );
    rt.set_remote(host_url, "worker-secret".into());
    *rt.node_pace.locked() = node::NodePace {
        keepalive: Duration::from_millis(50),
        refused: Duration::from_millis(50),
    };
    let mut env = Env {
        exe: dir.join("fliks-engine"),
        version: "1.0.0".into(),
        platform: Some(PLATFORM),
        container: false,
        opted_out: false,
        releases: format!("https://localhost:{}/rel", rel.port),
        backoff: Duration::from_millis(100),
    };
    tweak(&mut env);
    rt.update.set_env(env.clone());
    let addr = node::listen(&rt, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    rt.start();
    Node {
        rt,
        host,
        dir,
        cache,
        env,
        base: format!("http://{addr}"),
        keep: vec![],
    }
}

fn host_of(hw: HwAccel, node: &str, pause: &str) -> Arc<fliks_engine::hw::Hw> {
    host(hw, node, pause)
}

impl Node {
    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.dir.join(rel)).unwrap_or_else(|_| "<missing>".into())
    }

    fn state(&self) -> Option<NodeUpdateState> {
        self.rt.update.status().map(|s| s.state)
    }

    async fn wait_state(&self, want: NodeUpdateState) {
        until("the update state", 20, || self.state() == Some(want)).await;
    }

    /// The swap done: the process would exit 75 now.
    async fn restarted(&self) {
        tokio::time::timeout(Duration::from_secs(30), self.rt.update.restart_requested())
            .await
            .expect("no restart requested");
    }

    async fn nothing_happens(&self) {
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(!self.rt.update.restarting());
        assert_eq!(self.read("fliks-engine"), "old binary");
        assert!(!self.dir.join("fliks-engine.old").exists());
    }
}

#[tokio::test]
async fn a_verified_update_swaps_the_executable_and_the_new_process_moves_the_directories() {
    let rel = Release::start().await;
    let bin = binary("2.0.0", 0);
    let offer = release_of(&rel, "2.0.0", &bin);
    let n = node(
        &rel,
        move |_| answer(false, Some(&offer)),
        None,
        "/bin/false",
        |_| {},
    )
    .await;
    n.restarted().await;
    assert_eq!(std::fs::read(n.dir.join("fliks-engine")).unwrap(), bin);
    assert_eq!(n.read("fliks-engine.old"), "old binary");
    let marker: Value = serde_json::from_str(&n.read("update-pending")).unwrap();
    assert_eq!(
        marker,
        json!({ "from": "1.0.0", "to": "2.0.0", "staged": ["tools", "karaoke"], "starts": [] })
    );
    // The old process moved the executable only.
    assert_eq!(n.read("tools/id"), "old tools");
    assert_eq!(n.read("update-staged/tools/id"), "new tools");
    assert!(
        !n.cache.join("update/2.0.0").exists(),
        "the downloads are removed"
    );
    let hello = n.host.hellos.locked()[0].clone();
    assert_eq!(hello["platform"], PLATFORM);
    assert_eq!(hello["pack"], json!(["tools", "karaoke"]));
    // Executable mode: the staged binary runs.
    let said = std::process::Command::new(n.dir.join("fliks-engine"))
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&said.stdout).trim(),
        "fliks-engine 2.0.0"
    );
    // The new process, started by the service manager, finishes the swap before anything else.
    let new = Env {
        version: "2.0.0".into(),
        ..n.env.clone()
    };
    assert_eq!(first_step(&new, 1_000), Step::Continue);
    assert_eq!(n.read("tools/id"), "new tools");
    assert_eq!(n.read("karaoke/id"), "new karaoke");
    assert_eq!(n.read("tools.old/id"), "old tools");
}

#[tokio::test]
async fn a_digest_that_matches_only_one_source_is_refused_and_the_failed_version_stays_failed() {
    let rel = Release::start().await;
    let bin = binary("2.0.0", 0);
    let good = release_of(&rel, "2.0.0", &bin);
    let asset = format!("fliks-engine-{PLATFORM}");
    let wrong = "0".repeat(64);
    // (what the host names, what the release publishes, what the release serves)
    type Case = (&'static str, Value, Option<Vec<u8>>, Option<String>);
    let cases: [Case; 3] = [
        (
            "the host names another digest",
            {
                let mut o = good.clone();
                o["sha256"] = wrong.clone().into();
                o
            },
            None,
            None,
        ),
        (
            "the release publishes another digest",
            good.clone(),
            None,
            Some(wrong.clone()),
        ),
        (
            "the bytes are not the ones both name",
            good.clone(),
            Some(binary("2.0.0", 9)),
            None,
        ),
    ];
    for (what, offer, served, published) in cases {
        let fresh = Release::start().await;
        release_of(&fresh, "2.0.0", &bin);
        if let Some(b) = served {
            fresh.set("2.0.0", &asset, Route::Body(b));
        }
        if let Some(p) = published {
            fresh.set(
                "2.0.0",
                &format!("{asset}.sha256"),
                Route::Body(p.into_bytes()),
            );
        }
        let o = offer.clone();
        let n = node(
            &fresh,
            move |_| answer(false, Some(&o)),
            None,
            "/bin/false",
            |_| {},
        )
        .await;
        n.wait_state(NodeUpdateState::Failed).await;
        assert_eq!(n.read("update-failed"), "2.0.0", "{what}");
        n.nothing_happens().await;
        assert!(!n.dir.join("update-pending").exists() && !n.dir.join("update-staged").exists());
        // Hellos go on (every 50 ms) and nothing is fetched again.
        let asked = fresh.requests(&format!("fliks-engine-{PLATFORM}"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            fresh.requests(&format!("fliks-engine-{PLATFORM}")),
            asked,
            "{what}"
        );
    }
    // A different target clears the failure and is attempted.
    let rel2 = Release::start().await;
    release_of(&rel2, "2.0.0", &bin);
    let mut bad = release_of(&rel2, "2.0.0", &bin);
    bad["sha256"] = wrong.into();
    let next = binary("2.0.1", 0);
    let next_offer = release_of(&rel2, "2.0.1", &next);
    let (b, nx) = (bad, next_offer);
    let n = node(
        &rel2,
        move |hello| answer(false, Some(if hello < 6 { &b } else { &nx })),
        None,
        "/bin/false",
        |_| {},
    )
    .await;
    n.wait_state(NodeUpdateState::Failed).await;
    assert_eq!(n.read("update-failed"), "2.0.0");
    n.restarted().await;
    assert!(!n.dir.join("update-failed").exists());
    assert_eq!(std::fs::read(n.dir.join("fliks-engine")).unwrap(), next);
}

#[tokio::test]
async fn a_redirect_to_http_is_refused() {
    let rel = Release::start().await;
    let offer = release_of(&rel, "2.0.0", &binary("2.0.0", 0));
    rel.set(
        "2.0.0",
        &format!("fliks-engine-{PLATFORM}"),
        Route::Redirect("http://localhost:9/evil".into()),
    );
    let n = node(
        &rel,
        move |_| answer(false, Some(&offer)),
        None,
        "/bin/false",
        |_| {},
    )
    .await;
    // Refused, never kept, and shown as a missing artefact while the retries go on.
    n.wait_state(NodeUpdateState::Unavailable).await;
    let st = n.rt.update.status().unwrap();
    assert_eq!(st.reason.as_deref(), Some("no_artefact"));
    n.nothing_happens().await;
    assert!(
        !n.cache
            .join(format!("update/2.0.0/fliks-engine-{PLATFORM}"))
            .exists()
    );
    assert!(!n.dir.join("update-staged").exists());
    // The release gets its binary: the next attempt completes.
    let bin = binary("2.0.0", 0);
    rel.publish("2.0.0", &format!("fliks-engine-{PLATFORM}"), &bin);
    n.restarted().await;
    assert_eq!(std::fs::read(n.dir.join("fliks-engine")).unwrap(), bin);
}

#[tokio::test]
async fn a_staged_binary_with_the_wrong_version_never_replaces_the_executable() {
    let rel = Release::start().await;
    let offer = release_of(&rel, "2.0.0", &binary("9.9.9", 0));
    let n = node(
        &rel,
        move |_| answer(false, Some(&offer)),
        None,
        "/bin/false",
        |_| {},
    )
    .await;
    n.wait_state(NodeUpdateState::Failed).await;
    assert_eq!(n.read("update-failed"), "2.0.0");
    assert_eq!(
        n.rt.update.status().unwrap().reason,
        None,
        "the front reads `failed` from the state"
    );
    n.nothing_happens().await;
    assert!(!n.dir.join("update-staged").exists());
    assert!(
        !n.cache.join("update/2.0.0").exists(),
        "the downloads are removed"
    );
}

#[tokio::test]
async fn an_archive_tar_cannot_list_fails_the_update() {
    let rel = Release::start().await;
    let mut offer = release_of(&rel, "2.0.0", &binary("2.0.0", 0));
    let junk = b"not an archive".to_vec();
    rel.publish(
        "2.0.0",
        &format!("fliks-engine-tools-{PLATFORM}.tar.gz"),
        &junk,
    );
    offer["toolsSha256"] = sha(&junk).into();
    let n = node(
        &rel,
        move |_| answer(false, Some(&offer)),
        None,
        "/bin/false",
        |_| {},
    )
    .await;
    n.wait_state(NodeUpdateState::Failed).await;
    assert_eq!(n.read("update-failed"), "2.0.0");
    n.nothing_happens().await;
}

#[tokio::test]
async fn an_off_node_asks_again_at_its_next_hello() {
    let rel = Release::start().await;
    let offer = release_of(&rel, "2.0.0", &binary("2.0.0", 0));
    let n = node(
        &rel,
        move |_| answer(false, Some(&offer)),
        None,
        "/bin/false",
        |e| e.opted_out = true,
    )
    .await;
    n.wait_state(NodeUpdateState::Off).await;
    assert_eq!(rel.requests("/rel/"), 0);
    // The operator fixes it: no restart of the node needed.
    n.rt.update.set_env(Env {
        opted_out: false,
        ..n.env.clone()
    });
    n.restarted().await;
    assert_eq!(n.read("fliks-engine.old"), "old binary");
}

#[tokio::test]
async fn an_archive_with_a_link_fails_the_update() {
    let rel = Release::start().await;
    let bin = binary("2.0.0", 0);
    let mut offer = release_of(&rel, "2.0.0", &bin);
    let tools = archive("tools", "new tools", "ln -s /etc/passwd leak");
    rel.publish(
        "2.0.0",
        &format!("fliks-engine-tools-{PLATFORM}.tar.gz"),
        &tools,
    );
    offer["toolsSha256"] = sha(&tools).into();
    let n = node(
        &rel,
        move |_| answer(false, Some(&offer)),
        None,
        "/bin/false",
        |_| {},
    )
    .await;
    n.wait_state(NodeUpdateState::Failed).await;
    assert_eq!(n.read("update-failed"), "2.0.0");
    n.nothing_happens().await;
    assert_eq!(n.read("tools/id"), "old tools");
}

#[tokio::test]
async fn preconditions_keep_a_node_from_downloading_and_say_why() {
    let rel = Release::start().await;
    let offer = release_of(&rel, "2.0.0", &binary("2.0.0", 0));
    type Tweak = fn(&mut Env);
    let cases: [(&str, Tweak); 3] = [
        ("container", |e| e.container = true),
        ("opted_out", |e| e.opted_out = true),
        ("not_writable", |e| {
            e.exe = e.exe.parent().unwrap().join("gone/fliks-engine")
        }),
    ];
    for (reason, tweak) in cases {
        let o = offer.clone();
        let n = node(
            &rel,
            move |_| answer(false, Some(&o)),
            None,
            "/bin/false",
            tweak,
        )
        .await;
        n.wait_state(NodeUpdateState::Off).await;
        let st = n.rt.update.status().unwrap();
        assert_eq!(
            (st.target.as_str(), st.reason.as_deref()),
            ("2.0.0", Some(reason))
        );
        // `GET /v1/node` carries it.
        let r = http(
            "GET",
            &format!("{}/v1/node", n.base),
            &[("authorization", "Bearer T")],
            None,
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.text());
        assert_eq!(
            r.json()["update"],
            json!({ "target": "2.0.0", "state": "off", "reason": reason })
        );
        n.nothing_happens().await;
    }
    assert_eq!(rel.requests("/rel/"), 0, "nothing was downloaded");
}

#[tokio::test]
async fn a_network_failure_is_retried_with_a_backoff_and_resumes_the_part() {
    let rel = Release::start().await;
    let bin = binary("2.0.0", 200_000);
    let offer = release_of(&rel, "2.0.0", &bin);
    let asset = format!("fliks-engine-{PLATFORM}");
    // 503, then a transfer that breaks after 50 KB, then the rest from the part.
    let cut = Route::Cut(50_000, bin.clone());
    rel.set("2.0.0", &asset, Route::Flaky(1, bin.clone()));
    let n = node(
        &rel,
        move |_| answer(false, Some(&offer)),
        None,
        "/bin/false",
        |_| {},
    )
    .await;
    until("the first refusal", 20, || {
        rel.requests(&format!("/{asset} ")) + rel.requests(&format!("/{asset}")) >= 1
    })
    .await;
    rel.set("2.0.0", &asset, cut);
    n.restarted().await;
    assert_eq!(std::fs::read(n.dir.join("fliks-engine")).unwrap(), bin);
    let seen = rel.seen.locked().clone();
    assert!(
        seen.iter()
            .any(|p| p.ends_with(&format!("{asset} range=50000"))),
        "{seen:?}"
    );
    assert!(!n.dir.join("update-failed").exists());
}

/// A running optimization job on a `both` node: the lease the host handed out, an ffmpeg
/// that decodes forever (any other call, such as a feature probe, fails at once).
fn verify_lease(media: &Path) -> Value {
    json!({ "id": 7, "attempt": 1, "leaseS": 60,
        "kind": { "type": "Verify", "payload": { "info":
            { "video": [{ "streamIndex": 0, "codec": "h264" }], "audio": [], "subtitles": [] } } },
        "inputPath": media })
}

fn sleeper(dir: &Path) -> PathBuf {
    let p = dir.join("ffmpeg");
    std::fs::write(
        &p,
        "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = -i ] && exec sleep 300; done\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    p
}

/// A node whose job 7 runs (it heartbeats) before the release answers its first request.
async fn busy_node(rel: &Release, offer: Value) -> Node {
    rel.open.store(false, Ordering::SeqCst);
    let (media, bin) = (temp_dir("update-media"), temp_dir("update-ffmpeg"));
    std::fs::write(media.join("a.mkv"), vec![1u8; 4096]).unwrap();
    let job = verify_lease(&media.join("a.mkv"));
    let ffmpeg = sleeper(&bin);
    let mut n = node(
        rel,
        move |_| answer(true, Some(&offer)),
        Some(job),
        ffmpeg.to_str().unwrap(),
        |_| {},
    )
    .await;
    n.keep = vec![media, bin];
    until("the job runs", 20, || *n.host.beats.locked() >= 1).await;
    rel.open.store(true, Ordering::SeqCst);
    n
}

#[tokio::test]
async fn no_lease_is_yielded_before_the_unit_is_verified() {
    let rel = Release::start().await;
    let offer = release_of(&rel, "2.0.0", &binary("9.9.9", 0));
    let n = busy_node(&rel, offer).await;
    n.wait_state(NodeUpdateState::Failed).await;
    n.nothing_happens().await;
    assert!(
        n.host.results.locked().is_empty(),
        "a failed update yields nothing"
    );
}

#[tokio::test]
async fn a_verified_unit_fails_the_held_leases_busy_and_swaps() {
    let rel = Release::start().await;
    let offer = release_of(&rel, "2.0.0", &binary("2.0.0", 0));
    let n = busy_node(&rel, offer).await;
    n.restarted().await;
    let results = n.host.results.locked().clone();
    assert_eq!(results.len(), 1, "{results:?}");
    let (id, body) = &results[0];
    assert_eq!(*id, 7);
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"]["class"], "busy", "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("engine update")
    );
    assert_eq!(n.read("fliks-engine.old"), "old binary");
}

/// The built binary in a directory of its own, with a marker for its own version.
fn installed_binary(starts: &[i64]) -> (TempDir, PathBuf, String) {
    let dir = temp_dir("update-bin");
    let exe = dir.join("fliks-engine");
    std::fs::copy(env!("CARGO_BIN_EXE_fliks-engine"), &exe).unwrap();
    let version = env!("CARGO_PKG_VERSION").to_string();
    std::fs::write(
        dir.join("update-pending"),
        json!({ "from": "0.0.1", "to": version, "staged": [], "starts": starts }).to_string(),
    )
    .unwrap();
    (dir, exe, version)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[test]
fn the_marker_step_runs_in_node_mode_only() {
    let now = now_ms();
    let (dir, exe, version) = installed_binary(&[now - 2_000, now - 1_000]);
    let before = std::fs::read_to_string(dir.join("update-pending")).unwrap();
    // `--version` is not a start.
    let said = std::process::Command::new(&exe)
        .arg("--version")
        .output()
        .unwrap();
    assert!(said.status.success());
    assert_eq!(
        String::from_utf8_lossy(&said.stdout).trim(),
        format!("fliks-engine {version}")
    );
    // Neither is a start of a plain engine.
    let mut plain = std::process::Command::new(&exe)
        .args(["--listen", "127.0.0.1:0"])
        .env("FLIKS_TRANSCODE_DIR", &*dir)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(plain.stdout.take().unwrap()),
        &mut line,
    )
    .unwrap();
    assert!(line.starts_with("FLIKS_ENGINE_LISTENING"), "{line}");
    plain.kill().unwrap();
    let _ = plain.wait();
    assert_eq!(
        std::fs::read_to_string(dir.join("update-pending")).unwrap(),
        before
    );
    // The 3rd start in node mode rolls back, records the version and exits 75 before listening.
    let node = std::process::Command::new(&exe)
        .args(["--node-listen", "127.0.0.1:0", "--listen", "127.0.0.1:0"])
        .env("FLIKS_WORKER_URL", "http://127.0.0.1:1")
        .env("FLIKS_WORKER_TOKEN", "x")
        .env("FLIKS_TRANSCODE_DIR", &*dir)
        .output()
        .unwrap();
    assert_eq!(
        node.status.code(),
        Some(75),
        "{}",
        String::from_utf8_lossy(&node.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("update-failed")).unwrap(),
        version
    );
    assert!(!dir.join("update-pending").exists());
    assert!(!String::from_utf8_lossy(&node.stdout).contains("FLIKS_ENGINE_LISTENING"));
}
