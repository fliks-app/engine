//! Media egress: the bytes of every response body the data plane sends, per engine and per session.

use super::SPEEDTEST;
use crate::lock::Locked;
use crate::runtime::Runtime;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use http_body::{Frame, SizeHint};
use std::cell::RefCell;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};

/// The engine's total and a counter per session, looked up once per request.
#[derive(Default)]
pub(crate) struct Egress {
    total: Arc<AtomicU64>,
    sessions: Mutex<HashMap<String, Arc<AtomicU64>>>,
}

impl Egress {
    pub(crate) fn total(&self) -> f64 {
        self.total.load(Relaxed) as f64
    }

    /// Bytes sent for `sid`; zero before its first response.
    pub(crate) fn served(&self, sid: &str) -> f64 {
        let s = self.sessions.locked();
        s.get(sid).map_or(0.0, |c| c.load(Relaxed) as f64)
    }

    pub(super) fn session(&self, sid: &str) -> Arc<AtomicU64> {
        let mut s = self.sessions.locked();
        match s.get(sid) {
            Some(c) => c.clone(),
            None => s.entry(sid.into()).or_default().clone(),
        }
    }

    /// Drops the counters of the sessions `keep` no longer knows.
    pub(crate) fn retain(&self, keep: impl Fn(&str) -> bool) {
        let sids: Vec<String> = self.sessions.locked().keys().cloned().collect();
        let gone: Vec<String> = sids.into_iter().filter(|s| !keep(s)).collect();
        let mut s = self.sessions.locked();
        for sid in gone {
            s.remove(&sid);
        }
    }
}

/// Who the response of the request in flight is billed to, set by the handler's access check.
#[derive(Default)]
struct Billing {
    session: Option<Arc<AtomicU64>>,
    /// A node reading its source from the front: not egress to a client.
    internal: bool,
}

tokio::task_local! {
    static BILLING: RefCell<Billing>;
}

/// Bills the response of the request in flight to `counter`, besides the engine total.
pub(super) fn bill(counter: Arc<AtomicU64>) {
    let _ = BILLING.try_with(|b| b.borrow_mut().session = Some(counter));
}

/// Leaves the response of the request in flight out of the engine total.
pub(super) fn skip() {
    let _ = BILLING.try_with(|b| b.borrow_mut().internal = true);
}

/// Wraps the response body so each chunk adds its length to the engine total and the session's.
pub(super) async fn layer(State(rt): State<Arc<Runtime>>, req: Request, next: Next) -> Response {
    if req.uri().path() == SPEEDTEST {
        return next.run(req).await;
    }
    let (res, billing) = BILLING
        .scope(RefCell::default(), async {
            let res = next.run(req).await;
            (res, BILLING.with(|b| b.take()))
        })
        .await;
    let (parts, body) = res.into_parts();
    Response::from_parts(
        parts,
        Body::new(Counted {
            inner: body,
            total: (!billing.internal).then(|| rt.egress.total.clone()),
            session: billing.session,
        }),
    )
}

struct Counted {
    inner: Body,
    total: Option<Arc<AtomicU64>>,
    session: Option<Arc<AtomicU64>>,
}

impl http_body::Body for Counted {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let frame = ready!(Pin::new(&mut self.inner).poll_frame(cx));
        if let Some(Ok(f)) = &frame
            && let Some(data) = f.data_ref()
        {
            let n = data.len() as u64;
            if let Some(t) = &self.total {
                t.fetch_add(n, Relaxed);
            }
            if let Some(s) = &self.session {
                s.fetch_add(n, Relaxed);
            }
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::BodyExt;

    fn counted(body: Body) -> (Counted, Arc<AtomicU64>, Arc<AtomicU64>) {
        let (total, session) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let c = Counted {
            inner: body,
            total: Some(total.clone()),
            session: Some(session.clone()),
        };
        (c, total, session)
    }

    #[tokio::test]
    async fn a_body_that_fails_counts_only_what_it_yielded() {
        let chunks = vec![
            Ok(Bytes::from_static(b"12345")),
            Err(std::io::Error::other("broken")),
        ];
        let (c, total, session) = counted(Body::from_stream(futures_util::stream::iter(chunks)));
        assert!(c.collect().await.is_err());
        assert_eq!((total.load(Relaxed), session.load(Relaxed)), (5, 5));
    }

    #[tokio::test]
    async fn a_body_dropped_midway_counts_the_frames_polled() {
        let chunks = (0..4).map(|_| Ok::<_, std::io::Error>(Bytes::from_static(b"abc")));
        let (mut c, total, session) =
            counted(Body::from_stream(futures_util::stream::iter(chunks)));
        c.frame().await.unwrap().unwrap();
        c.frame().await.unwrap().unwrap();
        drop(c);
        assert_eq!((total.load(Relaxed), session.load(Relaxed)), (6, 6));
    }

    #[tokio::test]
    async fn an_internal_response_leaves_the_total_alone() {
        let (mut c, total, session) = counted(Body::from("abcd"));
        c.total = None;
        c.collect().await.unwrap();
        assert_eq!((total.load(Relaxed), session.load(Relaxed)), (0, 4));
    }

    #[test]
    fn retain_drops_the_counters_of_unknown_sessions() {
        let e = Egress::default();
        e.session("a").fetch_add(7, Relaxed);
        e.session("b").fetch_add(9, Relaxed);
        e.retain(|sid| sid == "b");
        assert_eq!((e.served("a"), e.served("b")), (0.0, 9.0));
        // A new request of the dropped sid starts a fresh counter.
        e.session("a").fetch_add(1, Relaxed);
        assert_eq!(e.served("a"), 1.0);
    }

    /// `cargo test --release -p fliks-engine --lib egress_micro -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "benchmark"]
    async fn egress_micro() {
        const FRAMES: u32 = 10_000_000;
        let chunk = Bytes::from_static(&[0u8; 1024]);
        let body = move || {
            let chunk = chunk.clone();
            Body::new(http_body_util::StreamBody::new(futures_util::stream::iter(
                (0..FRAMES).map(move |_| Ok::<_, std::io::Error>(Frame::data(chunk.clone()))),
            )))
        };
        for round in 0..3 {
            let t = std::time::Instant::now();
            let mut b = body();
            while let Some(f) = b.frame().await {
                std::hint::black_box(f.unwrap());
            }
            let bare = t.elapsed();
            let (c, ..) = counted(body());
            let t = std::time::Instant::now();
            let mut c = c;
            while let Some(f) = c.frame().await {
                std::hint::black_box(f.unwrap());
            }
            let wrapped = t.elapsed();
            println!(
                "BENCH-MICRO round {round}: {:.1} ns/frame bare, {:.1} ns/frame with Counted (+{:.1} ns)",
                bare.as_nanos() as f64 / f64::from(FRAMES),
                wrapped.as_nanos() as f64 / f64::from(FRAMES),
                (wrapped.as_nanos() as f64 - bare.as_nanos() as f64) / f64::from(FRAMES),
            );
        }
    }
}
