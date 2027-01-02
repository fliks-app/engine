//! Control plane of fliks-engine (`/v1/*`, bearer auth).
pub mod cache;
pub mod downloads;
pub mod events;
pub mod gateway;
pub mod http_client;
pub mod hw;
pub mod intro;
pub mod jobs;
pub mod karaoke;
pub mod live;
pub mod lock;
pub mod logtap;
pub mod node;
pub mod nodes;
pub mod probe;
pub mod proc;
pub mod remux;
pub mod resolve;
pub mod runtime;
pub mod safe_write;
pub mod serve;
pub mod sessions;
pub mod slots;
pub mod supervise;
pub mod token;
pub mod update;
pub mod worker;

use crate::lock::Locked;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{
        HeaderValue, StatusCode,
        header::{AUTHORIZATION, RETRY_AFTER},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use fliks_engine_core::api::{
    CapabilitiesResponse, DecideBody, Decision, DeviceProfile, EngineConfig, EstimateSizesRequest,
    Fingerprint, Hello, IntroDetectRequest, IntroDetectResponse, IntroEpisode, IntroSegment,
    JOB_FAMILIES, JobFamilies, JobHeartbeatRequest, JobHeartbeatResponse, JobPriorityRequest,
    JobResultRequest, LeaseRequest, LeasedJob, MediaInfo, NodeLoad, NodeStatus, PROTOCOL_VERSION,
    QualityEstimate, ResolveRequest, ResolveResponse, SessionExpired, SourceScan, UploadAck,
    WorkerHello, WorkerHelloResponse, WorkerSettingsRequest,
};
use fliks_engine_core::hw::selected_render_node;
use std::sync::Arc;
use utoipa::OpenApi;

pub struct AppState {
    token: String,
    instance_id: String,
    hw: Arc<hw::Hw>,
    /// Sessions, jobs, cache and the config (`None` until the host's first `PUT /v1/config`).
    pub rt: Arc<runtime::Runtime>,
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("os rng");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(OpenApi)]
#[openapi(
    info(title = "fliks-engine", version = "1"),
    paths(hello, capabilities, get_config, put_config, decide, estimate_sizes, probe::probe,
        sessions::open, sessions::list, sessions::get_one, sessions::delete, sessions::heartbeat,
        sessions::command, sessions::revoke, sessions::invalidate, sessions::cache,
        sessions::cache_delete, sessions::events, node::get_node, nodes::get_nodes, jobs::create, jobs::list, jobs::get_one,
        jobs::raise_priority, jobs::delete, jobs::cover::get, jobs::still::get_job, jobs::sprite::get, jobs::sprite::put, karaoke::list, karaoke::download, karaoke::verify, karaoke::delete, karaoke::delete_orphan, intro::detect, live::open_handler, live::list_handler, live::get_handler, live::pipes_handler,
        live::start_recording, live::list_recordings, live::update_recording, live::delete_recording,
        live::close_pipes_handler),
    components(schemas(MediaInfo, DeviceProfile, SourceScan, Fingerprint, IntroDetectRequest,
        IntroDetectResponse, IntroEpisode, IntroSegment, ResolveRequest, ResolveResponse,
        SessionExpired, WorkerHello, WorkerHelloResponse, WorkerSettingsRequest, LeaseRequest, LeasedJob,
        JobHeartbeatRequest, JobHeartbeatResponse, JobPriorityRequest, UploadAck, JobResultRequest, NodeLoad,
        NodeStatus)),
    modifiers(&Bearer)
)]
pub struct ApiDoc;

struct Bearer;

impl utoipa::Modify for Bearer {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
        let scheme =
            SecurityScheme::Http(HttpBuilder::new().scheme(HttpAuthScheme::Bearer).build());
        openapi
            .components
            .get_or_insert_default()
            .add_security_scheme("bearer", scheme);
        openapi.security = Some(vec![utoipa::openapi::security::SecurityRequirement::new::<
            _,
            _,
            String,
        >("bearer", [])]);
    }
}

