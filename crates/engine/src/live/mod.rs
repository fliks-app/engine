//! Live TV sessions: one upstream per key shared by its viewers, ffmpeg's sliding-window HLS or a
//! raw tee, failover, stall watchdog, idle teardown. Spec: `docs/spec/live.md`; tags relative to
//! `backend/src/modules/livetv/` (`svc` = `services/livetv-session.service.ts`).

mod feed;
mod open;
mod proxy;
mod record;
mod supervise;
mod upstream;
mod vet;

pub use self::feed::Tap;
pub use self::open::open;
pub use self::record::{
    __path_close_pipes_handler, __path_delete_recording, __path_list_recordings,
    __path_start_recording, __path_update_recording, close_pipes_handler, delete_recording,
    list_recordings, start_recording, update_recording,
};
pub use self::supervise::shutdown;

use self::feed::{Feed, Feeds, Input, Sink, VIEWER_HEADROOM};
use self::open::{has_video, probe, vetted_proxy};
use self::proxy::VetProxy;
use self::supervise::{supervise, teardown, teardown_all, unregister};
use self::upstream::{Client, attempt, feed_to, https, packaged, recover, stop_transport};
use crate::AppState;
use crate::cache::Cache;
use crate::lock::Locked;
use crate::proc::Ffmpeg;
use crate::runtime::{Runtime, now_ms};
use crate::slots::PlaybackSlot;
use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use fliks_engine_core::api::{
    EngineEvent, LiveError, LiveMode, LivePipe, LiveProbe, LiveSnapshot, OpenLiveRequest,
    OpenLiveResponse,
};
use fliks_engine_core::live::{Failover, Timeline};
use hyper_util::client::legacy::Client as LegacyClient;
use hyper_util::rt::TokioExecutor;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::watch;
use tokio::time::Instant;

const TICK: Duration = Duration::from_millis(200);
/// [ts:svc:138-141,148,169]
const FIRST_SEGMENT_TIMEOUT: Duration = Duration::from_secs(20);
const FIRST_SEGMENT_POLL: Duration = Duration::from_millis(300);
const STALL_TIMEOUT: Duration = Duration::from_secs(15);
const STALL_CHECK_EVERY: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const DIRECT_SNIFF: Duration = Duration::from_secs(4);
/// An upstream's playlist is read up to this size.
const PLAYLIST_MAX_BYTES: usize = 1 << 20;
/// axios' `timeout` and `maxRedirects`. [ts:livetv-http.ts:109-111]
const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REDIRECTS: usize = 5;
const STARTUP_ERROR: &str = "no segment produced within the startup window";
/// ffmpeg also reads `file:`, `concat:`, `subfile:`...: never from a channel URL.
const SCHEMES: [&str; 11] = [
    "http://", "https://", "rtmp://", "rtmps://", "rtmpt://", "rtmpe://", "rtsp://", "rtsps://",
    "rtp://", "udp://", "srt://",
];

/// Why an open failed.
#[derive(Debug, Clone, PartialEq)]
pub enum OpenError {
    NoConfig,
    Detecting,
    BadRequest(String),
    AtCapacity,
    Unavailable,
    /// The channel needs a video conversion and the server has it off.
    ConversionOff,
    /// Every direct attempt met a manifest: the open retries packaged.
    NotStreamable,
}

type Outcome = Option<Result<(), OpenError>>;

pub struct Live {
    reg: Mutex<Reg>,
    /// Key -> the in-flight start, so concurrent opens share one attempt and its outcome.
    opening: Mutex<HashMap<String, watch::Receiver<Outcome>>>,
    seq: AtomicU64,
    client: Client,
    /// Its resolver refuses internal addresses; used for `vetted` upstreams.
    vetted_client: Client,
    feeds: Arc<Feeds>,
    /// By the host's recording id, ended ones included until their `DELETE`.
    recordings: Mutex<BTreeMap<String, Arc<record::Recording>>>,
    /// Started with the first vetted ffmpeg/ffprobe input.
    proxy: tokio::sync::OnceCell<VetProxy>,
}

impl Live {
    fn client_for(&self, vetted: bool) -> &Client {
        if vetted {
            &self.vetted_client
        } else {
            &self.client
        }
    }

    /// The proxy a vetted ffmpeg/ffprobe input fetches through.
    async fn vet_proxy(&self) -> Result<&str, String> {
        self.proxy
            .get_or_try_init(|| VetProxy::start(vet::is_internal))
            .await
            .map(VetProxy::url)
            .map_err(|e| format!("vetting proxy: {e}"))
    }
}

