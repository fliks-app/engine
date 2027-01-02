//! The node role: this engine runs playback sessions for a front engine. A restricted listener
//! behind the node token the host handed out at hello. Spec: `docs/spec/nodes.md` P2-P4, P20.
use crate::lock::Locked;
use crate::runtime::Runtime;
use crate::{AppState, serve, sessions};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{StatusCode, header::AUTHORIZATION},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use fliks_engine_core::api::{
    NodeCpuLoad, NodeDeviceLoad, NodeLoad, OpenSessionRequest, PROTOCOL_VERSION,
};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeRole {
    /// No lease loop: a hello every `keepalive`.
    Playback,
    /// Playback and optimization leases.
    Both,
}

/// What the host's hello answer made of this engine: the token its front dials it with.
#[derive(Clone, PartialEq, Eq)]
pub struct NodeIdentity {
    pub token: String,
    pub role: NodeRole,
}

impl std::fmt::Debug for NodeIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeIdentity")
            .field("token", &"<redacted>")
            .field("role", &self.role)
            .finish()
    }
}

/// How often a node says hello again: `keepalive` while it has no lease loop, `refused` after a 401.
#[derive(Debug, Clone, Copy)]
pub struct NodePace {
    pub keepalive: Duration,
    pub refused: Duration,
}

impl Default for NodePace {
    fn default() -> Self {
        Self {
            keepalive: Duration::from_secs(60),
            refused: Duration::from_secs(30),
        }
    }
}

/// Binds the node listener and serves it; the engine is then in node mode.
pub async fn listen(rt: &Arc<Runtime>, addr: SocketAddr) -> std::io::Result<SocketAddr> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    rt.node_mode.store(true, Relaxed);
    let app = router(rt.clone());
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("node listener {bound} stopped: {e}");
        }
    });
    Ok(bound)
}

/// The routes a front may call, and nothing else (404), all behind the node token.
pub fn router(rt: Arc<Runtime>) -> Router {
    let state = Arc::new(AppState {
        token: String::new(),
        instance_id: rt.instance_id.clone(),
        hw: rt.hw.clone(),
        rt: rt.clone(),
    });
    Router::new()
        .route("/v1/hello", get(crate::hello))
        .route("/v1/capabilities", get(crate::capabilities))
        .route("/v1/config", get(crate::get_config).put(crate::put_config))
        .route("/v1/node", get(get_node))
        .route("/v1/sessions", get(sessions::list).post(open))
        .route(
            "/v1/sessions/{sid}",
            get(sessions::get_one).delete(sessions::delete),
        )
        .route("/v1/sessions/{sid}/heartbeat", post(sessions::heartbeat))
        .route("/v1/sessions/{sid}/command", post(sessions::command))
        .route("/v1/invalidate", post(sessions::invalidate))
        .route("/v1/events", get(sessions::events))
        .layer(DefaultBodyLimit::max(crate::CONTROL_BODY_MAX))
        .with_state(state)
        .merge(serve::node_router(rt.clone()))
        .layer(middleware::from_fn_with_state(rt, auth))
}

/// 401 unless the request carries the node token this engine holds; a trusted request is
/// marked for the data plane, which then grants it without the host resolver.
async fn auth(
    State(rt): State<Arc<Runtime>>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let given = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    let trusted = rt
        .node
        .locked()
        .as_ref()
        .is_some_and(|n| crate::token_matches(given, &n.token));
    if !trusted {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(serve::NODE_TRUSTED.scope((), next.run(req)).await)
}

async fn open(State(s): State<Arc<AppState>>, Json(mut req): Json<OpenSessionRequest>) -> Response {
    s.rt.settle_open(&mut req, std::time::Duration::from_secs(5))
        .await;
    sessions::open_response(s.rt.open_on_node(req))
}

/// Identity and playback load of this engine.
fn load(rt: &Runtime, snap: &crate::hw::Snapshot) -> NodeLoad {
    let now = crate::runtime::now_ms();
    let devices = snap
        .devices
        .iter()
        .map(|d| NodeDeviceLoad {
            id: d.id.clone(),
            name: d.name.clone(),
            render_node: Some(d.render_node.clone()),
            kind: d.kind,
            hw_accel: d.detected.hw_accel,
            host_caps: d.detected.host_caps(),
            playback_reads: rt.slots.gpu_reads(&d.id) as u32,
            optimize_runs: rt.slots.optimize_runs(&d.id) as u32,
            saturated: rt.slots.device_saturated(&d.id, now),
            usable: rt.slots.device_usable(&d.id),
        })
        .collect();
    NodeLoad {
        instance_id: rt.instance_id.clone(),
        engine_version: env!("CARGO_PKG_VERSION").into(),
        protocol_version: PROTOCOL_VERSION,
        update: rt.update.status(),
        devices,
        cpu: NodeCpuLoad {
            host_caps: snap.host_caps(),
            playback_runs: rt.slots.software_playback() as u32,
            ffmpeg_slots: rt.slots.size() as u32,
            slots_used: rt.slots.cpu_in_use() as u32,
            saturated: rt.slots.cpu_saturated(now),
        },
        cache_used_bytes: rt.cache_used_bytes() as f64,
        egress_bytes: Some(rt.egress.total()),
        ffmpeg_version: snap.ffmpeg_version.clone(),
    }
}

#[utoipa::path(get, path = "/v1/node", responses(
    (status = 200, body = NodeLoad, description = "identity and playback load of this engine"),
    (status = 503, description = "hardware detection has not finished (Retry-After: 1)")))]
pub async fn get_node(State(s): State<Arc<AppState>>) -> Response {
    match s.hw.snapshot() {
        Some(snap) => Json(load(&s.rt, &snap)).into_response(),
        None => crate::not_ready().into_response(),
    }
}