/// Control plane and data plane over a runtime whose cache and ffmpeg come from the environment.
pub fn app(token: String, hw: Arc<hw::Hw>) -> Router {
    let rt = runtime::Runtime::new(hw, cache::Cache::from_env(), hw::ffmpeg_path());
    router(token, rt)
}

/// Request bodies of the control plane: axum's default, stated so it stays when axum changes it.
const CONTROL_BODY_MAX: usize = 2 << 20;

/// A season's fingerprints in one request: about 8 hashes per second of lookup, 11 bytes each as JSON,
/// so 64 MiB holds hundreds of episodes of a 20 minute lookup. Detection is pairwise and needs every
/// episode in one call.
const INTRO_BODY_MAX: usize = 64 << 20;

/// `/v1/*` behind the bearer, and the data plane (`serve::router`) beside it, resolver-gated.
pub fn router(token: String, rt: Arc<runtime::Runtime>) -> Router {
    let state = Arc::new(AppState {
        token,
        instance_id: rt.instance_id.clone(),
        hw: rt.hw.clone(),
        rt: rt.clone(),
    });
    let control = Router::new()
        .route("/v1/hello", get(hello))
        .route("/v1/capabilities", get(capabilities))
        .route("/v1/config", get(get_config).put(put_config))
        .route("/v1/node", get(node::get_node))
        .route("/v1/nodes", get(nodes::get_nodes))
        .route("/v1/decide", post(decide))
        .route("/v1/estimate-sizes", post(estimate_sizes))
        .route("/v1/probe", post(probe::probe))
        .route("/v1/sessions", get(sessions::list).post(sessions::open))
        .route(
            "/v1/sessions/{sid}",
            get(sessions::get_one).delete(sessions::delete),
        )
        .route("/v1/sessions/{sid}/heartbeat", post(sessions::heartbeat))
        .route("/v1/sessions/{sid}/command", post(sessions::command))
        .route("/v1/revoke", post(sessions::revoke))
        .route("/v1/invalidate", post(sessions::invalidate))
        .route(
            "/v1/cache",
            get(sessions::cache).delete(sessions::cache_delete),
        )
        .route("/v1/events", get(sessions::events))
        .route("/v1/jobs", get(jobs::list).post(jobs::create))
        .route("/v1/jobs/{id}", get(jobs::get_one).delete(jobs::delete))
        .route("/v1/jobs/{id}/priority", post(jobs::raise_priority))
        .route("/v1/covers/{id}", get(jobs::cover::get))
        .route("/v1/stills/{id}/{job}", get(jobs::still::get_job))
        .route(
            "/v1/sprites/{id}",
            get(jobs::sprite::get).put(jobs::sprite::put),
        )
        .route("/v1/models", get(karaoke::list))
        .route("/v1/models/{id}", axum::routing::delete(karaoke::delete))
        .route(
            "/v1/models/orphans/{name}",
            axum::routing::delete(karaoke::delete_orphan),
        )
        .route("/v1/models/{id}/download", post(karaoke::download))
        .route("/v1/models/{id}/verify", post(karaoke::verify))
        .route(
            "/v1/intro-detect",
            post(intro::detect).layer(DefaultBodyLimit::max(INTRO_BODY_MAX)),
        )
        .route("/v1/live", get(live::list_handler).post(live::open_handler))
        .route("/v1/live/pipes", get(live::pipes_handler))
        .route(
            "/v1/live/pipes/{capacityToken}",
            axum::routing::delete(live::close_pipes_handler),
        )
        .route(
            "/v1/live/recordings",
            get(live::list_recordings).post(live::start_recording),
        )
        .route(
            "/v1/live/recordings/{recordingId}",
            axum::routing::patch(live::update_recording).delete(live::delete_recording),
        )
        .route("/v1/live/{sid}", get(live::get_handler))
        .layer(DefaultBodyLimit::max(CONTROL_BODY_MAX))
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state);
    control.merge(serve::router(rt))
}

