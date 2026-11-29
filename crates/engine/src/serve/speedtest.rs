//! `GET /api/speedtest?bytes=<n>`: n random bytes for a client to time its link to the server.

use super::{Q, S, access, text};
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use fliks_engine_core::api::ResolvePurpose;
use std::sync::OnceLock;

const MAX_BYTES: u64 = 1 << 30;
const BLOCK: usize = 1 << 20;

/// Random, so a compressing proxy cannot shrink it; one block, repeated.
fn block() -> &'static Bytes {
    static BLOCK_BYTES: OnceLock<Bytes> = OnceLock::new();
    BLOCK_BYTES.get_or_init(|| {
        let mut buf = vec![0u8; BLOCK];
        getrandom::fill(&mut buf).expect("os rng");
        Bytes::from(buf)
    })
}

pub(super) async fn speedtest(State(rt): S, headers: HeaderMap, Query(q): Q) -> Response {
    let Some(n) = q
        .get("bytes")
        .and_then(|b| b.parse::<u64>().ok())
        .filter(|n| (1..=MAX_BYTES).contains(n))
    else {
        return text(StatusCode::BAD_REQUEST, "bytes: 1 to 1073741824");
    };
    if let Err(r) = access(&rt, 0, ResolvePurpose::Probe, &headers, &q, (None, None)).await {
        return r;
    }
    let block = block().clone();
    let body = Body::from_stream(futures_util::stream::unfold(n, move |left| {
        let block = block.clone();
        async move {
            if left == 0 {
                return None;
            }
            let take = left.min(BLOCK as u64) as usize;
            Some((
                Ok::<_, std::io::Error>(block.slice(..take)),
                left - take as u64,
            ))
        }
    }));
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_LENGTH, n.to_string()),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        body,
    )
        .into_response()
}