impl Default for Live {
    fn default() -> Self {
        Self {
            reg: Default::default(),
            opening: Default::default(),
            seq: AtomicU64::new(0),
            client: LegacyClient::builder(TokioExecutor::new()).build(https(false)),
            vetted_client: LegacyClient::builder(TokioExecutor::new()).build(https(true)),
            feeds: Default::default(),
            recordings: Default::default(),
            proxy: Default::default(),
        }
    }
}

#[derive(Default)]
struct Reg {
    pipes: HashMap<String, Arc<Pipe>>,
    /// Viewer sid -> its pipe's key.
    viewers: HashMap<String, String>,
}

struct Viewer {
    owner: Option<String>,
    tags: BTreeMap<String, String>,
    opened_at_ms: i64,
    last_seen_ms: i64,
    /// Body bytes the data plane sent for this viewer.
    bytes_served: Arc<AtomicU64>,
}

/// One upstream connection and what it feeds.
pub struct Pipe {
    key: String,
    channel_id: String,
    capacity_token: String,
    upstreams: Vec<fliks_engine_core::api::LiveUpstream>,
    /// Request positions in priority order; `Failover` walks positions of this list.
    order: Vec<usize>,
    /// `None` for direct (nothing on disk).
    dir: Option<PathBuf>,
    segment_seconds: f64,
    window_minutes: f64,
    use_ts: bool,
    bitrate: Option<f64>,
    max_converted_height: Option<u32>,
    probe_seconds: f64,
    m: Mutex<PipeMut>,
}

struct PipeMut {
    mode: LiveMode,
    /// Per request position.
    probes: Vec<Option<LiveProbe>>,
    /// Per request position: a run on it failed to open its input, the next attempt probes again.
    stale_probes: Vec<bool>,
    /// Per request position: the URL its probe was taken on (the host's: the upstream's own).
    probe_urls: Vec<String>,
    failover: Failover,
    /// The position `failover` gave last.
    current: usize,
    proc: Option<Arc<Ffmpeg>>,
    slot: Option<PlaybackSlot>,
    /// The GPU its transcodes stay on while it qualifies.
    device: Option<String>,
    /// A GPU decode failed: its transcodes decode on the CPU.
    cpu_decode: bool,
    /// Packaged runs spawned so far: the ordinal of the next one.
    runs: u32,
    /// The shared connection this pipe holds open, if it reads one.
    feed: Option<Arc<Feed>>,
    /// The feed's id and `cuts` when the last run was spawned.
    run_on: Option<(String, u32)>,
    /// The id of the connection feeding the pipe: the feed's, or its own run's.
    connection: Option<String>,
    /// Upstreams whose feed this pipe has held: theirs for its life, at capacity or not.
    joined: HashSet<usize>,
    /// Upstreams the open in progress already saw answer a playlist.
    playlists: HashSet<usize>,
    /// A direct viewer's queue, moved from feed to feed by the failover.
    tees: Vec<(String, Arc<Sink>)>,
    /// The codec of the running fMP4 init (remux).
    active_codec: Option<String>,
    /// The mtime of an `index.m3u8` a previous process left: a playlist still at that mtime is
    /// neither appended to nor counted.
    foreign_playlist: Option<SystemTime>,
    last_segment_at: Instant,
    /// The playlist's mtime as last seen: ffmpeg rewrites it at each segment, whatever its number.
    last_playlist: Option<SystemTime>,
    /// Counted at each playlist change, before the window drops a segment.
    timeline: Timeline,
    /// Each fMP4 run's first media sequence and init, ascending: served as one map per run.
    inits: Vec<(u64, String)>,
    viewers: HashMap<String, Viewer>,
    idle_since: Option<Instant>,
    last_error: Option<String>,
    not_streamable: bool,
    ended: bool,
}

impl PipeMut {
    /// The connection the last run read was cut.
    fn run_cut(&self) -> bool {
        let read = self.run_on.as_ref();
        let feed = self.feed.as_ref();
        matches!((read, feed), (Some((id, n)), Some(f)) if id == f.connection() && *n != f.cuts())
    }
}

impl Pipe {
    fn upstream_index(&self, m: &PipeMut) -> usize {
        self.order[m.current]
    }