async fn auth(
    State(s): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let given = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if token_matches(given, &s.token) {
        Ok(next.run(req).await)
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

/// `given` equals `expected`; the time does not leak the matching prefix length.
pub(crate) fn token_matches(given: &str, expected: &str) -> bool {
    // XOR-fold so the comparison time does not leak the matching prefix length.
    let diff = given.len() ^ expected.len()
        | given
            .bytes()
            .zip(expected.bytes())
            .fold(0, |a, (x, y)| a | (x ^ y) as usize);
    diff == 0
}

#[utoipa::path(get, path = "/v1/hello", responses((status = 200, body = Hello, description = "the engine greeting")))]
async fn hello(State(s): State<Arc<AppState>>) -> Json<Hello> {
    Json(Hello {
        engine_version: env!("CARGO_PKG_VERSION").into(),
        protocol_version: PROTOCOL_VERSION,
        features: {
            let mut features = vec![
                "decide".into(),
                "estimate-sizes".into(),
                "capabilities".into(),
                "probe".into(),
                "sessions".into(),
                "serve".into(),
                "events".into(),
                "revoke".into(),
                "jobs".into(),
                "scan".into(),
                "fingerprint".into(),
                "subtitle-extract".into(),
                "cover".into(),
                "still".into(),
                "merge".into(),
                "pcm".into(),
                "live".into(),
                "intro-detect".into(),
                "session-replaces".into(),
                "session-limits".into(),
                "speedtest".into(),
                "item-parts".into(),
                "device-credentials".into(),
                "video-conversion-limit".into(),
            ];
            features.extend(jobs::optional_features());
            features.extend(s.rt.karaoke.features(&s.rt.ffmpeg).await);
            features
        },
        instance_id: s.instance_id.clone(),
        job_families: JOB_FAMILIES
            .iter()
            .map(|(kind, families)| JobFamilies {
                kind: (*kind).into(),
                families: families.to_vec(),
            })
            .collect(),
    })
}

/// The binary named by env `var`, else `default` on PATH.
pub fn tool_path(var: &str, default: &str) -> String {
    std::env::var(var)
        .ok()
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| default.into())
}

/// Https with the platform's roots (`SSL_CERT_FILE`/`SSL_CERT_DIR` override them), empty roots when
/// none load: an https peer then fails at connect, plain http still works.
pub(crate) fn tls_builder()
-> hyper_rustls::HttpsConnectorBuilder<hyper_rustls::builderstates::WantsSchemes> {
    #[allow(deprecated)] // rustls has no non-deprecated ring provider
    let provider = rustls::crypto::ring::default_provider();
    hyper_rustls::HttpsConnectorBuilder::new()
        .with_provider_and_native_roots(provider.clone())
        .unwrap_or_else(|e| {
            tracing::warn!("no root certificates ({e}): https peers will fail");
            let config = rustls::ClientConfig::builder_with_provider(provider.into())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth();
            hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(config)
        })
}

/// Detection runs from boot and the host pushes its config once it sees this instance: until both
/// are in, it is told to retry.
pub(crate) fn not_ready() -> (StatusCode, [(axum::http::HeaderName, HeaderValue); 1]) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(RETRY_AFTER, HeaderValue::from_static("1"))],
    )
}

#[utoipa::path(get, path = "/v1/capabilities", responses(
    (status = 200, body = CapabilitiesResponse, description = "host capabilities"),
    (status = 503, description = "hardware detection has not finished (Retry-After: 1)")))]
async fn capabilities(State(s): State<Arc<AppState>>) -> Response {
    match s.hw.snapshot() {
        Some(snap) => Json(CapabilitiesResponse {
            capabilities: snap.capabilities(),
            host_caps: snap.host_caps(),
            ffmpeg_slots_auto: Some(crate::slots::auto_size() as u32),
        })
        .into_response(),
        None => not_ready().into_response(),
    }
}

