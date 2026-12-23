//! One upstream connection per (URL, headers, vetted), read by every consumer: direct viewers
//! through a `Sink`, ffmpeg and ffprobe over a loopback listener. Spec: `docs/spec/live.md`.

use super::upstream::{Client, causes, content_type, http_get};
use super::{DIRECT_CONNECT_TIMEOUT, DIRECT_SNIFF};
use crate::lock::Locked;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path as UrlPath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use fliks_engine_core::api::LiveUpstream;
use fliks_engine_core::live as core_live;
use http_body_util::BodyExt;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{OnceCell, mpsc, watch};
use tokio::task::AbortHandle;
use tokio::time::{Instant, timeout, timeout_at};

/// The last bytes a joining reader is handed.
const BACKLOG_BYTES: usize = 4 << 20;
/// What a direct viewer may lag behind, past the backlog it was handed.
pub(super) const VIEWER_HEADROOM: usize = 4 << 20;
/// The same for ffmpeg: 32 MiB with a full backlog.
const FFMPEG_HEADROOM: usize = (32 << 20) - BACKLOG_BYTES;
/// A feed without a byte for this long is over.
const SILENCE: Duration = Duration::from_secs(15);
/// From this gap on the stall watchdog waits for the feed.
const GAP: Duration = Duration::from_secs(2);
const MAX_DELAY: Duration = Duration::from_secs(5);
/// Enough to tell a playlist or a container header from a stream.
const SNIFF_BYTES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    url: String,
    headers: BTreeMap<String, String>,
    vetted: bool,
}

impl Key {
    fn of(u: &LiveUpstream) -> Self {
        Self {
            url: u.url.clone(),
            headers: u.headers.clone(),
            vetted: u.vetted,
        }
    }
}

