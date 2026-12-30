//! The front's client of one node: the shared https client, the node token as the only
//! credential, a timeout per call. Spec: `docs/spec/nodes.md` P4, P21.
use crate::http_client::{self, Client};
use axum::body::Bytes;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use fliks_engine_core::api::{
    EngineConfig, HeartbeatRequest, HeartbeatResponse, Hello, InvalidateRequest, JobStats,
    NodeLoad, OpenSessionRequest, OpenSessionResponse, SessionAction, SessionCommand,
};
use http_body_util::{BodyExt, Full, Limited};
use serde::de::DeserializeOwned;
use std::time::Duration;

/// Connection attempts give up after this (P10).
pub(crate) const CONNECT: Duration = Duration::from_secs(2);
/// `GET /v1/hello` that confirms a failed poll (P16).
pub(crate) const HELLO: Duration = Duration::from_secs(2);
pub(crate) const POLL: Duration = Duration::from_secs(3);
pub(crate) const PUSH: Duration = Duration::from_secs(5);
/// A node answers with a few KiB of JSON.
const MAX_ANSWER: usize = 1 << 20;

/// Why a call to a node failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CallError {
    /// 401: the node does not hold this token.
    Unauthorized,
    /// 404: an engine that predates the route.
    NotFound,
    /// 409: a configuration revision lower than the node's.
    Conflict,
    /// The connection itself failed (refused, unreachable, no route).
    Refused(String),
    Timeout,
    /// 400, 413 or 422: the request itself is refused, with the node's words.
    Rejected(String),
    Status(u16),
    Other(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized => f.write_str("unauthorized"),
            Self::NotFound => f.write_str("not found"),
            Self::Conflict => f.write_str("conflict"),
            Self::Refused(e) => write!(f, "connection failed: {e}"),
            Self::Timeout => f.write_str("timed out"),
            Self::Rejected(m) => write!(f, "rejected: {m}"),
            Self::Status(s) => write!(f, "status {s}"),
            Self::Other(e) => f.write_str(e),
        }
    }
}

/// A session the node lists: its id and its run's stats, whatever else the snapshot carries.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Held {
    pub session_id: String,
    #[serde(default)]
    pub job: Option<JobStats>,
}

pub(crate) struct NodeClient {
    client: Client,
    base: String,
    token: String,
}