#[utoipa::path(get, path = "/v1/config", responses((status = 200, body = EngineConfig, description = "the current engine config")))]
async fn get_config(State(s): State<Arc<AppState>>) -> Json<EngineConfig> {
    Json(EngineConfig::clone(&s.rt.current_config()))
}

#[utoipa::path(put, path = "/v1/config", request_body = EngineConfig,
    responses((status = 200, body = EngineConfig, description = "the current engine config"), (status = 409, description = "revision lower than current")))]
async fn put_config(
    State(s): State<Arc<AppState>>,
    Json(new): Json<EngineConfig>,
) -> Result<Json<EngineConfig>, StatusCode> {
    let old_policy = {
        let mut cur = s.rt.config.locked();
        if new.revision < cur.as_ref().map_or(0, |c| c.revision) {
            return Err(StatusCode::CONFLICT);
        }
        let old = cur
            .as_ref()
            .and_then(|c| c.nodes.as_ref())
            .map_or(Default::default(), |n| n.policy);
        *cur = Some(Arc::new(new.clone()));
        old
    };
    s.rt.slots.set_size(new.streaming.ffmpeg_slots);
    s.hw.set_pin(hw::Pin {
        node: selected_render_node(&new.streaming.gpu_render_node),
        opencl_device: new.streaming.opencl_device.clone(),
    });
    karaoke::set_threads(new.streaming.ort_threads);
    s.rt.nodes.adopt(&s.rt, &new);
    s.rt.adopt_policy(old_policy).await;
    Ok(Json(new))
}

#[utoipa::path(post, path = "/v1/decide", request_body = DecideBody,
    responses((status = 200, body = Decision, description = "the playback decision"),
    (status = 503, description = "no config set yet, or no `hostCaps` given and hardware detection has not finished (Retry-After: 1)")))]
async fn decide(State(s): State<Arc<AppState>>, Json(body): Json<DecideBody>) -> Response {
    let Some(config) = s.rt.config.locked().clone() else {
        return not_ready().into_response();
    };
    let mut body = body;
    // No file is read here: only the crop that cannot fit is dropped.
    if let Some(v) = body.request.info.video.first_mut() {
        v.drop_outside_crop();
    }
    if let Some(caps) = body.host_caps {
        return Json(fliks_engine_core::decide::decide(
            &body.request,
            &caps,
            &config.streaming,
        ))
        .into_response();
    }
    let Some(snap) = s.hw.snapshot() else {
        return not_ready().into_response();
    };
    let mut request = body.request;
    request.caps.max_converted_height = s.rt.conversion_limit(&config, &request.info);
    let (decision, ..) =
        s.rt.decide_placed(&request, &snap.host_caps(), &config.streaming);
    Json(decision).into_response()
}

#[utoipa::path(post, path = "/v1/estimate-sizes", request_body = EstimateSizesRequest,
    responses((status = 200, body = Vec<QualityEstimate>, description = "estimated size per quality")))]
async fn estimate_sizes(
    State(s): State<Arc<AppState>>,
    Json(req): Json<EstimateSizesRequest>,
) -> Json<Vec<QualityEstimate>> {
    let config = s.rt.config.locked().clone();
    let limit = config.and_then(|c| s.rt.conversion_limit(&c, &req.info));
    Json(fliks_engine_core::decide::estimate_sizes(&req, limit))
}

#[cfg(test)]
mod openapi_version {
    // The spec version tracks the protocol, not the crate, so release bumps don't drift openapi.json.
    #[test]
    fn matches_protocol() {
        use utoipa::OpenApi;
        assert_eq!(
            super::ApiDoc::openapi().info.version,
            fliks_engine_core::api::PROTOCOL_VERSION.to_string()
        );
    }
}
