//! Control endpoints of the runtime: sessions, revocation, cache and events.
//! Spec: `docs/spec/runtime.md` sections 3, 5 and 7.
use crate::AppState;
use crate::runtime::OpenError;
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use fliks_engine_core::api::{
    CacheDeleteResult, CacheSummary, EngineEvent, HeartbeatRequest, HeartbeatResponse,
    InvalidateRequest, InvalidateResult, OpenSessionRequest, OpenSessionResponse, RevokeRequest,
    RevokeResult, SessionAction, SessionCommand, SessionRefused, SessionSnapshot,
};
use serde::Deserialize;
use std::sync::Arc;

type S = State<Arc<AppState>>;

#[utoipa::path(post, path = "/v1/sessions", operation_id = "open_session", request_body = OpenSessionRequest, responses(
    (status = 200, body = OpenSessionResponse, description = "the opened session"),
    (status = 400, description = "an invalid ownerId/path"),
    (status = 409, body = SessionRefused, description = "`owner_at_capacity` (the owner streams on `limit` other devices, `sessions` lists them), `transcode_at_capacity` (`limit` transcodes run), `video_conversion_off` (the video needs converting and the server has conversion off) or, on a node listener, `session_exists` (the sid is live or tombstoned)"),
    (status = 503, description = "no config set yet, or hardware detection has not finished (Retry-After: 1); body `{code: no_playback_node}` (no Retry-After): no node can take the session and the policy keeps it off this engine")))]
pub async fn open(State(s): S, Json(req): Json<OpenSessionRequest>) -> Response {
    open_response(s.rt.open(req).await)
}

/// The HTTP answer of an open, on the host's listener and on the node's.
pub(crate) fn open_response(open: Result<OpenSessionResponse, OpenError>) -> Response {
    match open {
        Ok(r) => Json(r).into_response(),
        Err(OpenError::NoConfig | OpenError::Detecting) => crate::not_ready().into_response(),
        Err(OpenError::BadRequest(m)) => (StatusCode::BAD_REQUEST, m).into_response(),
        Err(OpenError::OwnerAtCapacity { limit, sessions }) => refused(SessionRefused {
            code: "owner_at_capacity".into(),
            limit: Some(limit),
            sessions,
        }),
        Err(OpenError::TranscodeAtCapacity { limit }) => refused(SessionRefused {
            code: "transcode_at_capacity".into(),
            limit: Some(limit),
            sessions: vec![],
        }),
        Err(OpenError::NoPlaybackNode | OpenError::NodeFull) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(SessionRefused {
                code: "no_playback_node".into(),
                limit: None,
                sessions: vec![],
            }),
        )
            .into_response(),
        Err(OpenError::Revoked) => (
            StatusCode::GONE,
            Json(SessionRefused {
                code: "session_revoked".into(),
                limit: None,
                sessions: vec![],
            }),
        )
            .into_response(),
        Err(OpenError::VideoConversionOff) => refused(SessionRefused {
            code: "video_conversion_off".into(),
            limit: None,
            sessions: vec![],
        }),
        Err(OpenError::SessionExists) => refused(SessionRefused {
            code: "session_exists".into(),
            limit: None,
            sessions: vec![],
        }),
    }
}

fn refused(body: SessionRefused) -> Response {
    (StatusCode::CONFLICT, Json(body)).into_response()
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
pub struct ListQuery {
    owner_id: Option<String>,
    media_file_id: Option<u32>,
}

#[utoipa::path(get, path = "/v1/sessions", operation_id = "list_sessions", params(ListQuery),
    responses((status = 200, body = Vec<SessionSnapshot>, description = "open sessions")))]
pub async fn list(State(s): S, Query(q): Query<ListQuery>) -> Json<Vec<SessionSnapshot>> {
    Json(s.rt.list(q.owner_id.as_deref(), q.media_file_id))
}

#[utoipa::path(get, path = "/v1/sessions/{sid}", operation_id = "get_session", responses(
    (status = 200, body = SessionSnapshot, description = "the session"), (status = 404, description = "unknown or ended session")))]
pub async fn get_one(State(s): S, Path(sid): Path<String>) -> Response {
    match s.rt.peek(&sid) {
        Some(sess) => Json(s.rt.snapshot(&sess)).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct DeleteQuery {
    /// Default `stopped`.
    reason: Option<String>,
}

#[utoipa::path(delete, path = "/v1/sessions/{sid}", operation_id = "delete_session", params(DeleteQuery),
    responses((status = 204, description = "gone (idempotent); a live sid leaves its live session")))]
