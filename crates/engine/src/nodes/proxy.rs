//! The data plane of a placed session: its HLS routes are forwarded to its node with the node
//! token as the only credential (P15). A user credential never leaves the front: the `token`
//! query value is replaced by a placeholder and put back in playlist bodies.
use super::{CallError, NodeRef};
use crate::http_client::STALL;
use crate::runtime::Runtime;
use crate::serve::{encode, expired, retry};
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use fliks_engine_core::session::RETRY_AFTER_SECONDS;
use http_body_util::{BodyExt, Limited};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// What the node sees in place of the client's `token`; `encode` leaves it as it is.
const PLACEHOLDER: &str = "fliks-node-credential";
/// A segment waits up to a minute for its file on the node.
const WAIT: Duration = Duration::from_secs(75);
const MAX_PLAYLIST: usize = 8 << 20;
/// The request headers a node may see.
const SENT: [&str; 5] = [
    "range",
    "cmcd-request",
    "cmcd-object",
    "cmcd-status",
    "cmcd-session",
];
/// The answer headers the client may see (the CORS and cache ones are the front's own).
const KEPT: [HeaderName; 5] = [
    header::CONTENT_TYPE,
    header::CONTENT_LENGTH,
    header::CONTENT_RANGE,
    header::ACCEPT_RANGES,
    header::RETRY_AFTER,
];

/// The query a node is sent: the request's own, its `token` replaced, `sid` always the session's.
fn node_query(q: &HashMap<String, String>, sid: &str) -> String {
    let mut parts: Vec<String> = q
        .iter()
        .filter(|(k, _)| k.as_str() != "sid")
        .map(|(k, v)| {
            let v = if k == "token" { PLACEHOLDER } else { v };
            format!("{}={}", encode(k), encode(v))
        })
        .collect();
    parts.sort();
    parts.push(format!("sid={sid}"));
    parts.join("&")
}

/// A playlist the node built for the placeholder, as the client's own token would have built it.
fn restore(body: &str, q: &HashMap<String, String>) -> String {
    match q.get("token").filter(|t| !t.is_empty()) {
        Some(t) => body.replace(PLACEHOLDER, &encode(t)),
        None => body.to_string(),
    }
}

/// The request as the node gets it, and its answer as the client gets it. A node that cannot be
/// reached answers the client a retry: its link calls it down, which ends the session.
pub(crate) async fn forward(
    rt: &Arc<Runtime>,
    node: &NodeRef,
    sid: &str,
    path: &str,
    headers: &HeaderMap,
    q: &HashMap<String, String>,
) -> Response {
    let Some(client) = rt.nodes.client(&node.id) else {
        return retry(RETRY_AFTER_SECONDS);
    };
    let mut sent = HeaderMap::new();
    for name in SENT {
        if let Some(v) = headers.get(name) {
            sent.insert(HeaderName::from_static(name), v.clone());
        }
    }
    let target = format!("{path}?{}", node_query(q, sid));
    let res = match client.forward(&target, sent, WAIT).await {
        Ok(r) => r,
        Err(CallError::Refused(_) | CallError::Timeout | CallError::Other(_)) => {
            return retry(RETRY_AFTER_SECONDS);
        }
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    // A node that does not know the front's token is no answer for the player.
    if matches!(
        res.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        rt.nodes.unauthorized(&node.id);
        return retry(RETRY_AFTER_SECONDS);
    }
    rt.nodes.contacted(&node.id);
    // The node dropped the session: it is lost for the front too.
    if res.status() == StatusCode::GONE {
        let (rt, owned) = (rt.clone(), sid.to_string());
        tokio::spawn(async move { rt.stop(&owned, "node_lost").await });
        return expired(Some(sid));
    }
    let (parts, body) = res.into_parts();
    let playlist = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.contains("mpegurl"));
    let mut out = Response::builder().status(parts.status);
    for name in KEPT {
        // A playlist is rewritten: its length is the new body's.
        if playlist && name == header::CONTENT_LENGTH {
            continue;
        }
        if let Some(v) = parts.headers.get(&name) {
            out = out.header(&name, v);
        }
    }
    let out = if playlist {
        let bytes: Bytes = match Limited::new(body, MAX_PLAYLIST).collect().await {
            Ok(b) => b.to_bytes(),
            Err(_) => return retry(RETRY_AFTER_SECONDS),
        };
        let text = restore(&String::from_utf8_lossy(&bytes), q);
        out.header(header::CONTENT_LENGTH, text.len())
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(text))
    } else {
        out.header(header::CACHE_CONTROL, "no-store")
            .body(Body::from_stream(idle_guard(body)))
    };
    out.unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}

/// The node's body, cut with an error when it stays silent for `STALL`.
fn idle_guard(
    body: hyper::body::Incoming,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    use futures_util::StreamExt;
    futures_util::stream::unfold(Some(body.into_data_stream()), |state| async move {
        let mut stream = state?;
        match tokio::time::timeout(STALL, stream.next()).await {
            Ok(Some(chunk)) => Some((chunk.map_err(std::io::Error::other), Some(stream))),
            Ok(None) => None,
            Err(_) => Some((
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the node stopped sending",
                )),
                None,
            )),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect()
    }

    #[test]
    fn the_node_sees_a_placeholder_and_the_sessions_sid_never_the_credential() {
        let q = query(&[
            ("token", "a b/secret"),
            ("sid", "other"),
            ("startAt", "12.5"),
        ]);
        let sent = node_query(&q, "aaaa");
        assert_eq!(sent, "startAt=12.5&token=fliks-node-credential&sid=aaaa");
        assert!(!sent.contains("secret"));
        // A credential that came by header or cookie leaves no token to hide.
        assert_eq!(node_query(&query(&[]), "aaaa"), "sid=aaaa");
    }

    #[test]
    fn a_playlist_gets_the_clients_own_token_back() {
        let body = "#EXTM3U\n/api/stream/1/720p/index.m3u8?token=fliks-node-credential&sid=s\n\
                    /api/stream/1/720p/init.mp4?token=fliks-node-credential&sid=s&g=2\n";
        let q = query(&[("token", "a b/c")]);
        let got = restore(body, &q);
        assert!(got.contains("?token=a%20b%2Fc&sid=s"), "{got}");
        assert!(!got.contains(PLACEHOLDER));
        assert_eq!(restore(body, &query(&[])), body);
    }
}