    fn snapshot(&self, sid: &str, m: &PipeMut) -> Option<LiveSnapshot> {
        let v = m.viewers.get(sid)?;
        let probe = m.probes[self.upstream_index(m)].clone().unwrap_or_default();
        Some(LiveSnapshot {
            session_id: sid.into(),
            channel_id: self.channel_id.clone(),
            owner_id: v.owner.clone(),
            tags: v.tags.clone(),
            mode: m.mode,
            capacity_token: self.capacity_token.clone(),
            upstream: self.upstream_index(m) as u32,
            upstream_url: self.upstreams[self.upstream_index(m)].url.clone(),
            upstream_priority: self.upstreams[self.upstream_index(m)].priority,
            opened_at_ms: v.opened_at_ms as f64,
            last_seen_ms: v.last_seen_ms as f64,
            video_codec: m.active_codec.clone().or(probe.video_codec),
            audio_codec: probe.audio_codec,
            container: if self.dir.is_none() || self.use_ts {
                "mpegts"
            } else {
                "fmp4"
            }
            .into(),
            viewers_on_upstream: m.viewers.len() as u32,
            restarts: m.failover.restarts,
            connection: m.connection.clone(),
            bytes_served: v.bytes_served.load(Ordering::Relaxed) as f64,
        })
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    pub fn inits(&self) -> Vec<(u64, String)> {
        self.m.locked().inits.clone()
    }

    pub fn owner_of(&self, sid: &str) -> Option<Option<String>> {
        self.m.locked().viewers.get(sid).map(|v| v.owner.clone())
    }

    /// The counter of the body bytes sent to a viewer.
    pub fn bytes_served(&self, sid: &str) -> Option<Arc<AtomicU64>> {
        self.m
            .locked()
            .viewers
            .get(sid)
            .map(|v| v.bytes_served.clone())
    }

    /// A viewer's stream of the shared upstream (`direct.ts`) and its content type.
    pub fn attach(&self, sid: &str) -> (Tap, String) {
        let (sink, tap) = Sink::new(VIEWER_HEADROOM, false);
        let mut m = self.m.locked();
        if let Some(f) = &m.feed {
            f.subscribe(&sink, true);
        }
        m.tees.push((sid.into(), sink));
        let ct = m
            .feed
            .as_ref()
            .map_or_else(|| "video/mp2t".into(), |f| f.content_type());
        (tap, ct)
    }
}

impl PipeMut {
    /// Closes the streams of the viewers `gone` names.
    fn close_tees(&mut self, gone: impl Fn(&str) -> bool) {
        self.tees.retain(|(sid, sink)| {
            let close = gone(sid);
            if close {
                sink.close();
            }
            !close
        });
    }
}

/// The mtime of `dir`'s `index.m3u8`, `None` without one.
fn playlist_mtime(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir.join("index.m3u8"))
        .and_then(|f| f.modified())
        .ok()
}

/// Counts what `dir`'s playlist lists into `m.timeline`, unless a previous process wrote it.
fn count_playlist(dir: &Path, m: &Mutex<PipeMut>) {
    let written = playlist_mtime(dir);
    if written.is_none() || written == m.locked().foreign_playlist {
        return;
    }
    if let Ok(list) = std::fs::read_to_string(dir.join("index.m3u8")) {
        m.locked().timeline.read(&list);
    }
}

/// `<cache root>/live`, wiped at boot.
pub fn root(cache: &Cache) -> PathBuf {
    cache.root.join("live")
}

impl Live {
    fn pipe_of(&self, sid: &str) -> Option<Arc<Pipe>> {
        let reg = self.reg.locked();
        reg.pipes.get(reg.viewers.get(sid)?).cloned()
    }

    /// The viewer's pipe, without keeping the viewer alive (see `touch`).
    pub fn lookup(&self, sid: &str) -> Option<Arc<Pipe>> {
        let pipe = self.pipe_of(sid)?;
        let known = pipe.m.locked().viewers.contains_key(sid);
        known.then_some(pipe)
    }

    /// A served data-plane request keeps the viewer. [ts:svc:590-601]
    pub fn touch(&self, pipe: &Pipe, sid: &str) {
        if let Some(v) = pipe.m.locked().viewers.get_mut(sid) {
            v.last_seen_ms = now_ms();
        }
    }

    /// The viewer leaves (its direct streams close); false for a sid this registry never had.
    /// [ts:svc:549-559]
    pub fn leave(&self, rt: &Runtime, sid: &str, reason: &str) -> bool {
        let Some(pipe) = self.pipe_of(sid) else {
            return false;
        };
        self.reg.locked().viewers.remove(sid);
        {
            let mut m = pipe.m.locked();
            m.viewers.remove(sid);
            m.close_tees(|s| s == sid);
        }
        rt.events.emit(EngineEvent::SessionEnded {
            session_id: sid.into(),
            reason: reason.into(),
        });
        true
    }

    /// Every viewer of `owner` leaves.
    pub fn revoke(&self, rt: &Runtime, owner: &str) -> u32 {
        let sids: Vec<String> = self
            .list(Some(owner))
            .into_iter()
            .map(|s| s.session_id)
            .collect();
        sids.iter().filter(|s| self.leave(rt, s, "revoked")).count() as u32
    }