/// What the upstream turned out to be.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Verdict {
    /// Answered, no byte yet.
    Pending,
    /// Bytes to tee; `shareable` unless it is a file, or its header only comes first.
    Stream {
        shareable: bool,
    },
    Playlist,
    /// The first GET failed; `ffmpeg` may still open it with an input of its own.
    Refused {
        error: String,
        ffmpeg: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
enum Stage {
    Connecting,
    Answered,
    Done(Verdict),
}

/// One reader's queue, bounded in bytes: past its cap it is closed, never the feed.
pub(super) struct Sink {
    tx: Mutex<Option<mpsc::UnboundedSender<Bytes>>>,
    queued: Arc<AtomicUsize>,
    cap: AtomicUsize,
}

/// The reading end of a `Sink`.
pub struct Tap {
    rx: mpsc::UnboundedReceiver<Bytes>,
    queued: Arc<AtomicUsize>,
}

impl Tap {
    pub async fn recv(&mut self) -> Option<Bytes> {
        let chunk = self.rx.recv().await?;
        self.queued.fetch_sub(chunk.len(), Ordering::Relaxed);
        Some(chunk)
    }
}

impl Sink {
    pub(super) fn new(headroom: usize) -> (Arc<Self>, Tap) {
        let (tx, rx) = mpsc::unbounded_channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let sink = Self {
            tx: Mutex::new(Some(tx)),
            queued: queued.clone(),
            cap: AtomicUsize::new(headroom),
        };
        (Arc::new(sink), Tap { rx, queued })
    }

    /// False once the reader is gone or too far behind.
    fn push(&self, chunk: Bytes) -> bool {
        let len = chunk.len();
        let mut tx = self.tx.locked();
        let fits =
            self.queued.fetch_add(len, Ordering::Relaxed) + len <= self.cap.load(Ordering::Relaxed);
        let sent = fits && tx.as_ref().is_some_and(|t| t.send(chunk).is_ok());
        if !sent {
            *tx = None;
        }
        sent
    }

    pub(super) fn close(&self) {
        *self.tx.locked() = None;
    }

    pub(super) fn is_open(&self) -> bool {
        self.tx.locked().as_ref().is_some_and(|t| !t.is_closed())
    }
}

struct Mux {
    backlog: VecDeque<Bytes>,
    backlog_len: usize,
    /// The backlog no longer starts where the stream did.
    truncated: bool,
    readers: Vec<Arc<Sink>>,
    content_type: String,
    last_byte: Instant,
    resumed_at: Instant,
    over: Option<String>,
}

struct Shared {
    connection: String,
    /// The loopback path, apart from `connection`, which the API shows.
    secret: String,
    stage: watch::Sender<Stage>,
    m: Mutex<Mux>,
}

impl Shared {
    fn new() -> Arc<Self> {
        let now = Instant::now();
        Arc::new(Self {
            connection: crate::random_hex(8),
            secret: crate::random_hex(16),
            stage: watch::Sender::new(Stage::Connecting),
            m: Mutex::new(Mux {
                backlog: VecDeque::new(),
                backlog_len: 0,
                truncated: false,
                readers: vec![],
                content_type: "video/mp2t".into(),
                last_byte: now,
                resumed_at: now,
                over: None,
            }),
        })
    }

    fn push(&self, chunk: Bytes) {
        let mut m = self.m.locked();
        let now = Instant::now();
        if now - m.last_byte > GAP {
            m.resumed_at = now;
        }
        m.last_byte = now;
        m.readers.retain(|r| r.push(chunk.clone()));
        m.backlog_len += chunk.len();
        m.backlog.push_back(chunk);
        while m.backlog_len > BACKLOG_BYTES {
            let Some(old) = m.backlog.pop_front() else {
                break;
            };
            m.backlog_len -= old.len();
            m.truncated = true;
        }
    }

    fn verdict(&self, v: Verdict) {
        self.stage.send_replace(Stage::Done(v));
    }

    /// Readers get the end of their stream.
    fn end(&self, why: &str) {
        let mut m = self.m.locked();
        m.over = Some(why.into());
        m.readers.clear();
    }

    fn refuse(&self, error: String, ffmpeg: bool) {
        self.end(&error);
        self.verdict(Verdict::Refused { error, ffmpeg });
    }
}

/// Held by whoever needs the connection open (an open in progress, a pipe): it closes with the
/// last holder, not the last reader.
pub(super) struct Feed {
    key: Key,
    shared: Arc<Shared>,
    task: AbortHandle,
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Feed {
    fn start(client: Client, u: &LiveUpstream) -> Arc<Self> {
        let shared = Shared::new();
        let task = tokio::spawn(run(client, u.clone(), shared.clone())).abort_handle();
        Arc::new(Self {
            key: Key::of(u),
            shared,
            task,
        })
    }

    pub(super) fn connection(&self) -> &str {
        &self.shared.connection
    }

    pub(super) fn content_type(&self) -> String {
        self.shared.m.locked().content_type.clone()
    }

    /// Why it ended.
    pub(super) fn over(&self) -> Option<String> {
        self.shared.m.locked().over.clone()
    }

    /// Whether it is still the connection to `u`.
    pub(super) fn serves(&self, u: &LiveUpstream) -> bool {
        self.key == Key::of(u) && self.over().is_none()
    }

    fn shareable(&self) -> bool {
        matches!(
            *self.shared.stage.borrow(),
            Stage::Done(Verdict::Stream { shareable: true })
        )
    }

    /// The time the stall window may count from: now while the feed itself is silent.
    pub(super) fn stall_floor(&self) -> Instant {
        let m = self.shared.m.locked();
        if m.last_byte.elapsed() > GAP {
            Instant::now()
        } else {
            m.resumed_at
        }
    }

    /// Feeds `sink` from here on; with `replay`, the backlog first.
    pub(super) fn subscribe(&self, sink: &Arc<Sink>, replay: bool) {
        let shareable = self.shareable();
        let mut m = self.shared.m.locked();
        if m.over.is_some() {
            return;
        }
        if replay && (shareable || !m.truncated) {
            sink.cap.fetch_add(m.backlog_len, Ordering::Relaxed);
            for c in &m.backlog {
                sink.push(c.clone());
            }
        }
        m.readers.push(sink.clone());
    }

    pub(super) fn unsubscribe(&self, sinks: &[Arc<Sink>]) {
        let mut m = self.shared.m.locked();
        m.readers
            .retain(|r| !sinks.iter().any(|s| Arc::ptr_eq(r, s)));
    }

    /// Waits for what the upstream is; `patience` caps the wait for the first bytes.
    pub(super) async fn verdict(&self, patience: Option<Duration>) -> Verdict {
        let mut rx = self.shared.stage.subscribe();
        let _ = rx.wait_for(|s| *s != Stage::Connecting).await;
        let done = rx.wait_for(|s| matches!(s, Stage::Done(_)));
        match patience {
            Some(p) => drop(timeout(p, done).await),
            None => drop(done.await),
        }
        match &*rx.borrow() {
            Stage::Done(v) => v.clone(),
            _ => Verdict::Pending,
        }
    }
}

/// A container whose header a late reader would miss.
fn needs_header(head: &[u8]) -> bool {
    const MAGIC: [&[u8]; 5] = [
        b"FLV",
        b"OggS",
        b"RIFF",
        &[0x1a, 0x45, 0xdf, 0xa3],
        &[0x30, 0x26, 0xb2, 0x75],
    ];
    MAGIC.iter().any(|m| head.starts_with(m)) || head.get(4..8) == Some(b"ftyp")
}

/// The connection's life: the first answer says what it is, then a cut is reconnected to the
/// same URL until `SILENCE` passes without a byte.
async fn run(client: Client, u: LiveUpstream, shared: Arc<Shared>) {
    let answer = match timeout(DIRECT_CONNECT_TIMEOUT, http_get(&client, &u)).await {
        Ok(Ok(a)) => a,
        Ok(Err(e)) => return shared.refuse(e.error, e.ffmpeg),
        Err(_) => return shared.refuse("timeout of 30000ms exceeded".into(), false),
    };
    let kind = content_type(&answer.res);
    if core_live::is_manifest_content_type(&kind) {
        return shared.verdict(Verdict::Playlist);
    }
    // A sized answer is a file: read at full speed here, it would overrun a reader.
    let sized = answer.res.headers().contains_key(header::CONTENT_LENGTH);
    let stream = |head: &[u8]| Verdict::Stream {
        shareable: !sized && !needs_header(head),
    };
    {
        let mut m = shared.m.locked();
        m.content_type = kind;
        m.last_byte = Instant::now();
    }
    shared.stage.send_replace(Stage::Answered);
    let mut body = answer.res.into_body();
    // The first bytes, until they tell what this is.
    let mut head = Some(Vec::new());
    let mut delay = Duration::ZERO;
    loop {
        let since = Instant::now();
        let mut received = false;
        let cut = loop {
            let deadline = shared.m.locked().last_byte + SILENCE;
            let chunk = match timeout_at(deadline, body.frame()).await {
                Ok(Some(Ok(f))) => match f.into_data() {
                    Ok(d) if !d.is_empty() => d,
                    _ => continue,
                },
                Ok(Some(Err(e))) => break Some(Err(causes(&e))),
                Ok(None) => break Some(Ok(())),
                Err(_) => break None,
            };
            received = true;
            if let Some(h) = &mut head {
                h.extend_from_slice(&chunk[..chunk.len().min(SNIFF_BYTES)]);
                if core_live::is_manifest_payload(h) {
                    return shared.verdict(Verdict::Playlist);
                }
            }
            shared.push(chunk);
            if let Some(h) = head.take_if(|h| h.len() >= SNIFF_BYTES) {
                shared.verdict(stream(&h));
            }
        };
        if let Some(h) = head.take() {
            if h.is_empty() {
                return match cut {
                    // A malformed answer: ffmpeg may read what hyper would not.
                    Some(Err(e)) => shared.refuse(e, true),
                    Some(Ok(())) => shared.refuse("upstream closed before any data".into(), false),
                    None => shared.refuse("no data for 15 s".into(), false),
                };
            }
            shared.verdict(stream(&h));
        }
        if cut.is_none() {
            return shared.end("no data for 15 s");
        }
        // Grows while the provider cuts at once, starts over after a connection that lasted.
        if received && since.elapsed() >= MAX_DELAY {
            delay = Duration::ZERO;
        }
        let deadline = shared.m.locked().last_byte + SILENCE;
        body = loop {
            if Instant::now() + delay >= deadline {
                return shared.end("upstream closed");
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).clamp(Duration::from_secs(1), MAX_DELAY);
            match timeout_at(deadline, http_get(&client, &u)).await {
                Ok(Ok(a)) if !core_live::is_manifest_content_type(&content_type(&a.res)) => {
                    break a.res.into_body();
                }
                Ok(_) => {}
                Err(_) => return shared.end("upstream closed"),
            }
        };
    }
}

/// The running feeds and the loopback listener that serves them.
#[derive(Default)]
pub(super) struct Feeds {
    map: Mutex<HashMap<Key, Weak<Feed>>>,
    addr: OnceCell<SocketAddr>,
}

/// The feed of `key` in `map` a new reader may still be handed.
fn running(map: &HashMap<Key, Weak<Feed>>, key: &Key) -> Option<Arc<Feed>> {
    let feed = map.get(key)?.upgrade()?;
    let gone = matches!(
        *feed.shared.stage.borrow(),
        Stage::Done(Verdict::Playlist | Verdict::Refused { .. })
    );
    (!gone && feed.over().is_none()).then_some(feed)
}

impl Feeds {
    /// Whether `u` already has a connection a new reader may join.
    pub(super) fn feeding(&self, u: &LiveUpstream) -> bool {
        running(&self.map.locked(), &Key::of(u)).is_some_and(|f| f.shareable())
    }

    /// The running feed of `u`, or a new connection (`true`).
    fn acquire(&self, client: &Client, u: &LiveUpstream) -> (Arc<Feed>, bool) {
        let key = Key::of(u);
        let mut map = self.map.locked();
        if let Some(f) = running(&map, &key) {
            return (f, false);
        }
        let feed = Feed::start(client.clone(), u);
        map.retain(|_, f| f.strong_count() > 0);
        map.insert(key, Arc::downgrade(&feed));
        (feed, true)
    }

    /// The feed a direct pipe tees, with what it is: the running one when a late reader can join
    /// it, else a connection of its own.
    pub(super) async fn direct(&self, client: &Client, u: &LiveUpstream) -> (Arc<Feed>, Verdict) {
        let (mut feed, mine) = self.acquire(client, u);
        if !mine {
            match feed.verdict(None).await {
                Verdict::Stream { shareable: false } => feed = Feed::start(client.clone(), u),
                v => return (feed, v),
            }
        }
        let v = feed.verdict(Some(DIRECT_SNIFF)).await;
        (feed, v)
    }

    /// The feed ffmpeg and ffprobe read `u` from, `None` when they open it themselves.
    /// `Err`: the upstream itself refused.
    pub(super) async fn input(
        self: &Arc<Self>,
        client: &Client,
        u: &LiveUpstream,
    ) -> Result<Option<Arc<Feed>>, String> {
        let lower = u.url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return Ok(None);
        }
        // ponytail: ffmpeg honours `http_proxy`, the engine's client does not, so no feed then.
        if !u.vetted && std::env::var_os("http_proxy").is_some_and(|p| !p.is_empty()) {
            return Ok(None);
        }
        if let Err(e) = self.listen().await {
            tracing::warn!("live loopback: {e}");
            return Ok(None);
        }
        let (feed, _) = self.acquire(client, u);
        match feed.verdict(None).await {
            Verdict::Stream { shareable: true } => Ok(Some(feed)),
            Verdict::Refused {
                error,
                ffmpeg: false,
            } => Err(error),
            _ => Ok(None),
        }
    }

    async fn listen(self: &Arc<Self>) -> std::io::Result<()> {
        self.addr
            .get_or_try_init(|| async {
                let l = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
                let addr = l.local_addr()?;
                let app = Router::new()
                    .route("/{secret}", get(replayed))
                    .route("/{secret}/now", get(from_now))
                    .with_state(self.clone());
                tokio::spawn(async move { axum::serve(l, app).await });
                Ok(addr)
            })
            .await
            .map(|_| ())
    }

    /// The loopback URL of `feed`; `replay` hands the reader the backlog first.
    pub(super) fn url(&self, feed: &Feed, replay: bool) -> String {
        let addr = self.addr.get().expect("listening since `input`");
        let from = if replay { "" } else { "/now" };
        format!("http://{addr}/{}{from}", feed.shared.secret)
    }

    fn serve(&self, secret: &str, replay: bool) -> Response {
        let feeds: Vec<_> = self
            .map
            .locked()
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        let Some(feed) = feeds.iter().find(|f| f.shared.secret == secret) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let (sink, tap) = Sink::new(FFMPEG_HEADROOM);
        feed.subscribe(&sink, replay);
        let stream = futures_util::stream::unfold(tap, |mut tap| async move {
            tap.recv().await.map(|c| (Ok::<_, std::io::Error>(c), tap))
        });
        (
            [(header::CONTENT_TYPE, feed.content_type())],
            Body::from_stream(stream),
        )
            .into_response()
    }
}

async fn replayed(State(feeds): State<Arc<Feeds>>, UrlPath(secret): UrlPath<String>) -> Response {
    feeds.serve(&secret, true)
}

async fn from_now(State(feeds): State<Arc<Feeds>>, UrlPath(secret): UrlPath<String>) -> Response {
    feeds.serve(&secret, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_slow_reader_is_dropped_alone() {
        let shared = Shared::new();
        let (slow, mut slow_tap) = Sink::new(3 << 20);
        let (fast, mut fast_tap) = Sink::new(3 << 20);
        shared.m.locked().readers.extend([slow, fast]);
        for _ in 0..8 {
            shared.push(Bytes::from(vec![0; 1 << 20]));
            assert_eq!(fast_tap.recv().await.unwrap().len(), 1 << 20);
        }
        let mut got = 0;
        while slow_tap.recv().await.is_some() {
            got += 1;
        }
        assert_eq!(got, 3, "what fit its cap, then the end");
        assert_eq!(shared.m.locked().readers.len(), 1);
        assert_eq!(shared.m.locked().backlog_len, BACKLOG_BYTES);
    }

    #[test]
    fn containers_a_late_reader_cannot_join() {
        assert!(needs_header(b"FLV\x01\x05"));
        assert!(needs_header(b"\0\0\0\x20ftypisom"));
        assert!(needs_header(&[0x1a, 0x45, 0xdf, 0xa3, 1]));
        assert!(!needs_header(b"\x47\x40\x11\x10rest of a TS packet"));
    }
}