impl NodeClient {
    /// `url` must be an http(s) URL with a host.
    pub(crate) fn new(url: &str, token: &str) -> Result<Self, String> {
        let uri: axum::http::Uri = url.parse().map_err(|e| format!("{e}"))?;
        if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none() {
            return Err("url must be http(s) with a host".into());
        }
        Ok(Self {
            client: http_client::client_with_connect_timeout(Some(CONNECT)),
            base: url.trim_end_matches('/').into(),
            token: token.into(),
        })
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<T, CallError> {
        let bytes = self.call_raw(method, path, body, timeout).await?;
        serde_json::from_slice(&bytes).map_err(|e| CallError::Other(format!("answer: {e}")))
    }

    /// The answer's body of a 2xx; the failure of any other status.
    async fn call_raw(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<Bytes, CallError> {
        let mut req = Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base))
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token));
        if body.is_some() {
            req = req.header(header::CONTENT_TYPE, "application/json");
        }
        let req = req
            .body(Full::new(Bytes::from(body.unwrap_or_default())))
            .map_err(|e| CallError::Other(e.to_string()))?;
        let call = async {
            let res = self.client.request(req).await.map_err(|e| {
                if e.is_connect() {
                    CallError::Refused(e.to_string())
                } else {
                    CallError::Other(e.to_string())
                }
            })?;
            let status = res.status();
            match status {
                s if s.is_success() => {}
                StatusCode::UNAUTHORIZED => return Err(CallError::Unauthorized),
                StatusCode::NOT_FOUND => return Err(CallError::NotFound),
                StatusCode::CONFLICT => {
                    let said = Limited::new(res.into_body(), 4096).collect().await.ok();
                    let said = said.and_then(|b| {
                        serde_json::from_slice::<serde_json::Value>(&b.to_bytes()).ok()
                    });
                    // No code: an older node, or a route whose 409 has one meaning.
                    return Err(match said.as_ref().and_then(|v| v["code"].as_str()) {
                        None | Some("session_exists") => CallError::Conflict,
                        Some(_) => CallError::Status(409),
                    });
                }
                StatusCode::BAD_REQUEST
                | StatusCode::PAYLOAD_TOO_LARGE
                | StatusCode::UNPROCESSABLE_ENTITY => {
                    let said = Limited::new(res.into_body(), 4096)
                        .collect()
                        .await
                        .map(|b| String::from_utf8_lossy(&b.to_bytes()).into_owned())
                        .unwrap_or_default();
                    return Err(CallError::Rejected(said));
                }
                s => return Err(CallError::Status(s.as_u16())),
            }
            Ok(Limited::new(res.into_body(), MAX_ANSWER)
                .collect()
                .await
                .map_err(|e| CallError::Other(e.to_string()))?
                .to_bytes())
        };
        tokio::time::timeout(timeout, call)
            .await
            .map_err(|_| CallError::Timeout)?
    }

    pub(crate) async fn hello(&self) -> Result<Hello, CallError> {
        self.call(Method::GET, "/v1/hello", None, HELLO).await
    }

    pub(crate) async fn load(&self) -> Result<NodeLoad, CallError> {
        self.call(Method::GET, "/v1/node", None, POLL).await
    }

    pub(crate) async fn config(&self) -> Result<EngineConfig, CallError> {
        self.call(Method::GET, "/v1/config", None, POLL).await
    }

    /// `POST /v1/sessions` under `timeout`: the node's answer, or why it gave none (`Conflict`:
    /// the sid is a live session or a tombstone there).
    pub(crate) async fn open(
        &self,
        req: &OpenSessionRequest,
        timeout: Duration,
    ) -> Result<OpenSessionResponse, CallError> {
        let body = serde_json::to_vec(req).map_err(|e| CallError::Other(e.to_string()))?;
        self.call(Method::POST, "/v1/sessions", Some(body), timeout)
            .await
    }

    /// `POST /v1/sessions/{sid}/heartbeat`: whether the node still holds the session.
    pub(crate) async fn heartbeat(
        &self,
        sid: &str,
        hb: &HeartbeatRequest,
    ) -> Result<HeartbeatResponse, CallError> {
        let body = serde_json::to_vec(hb).map_err(|e| CallError::Other(e.to_string()))?;
        self.call(
            Method::POST,
            &format!("/v1/sessions/{sid}/heartbeat"),
            Some(body),
            POLL,
        )
        .await
    }

    /// `POST /v1/sessions/{sid}/command`: `Conflict` when the node cannot (no running job, no pause).
    pub(crate) async fn command(&self, sid: &str, action: SessionAction) -> Result<(), CallError> {
        let body = serde_json::to_vec(&SessionCommand { action })
            .map_err(|e| CallError::Other(e.to_string()))?;
        self.call_raw(
            Method::POST,
            &format!("/v1/sessions/{sid}/command"),
            Some(body),
            POLL,
        )
        .await
        .map(drop)
    }

    /// `POST /v1/invalidate`.
    pub(crate) async fn invalidate(&self, media_file_id: u32) -> Result<(), CallError> {
        let body = serde_json::to_vec(&InvalidateRequest { media_file_id })
            .map_err(|e| CallError::Other(e.to_string()))?;
        self.call_raw(Method::POST, "/v1/invalidate", Some(body), POLL)
            .await
            .map(drop)
    }

    /// `GET /v1/sessions`: what the node holds.
    pub(crate) async fn sessions(&self) -> Result<Vec<Held>, CallError> {
        self.call(Method::GET, "/v1/sessions", None, POLL).await
    }

    /// `GET /v1/events` once the node answered: the SSE body, read by the caller.
    pub(crate) async fn events(&self) -> Result<hyper::body::Incoming, CallError> {
        let res = self.forward("/v1/events", HeaderMap::new(), POLL).await?;
        match res.status() {
            s if s.is_success() => Ok(res.into_body()),
            StatusCode::UNAUTHORIZED => Err(CallError::Unauthorized),
            s => Err(CallError::Status(s.as_u16())),
        }
    }

    /// `DELETE /v1/sessions/{sid}`: idempotent.
    pub(crate) async fn delete_session(&self, sid: &str) -> Result<(), CallError> {
        self.call_raw(Method::DELETE, &format!("/v1/sessions/{sid}"), None, PUSH)
            .await
            .map(drop)
    }

    /// A GET whose answer is streamed to the caller: the data plane of a placed session. Only the
    /// node token travels; `headers` are the caller's own picks.
    pub(crate) async fn forward(
        &self,
        path_and_query: &str,
        headers: HeaderMap,
        wait: Duration,
    ) -> Result<hyper::Response<hyper::body::Incoming>, CallError> {
        let mut req = Request::get(format!("{}{path_and_query}", self.base))
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .body(Full::new(Bytes::new()))
            .map_err(|e| CallError::Other(e.to_string()))?;
        req.headers_mut().extend(headers);
        let sent = self.client.request(req);
        match tokio::time::timeout(wait, sent).await {
            Err(_) => Err(CallError::Timeout),
            Ok(Err(e)) if e.is_connect() => Err(CallError::Refused(e.to_string())),
            Ok(Err(e)) => Err(CallError::Other(e.to_string())),
            Ok(Ok(res)) => Ok(res),
        }
    }

    pub(crate) async fn put_config(&self, config: &EngineConfig) -> Result<(), CallError> {
        let body = serde_json::to_vec(config).map_err(|e| CallError::Other(e.to_string()))?;
        self.call::<serde::de::IgnoredAny>(Method::PUT, "/v1/config", Some(body), PUSH)
            .await
            .map(drop)
    }
}