    pub fn list(&self, owner: Option<&str>) -> Vec<LiveSnapshot> {
        let pipes: Vec<Arc<Pipe>> = self.reg.locked().pipes.values().cloned().collect();
        let mut out: Vec<LiveSnapshot> = pipes
            .iter()
            .flat_map(|p| {
                let m = p.m.locked();
                m.viewers
                    .keys()
                    .filter_map(|sid| p.snapshot(sid, &m))
                    .collect::<Vec<_>>()
            })
            .filter(|s| owner.is_none_or(|o| s.owner_id.as_deref() == Some(o)))
            .collect();
        out.sort_by(|a, b| a.opened_at_ms.total_cmp(&b.opened_at_ms));
        out
    }

    /// Every pipe, idle ones included.
    pub fn pipes(&self) -> Vec<LivePipe> {
        let pipes: Vec<Arc<Pipe>> = self.reg.locked().pipes.values().cloned().collect();
        let mut out: Vec<LivePipe> = pipes
            .iter()
            .map(|p| {
                let m = p.m.locked();
                let upstream = p.upstream_index(&m);
                LivePipe {
                    channel_id: p.channel_id.clone(),
                    capacity_token: p.capacity_token.clone(),
                    connection: m.connection.clone(),
                    mode: m.mode,
                    upstream: upstream as u32,
                    upstream_url: p.upstreams[upstream].url.clone(),
                    upstream_priority: p.upstreams[upstream].priority,
                    viewers: m.viewers.len() as u32,
                }
            })
            .collect();
        out.sort_by(|a, b| {
            (&a.channel_id, &a.capacity_token).cmp(&(&b.channel_id, &b.capacity_token))
        });
        out
    }

    /// What the playlists of `sid`'s session have listed so far.
    pub fn timeline(&self, sid: &str) -> Option<Timeline> {
        Some(self.pipe_of(sid)?.m.locked().timeline)
    }

    pub fn snapshot(&self, sid: &str) -> Option<LiveSnapshot> {
        let p = self.pipe_of(sid)?;
        let m = p.m.locked();
        p.snapshot(sid, &m)
    }
}

type S = State<Arc<AppState>>;

fn refused(status: StatusCode, code: &str) -> Response {
    (status, Json(LiveError { code: code.into() })).into_response()
}

#[utoipa::path(post, path = "/v1/live", operation_id = "open_live", request_body = OpenLiveRequest, responses(
    (status = 200, body = OpenLiveResponse, description = "the opened live session"),
    (status = 400, description = "an invalid request"),
    (status = 409, body = LiveError, description = "`live_at_capacity`: a new upstream is needed and `atCapacity` is set; `live_conversion_off`: the channel needs a video conversion and the server has it off"),
    (status = 503, body = LiveError, description = "`live_unavailable`: every upstream failed; or, without a body, no config set yet or hardware detection has not finished (Retry-After: 1)")))]
pub async fn open_handler(State(s): S, Json(req): Json<OpenLiveRequest>) -> Response {
    match open(&s.rt, req).await {
        Ok(r) => Json(r).into_response(),
        Err(OpenError::NoConfig | OpenError::Detecting) => crate::not_ready().into_response(),
        Err(OpenError::BadRequest(m)) => (StatusCode::BAD_REQUEST, m).into_response(),
        Err(OpenError::AtCapacity) => refused(StatusCode::CONFLICT, "live_at_capacity"),
        Err(OpenError::ConversionOff) => refused(StatusCode::CONFLICT, "live_conversion_off"),
        Err(OpenError::Unavailable | OpenError::NotStreamable) => {
            refused(StatusCode::SERVICE_UNAVAILABLE, "live_unavailable")
        }
    }
}

#[utoipa::path(get, path = "/v1/live/pipes", operation_id = "list_live_pipes",
    responses((status = 200, body = Vec<LivePipe>, description = "live pipes, idle ones included")))]
pub async fn pipes_handler(State(s): S) -> Json<Vec<LivePipe>> {
    Json(s.rt.live.pipes())
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
pub struct ListQuery {
    owner_id: Option<String>,
}

#[utoipa::path(get, path = "/v1/live", operation_id = "list_live", params(ListQuery),
    responses((status = 200, body = Vec<LiveSnapshot>, description = "live sessions")))]
pub async fn list_handler(State(s): S, Query(q): Query<ListQuery>) -> Json<Vec<LiveSnapshot>> {
    Json(s.rt.live.list(q.owner_id.as_deref()))
}

#[utoipa::path(get, path = "/v1/live/{sid}", operation_id = "get_live", responses(
    (status = 200, body = LiveSnapshot, description = "the live session"), (status = 404, description = "unknown or ended viewer")))]
pub async fn get_handler(State(s): S, UrlPath(sid): UrlPath<String>) -> Response {
    match s.rt.live.snapshot(&sid) {
        Some(snap) => Json(snap).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