pub async fn delete(
    State(s): S,
    Path(sid): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> StatusCode {
    let reason = q.reason.as_deref().unwrap_or("stopped");
    // A live viewer's sid: it leaves its shared upstream.
    if !s.rt.live.leave(&s.rt, &sid, reason) {
        s.rt.stop(&sid, reason).await;
    }
    StatusCode::NO_CONTENT
}

#[utoipa::path(post, path = "/v1/sessions/{sid}/heartbeat", operation_id = "heartbeat_session", request_body = HeartbeatRequest, responses(
    (status = 200, body = HeartbeatResponse, description = "the heartbeat acknowledgement"), (status = 403, description = "not the session's owner")))]
pub async fn heartbeat(
    State(s): S,
    Path(sid): Path<String>,
    Json(hb): Json<HeartbeatRequest>,
) -> Response {
    let Some((sess, buried)) = s.rt.lookup(&sid) else {
        return Json(HeartbeatResponse { session_lost: true }).into_response();
    };
    if hb.owner_id.is_some() && hb.owner_id != sess.owner {
        return StatusCode::FORBIDDEN.into_response();
    }
    if buried {
        s.rt.revive(&sess);
    }
    s.rt.heartbeat(&sess, &hb);
    s.rt.relay_beat(&sess, &hb);
    Json(HeartbeatResponse {
        session_lost: false,
    })
    .into_response()
}

#[utoipa::path(post, path = "/v1/sessions/{sid}/command", operation_id = "command_session", request_body = SessionCommand, responses(
    (status = 204, description = "done"), (status = 404, description = "unknown session"),
    (status = 409, description = "no running job, or the host cannot pause ffmpeg")))]
pub async fn command(
    State(s): S,
    Path(sid): Path<String>,
    Json(c): Json<SessionCommand>,
) -> StatusCode {
    let Some(sess) = s.rt.peek(&sid) else {
        return StatusCode::NOT_FOUND;
    };
    let done = match c.action {
        SessionAction::Stop => s.rt.stop(&sid, "stopped").await,
        SessionAction::PauseJob => s.rt.pause_job(&sess, true).await,
        SessionAction::ResumeJob => s.rt.pause_job(&sess, false).await,
    };
    if done {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::CONFLICT
    }
}

#[utoipa::path(post, path = "/v1/revoke", request_body = RevokeRequest, responses(
    (status = 200, body = RevokeResult, description = "what was revoked"), (status = 400, description = "none of ownerId, mediaFileIds, credential")))]
pub async fn revoke(State(s): S, Json(r): Json<RevokeRequest>) -> Response {
    let files = r.media_file_ids.unwrap_or_default();
    if r.owner_id.is_none() && files.is_empty() && r.credential.is_none() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if let Some(c) = &r.credential {
        s.rt.resolver.purge_credential(c);
    }
    if r.owner_id.is_none() && files.is_empty() {
        return Json(RevokeResult { sessions: 0 }).into_response();
    }
    let sessions = s.rt.revoke(r.owner_id.as_deref(), &files).await;
    Json(RevokeResult { sessions }).into_response()
}

#[utoipa::path(post, path = "/v1/invalidate", request_body = InvalidateRequest,
    responses((status = 200, body = InvalidateResult, description = "what was invalidated")))]
pub async fn invalidate(State(s): S, Json(r): Json<InvalidateRequest>) -> Json<InvalidateResult> {
    let (jobs, cache_entries) = s.rt.invalidate(r.media_file_id).await;
    s.rt.nodes.invalidate(r.media_file_id).await;
    Json(InvalidateResult {
        jobs,
        cache_entries,
    })
}

#[utoipa::path(get, path = "/v1/cache", operation_id = "get_cache", responses((status = 200, body = CacheSummary, description = "the cache summary")))]
pub async fn cache(State(s): S) -> Json<CacheSummary> {
    Json(s.rt.cache_summary().await)
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
pub struct CacheQuery {
    media_file_id: Option<u32>,
    owner_id: Option<String>,
}

#[utoipa::path(delete, path = "/v1/cache", operation_id = "delete_cache", params(CacheQuery),
    responses((status = 200, body = CacheDeleteResult, description = "live entries are kept")))]
pub async fn cache_delete(State(s): S, Query(q): Query<CacheQuery>) -> Json<CacheDeleteResult> {
    Json(CacheDeleteResult {
        removed: s
            .rt
            .cache_delete(q.media_file_id, q.owner_id.as_deref())
            .await,
    })
}

#[utoipa::path(get, path = "/v1/events", responses((status = 200, body = EngineEvent,
    content_type = "text/event-stream", description = "one EngineEvent per `data:` line, event name = `type`")))]
pub async fn events(State(s): S) -> Response {
    s.rt.events.sse().into_response()
}
