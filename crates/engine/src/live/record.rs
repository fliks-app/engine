//! A recording: a pipe with `part-NNN.ts` files instead of a playlist, on the same feeds and
//! failover, with no viewer and no end but its own. Spec: `docs/spec/live.md` section 7.

use super::open::{validate_upstreams, vetted_proxy};
use super::upstream::{Read, pick, spawn_reading};
use super::{FIRST_SEGMENT_TIMEOUT, Feed, Input, OpenError, STALL_TIMEOUT, STARTUP_ERROR, TICK};
use super::{refused, teardown_all};
use crate::AppState;
use crate::cache::valid_owner;
use crate::lock::Locked;
use crate::proc::Ffmpeg;
use crate::runtime::{Runtime, now_ms};
use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use fliks_engine_core::api::{
    EngineEvent, LiveUpstream, RecordingSnapshot, RecordingState, StartRecordingRequest,
    UpdateRecordingRequest,
};
use fliks_engine_core::args::{self, RecordArgs};
use fliks_engine_core::hls::HlsPick;
use fliks_engine_core::live::{self as core_live, Failover};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// The wait once every upstream failed, doubled up to the maximum.
const RETRY_FIRST: Duration = Duration::from_secs(10);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// A run that lasted this long proved its upstream.
const LASTED: Duration = Duration::from_secs(60);
const DISK_EVERY: Duration = Duration::from_secs(60);

pub(super) struct Recording {
    id: String,
    channel_id: String,
    capacity_token: String,
    tags: BTreeMap<String, String>,
    dir: PathBuf,
    m: Mutex<Rec>,
}

struct Rec {
    upstreams: Vec<LiveUpstream>,
    /// Positions in priority order; `failover` walks positions of this list.
    order: Vec<usize>,
    failover: Failover,
    /// Bumped when the upstreams change: a verdict on the old list is dropped.
    generation: u32,
    /// The upstream tried last, and its position in `upstreams`.
    upstream: LiveUpstream,
    index: usize,
    ends_at_ms: f64,
    /// A `DELETE` or the shutdown asks it to end with this reason.
    stop: Option<&'static str>,
    state: RecordingState,
    reason: Option<&'static str>,
    connection: Option<String>,
    /// URLs it has held or read: theirs, at capacity or not.
    joined: HashSet<String>,
    /// The finished parts, then the bytes of the one being written.
    parts: u32,
    bytes: u64,
    writing: u64,
}

fn order_of(upstreams: &[LiveUpstream]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..upstreams.len()).collect();
    order.sort_by_key(|i| upstreams[*i].priority);
    order
}

impl Recording {
    fn snapshot(&self, m: &Rec) -> RecordingSnapshot {
        RecordingSnapshot {
            recording_id: self.id.clone(),
            channel_id: self.channel_id.clone(),
            capacity_token: self.capacity_token.clone(),
            connection: m.connection.clone(),
            upstream: m.index as u32,
            upstream_url: m.upstream.url.clone(),
            upstream_priority: m.upstream.priority,
            tags: self.tags.clone(),
            state: m.state,
            reason: m.reason.map(String::from),
            parts: m.parts + u32::from(m.writing > 0),
            bytes: (m.bytes + m.writing) as f64,
        }
    }

    fn changed(&self, rt: &Runtime) {
        let snap = self.snapshot(&self.m.locked());
        rt.events
            .emit(EngineEvent::RecordingChanged(Box::new(snap)));
    }

    fn set_state(&self, rt: &Runtime, state: RecordingState) {
        let moved = {
            let mut m = self.m.locked();
            let moved = m.state != state;
            m.state = state;
            if state != RecordingState::Recording {
                m.connection = None;
            }
            moved
        };
        if moved {
            self.changed(rt);
        }
    }

    /// Why it must end now.
    fn due(&self) -> Option<&'static str> {
        let m = self.m.locked();
        m.stop
            .or_else(|| (now_ms() as f64 >= m.ends_at_ms).then_some("completed"))
    }

    /// Resolves once it must end.
    async fn interrupted(&self) -> &'static str {
        loop {
            if let Some(why) = self.due() {
                return why;
            }
            tokio::time::sleep(TICK).await;
        }
    }

    /// The upstream to try, its position in the failover and the list's generation, which `Err`
    /// gives alone once every upstream is spent.
    fn next(&self) -> Result<(usize, u32, LiveUpstream), u32> {
        let mut m = self.m.locked();
        let pos = m.failover.pick().ok_or(m.generation)?;
        let i = m.order[pos];
        let u = m.upstreams[i].clone();
        (m.index, m.upstream) = (i, u.clone());
        Ok((pos, m.generation, u))
    }

    fn failed(&self, pos: usize, generation: u32, lasted: bool) {
        let mut m = self.m.locked();
        if m.generation != generation {
            return;
        }
        if lasted {
            m.failover.failures[pos] = 0;
        }
        m.failover.failed(pos);
    }

    /// Waits `delay` before another round, cut short by new upstreams; `Some` once it must end.
    async fn back_off(&self, delay: Duration, generation: u32) -> Option<&'static str> {
        let until = Instant::now() + delay;
        while Instant::now() < until && self.m.locked().generation == generation {
            if let Some(why) = self.due() {
                return Some(why);
            }
            tokio::time::sleep(TICK).await;
        }
        let mut m = self.m.locked();
        if m.generation == generation {
            m.failover = Failover::new(m.order.len());
        }
        None
    }

    fn update(&self, req: UpdateRecordingRequest) {
        let mut m = self.m.locked();
        if let Some(t) = req.ends_at_ms {
            m.ends_at_ms = t;
        }
        let Some(upstreams) = req.upstreams.filter(|u| *u != m.upstreams) else {
            return;
        };
        let same = |u: &&LiveUpstream| u.url == m.upstream.url && u.headers == m.upstream.headers;
        if let Some(i) = upstreams.iter().position(|u| same(&u)) {
            m.index = i;
            m.upstream = upstreams[i].clone();
        }
        m.order = order_of(&upstreams);
        m.failover = Failover::new(m.order.len());
        m.upstreams = upstreams;
        m.generation += 1;
    }
}

/// The `part-NNN.ts` files of `dir`: each one's number and size.
fn parts(dir: &Path) -> Vec<(u32, u64)> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let n = name
                .strip_prefix("part-")?
                .strip_suffix(".ts")?
                .parse()
                .ok()?;
            Some((n, e.metadata().map_or(0, |m| m.len())))
        })
        .collect()
}

/// What a run reads: the URL (or the feed's), and what the playlist that led there set.
struct Source {
    read: Read,
    feed: Option<Arc<Feed>>,
}

/// The input of a run on `u`: its feed, else what a playlist picks, else itself.
async fn source(rt: &Runtime, u: &LiveUpstream) -> Result<Source, String> {
    let itself = || Read {
        pick: HlsPick {
            video: u.url.clone(),
            audio: None,
        },
        cookies: None,
        hls: false,
    };
    let playlist = async || pick(rt, u, true, None).await;
    let known = core_live::is_hls_container(u.probed_container.as_deref());
    if known
        && !rt.live.feeds.feeding(u)
        && let Some(read) = playlist().await?
    {
        return Ok(Source { read, feed: None });
    }
    let (read, feed) = match rt.live.feeds.input(rt.live.client_for(u.vetted), u).await? {
        Input::Feed(f) => (itself(), Some(f)),
        Input::Playlist => (playlist().await?.unwrap_or_else(itself), None),
        Input::Own => (itself(), None),
    };
    if let Some(f) = &feed
        && !f.flowing().await
    {
        return Err(f.over().unwrap_or_else(|| STARTUP_ERROR.into()));
    }
    Ok(Source { read, feed })
}

/// How a run ended.
enum Outcome {
    /// The recording ends with this reason.
    Over(&'static str),
    /// The provider cut: the next connection gets a part of its own, no failure.
    Cut,
    Failed {
        error: String,
        lasted: bool,
    },
}

fn failed(error: String) -> Outcome {
    Outcome::Failed {
        error,
        lasted: false,
    }
}

/// The task of one recording.
struct Recorder {
    rt: Arc<Runtime>,
    rec: Arc<Recording>,
    /// Held across the runs of one connection, so a cut or a rerun reconnects nothing itself.
    feed: Option<Arc<Feed>>,
    /// The connection the last run read, and its `cuts` then.
    read: Option<(String, u32)>,
    /// The upstream that fed it is announced (`LiveAttempt` without error).
    announced: bool,
    delay: Duration,
}

impl Recorder {
    async fn run(mut self) {
        let why = self.record().await;
        self.feed = None;
        {
            let mut m = self.rec.m.locked();
            m.state = RecordingState::Ended;
            m.reason = Some(why);
            m.connection = None;
        }
        tracing::info!(recording = self.rec.id, reason = why, "recording ended");
        self.rt.events.emit(EngineEvent::LiveReleased {
            capacity_token: self.rec.capacity_token.clone(),
            reason: why.into(),
        });
        self.rec.changed(&self.rt);
    }

    /// Records until it must end, and says why.
    async fn record(&mut self) -> &'static str {
        let rec = self.rec.clone();
        loop {
            if let Some(why) = rec.due() {
                return why;
            }
            if self.rt.check_disk_existing(&rec.dir).await.is_err() {
                return "disk_full";
            }
            let (pos, generation, u) = match rec.next() {
                Ok(next) => next,
                Err(generation) => {
                    (self.feed, self.announced) = (None, false);
                    rec.set_state(&self.rt, RecordingState::Retrying);
                    if let Some(why) = rec.back_off(self.delay, generation).await {
                        return why;
                    }
                    self.delay = (self.delay * 2).min(RETRY_MAX);
                    continue;
                }
            };
            // At capacity and never joined: usable only while another holder feeds it.
            if u.at_capacity
                && !rec.m.locked().joined.contains(&u.url)
                && !self.rt.live.feeds.feeding(&u)
            {
                rec.failed(pos, generation, false);
                continue;
            }
            // Another upstream's connection is closed before this one's opens.
            if self.feed.as_ref().is_some_and(|f| !f.serves(&u)) {
                self.feed = None;
            }
            match self.attempt(&u).await {
                Outcome::Over(why) => return why,
                Outcome::Cut => {}
                Outcome::Failed { error, lasted } => {
                    tracing::warn!(recording = rec.id, "recording upstream failed: {error}");
                    self.report(Some(error));
                    self.announced = false;
                    rec.failed(pos, generation, lasted);
                }
            }
        }
    }

    fn report(&self, error: Option<String>) {
        let m = self.rec.m.locked();
        self.rt.events.emit(EngineEvent::LiveAttempt {
            capacity_token: self.rec.capacity_token.clone(),
            upstream: m.index as u32,
            upstream_url: m.upstream.url.clone(),
            upstream_priority: m.upstream.priority,
            error,
            probe: None,
            connection: m.connection.clone(),
        });
    }

    /// Opens `u` and writes one part from it.
    async fn attempt(&mut self, u: &LiveUpstream) -> Outcome {
        let rec = self.rec.clone();
        let source = tokio::select! {
            why = rec.interrupted() => return Outcome::Over(why),
            s = source(&self.rt, u) => match s {
                Ok(s) => s,
                Err(e) => return failed(e),
            },
        };
        let Source { read, feed } = source;
        self.feed = feed.clone();
        let vet = match (u.vetted && feed.is_none()).then_some(&u.url) {
            Some(url) => match vetted_proxy(&self.rt, url).await {
                Ok(p) => Some(p),
                Err(e) => return failed(e),
            },
            None => None,
        };
        let run_on = feed
            .as_ref()
            .map(|f| (f.connection().to_string(), f.cuts()));
        // The backlog opens a connection: a run again on the one already read takes what follows.
        let replay = self.read != run_on;
        self.read = run_on.clone();
        let n = parts(&rec.dir).into_iter().map(|(n, _)| n).max();
        let part = rec.dir.join(format!("part-{:03}.ts", n.unwrap_or(0) + 1));
        let (ua, referer, extra) = core_live::split_headers(&u.headers);
        let config = self.rt.current_config().livetv.clone();
        let argv = args::record(&RecordArgs {
            input_url: feed.as_ref().map_or_else(
                || read.pick.video.clone(),
                |f| self.rt.live.feeds.url(f, replay),
            ),
            audio_url: read.pick.audio,
            hls: read.hls,
            cookies: read.cookies,
            vet_proxy: vet.clone(),
            loopback: feed.is_some(),
            user_agent: ua,
            referer,
            extra_headers: extra,
            probe_seconds: Some(config.probe_seconds as f64),
            output: part.to_string_lossy().into_owned(),
        });
        {
            let mut m = rec.m.locked();
            m.connection = Some(
                feed.as_ref()
                    .map_or_else(|| crate::random_hex(8), |f| f.connection().into()),
            );
            if feed.is_some() {
                m.joined.insert(u.url.clone());
            }
        }
        let proc = match spawn_reading(&self.rt, &argv, vet.is_some(), feed.is_some()).await {
            Ok(p) => p,
            Err(e) => return failed(format!("spawn: {e}")),
        };
        let outcome = self.watch(&proc, &part, feed.as_deref(), run_on).await;
        // Polite: ffmpeg writes what it holds before it ends.
        proc.stop().await;
        let size = std::fs::metadata(&part).map_or(0, |m| m.len());
        if size == 0 {
            let _ = std::fs::remove_file(&part);
        }
        let mut m = rec.m.locked();
        // A connection of its own is its own too, once it gave data.
        if size > 0 {
            m.joined.insert(u.url.clone());
        }
        m.writing = 0;
        m.bytes += size;
        m.parts += u32::from(size > 0);
        outcome
    }

    /// Watches a run: its file's growth, its exit, the feed, the end and the disk.
    async fn watch(
        &mut self,
        proc: &Ffmpeg,
        part: &Path,
        feed: Option<&Feed>,
        run_on: Option<(String, u32)>,
    ) -> Outcome {
        let rec = self.rec.clone();
        let started = Instant::now();
        let (mut size, mut grew, mut disk) = (0, started, started);
        loop {
            tokio::time::sleep(TICK).await;
            let exited = proc.exited();
            let now_size = tokio::fs::metadata(part).await.map_or(0, |m| m.len());
            if now_size > size {
                (size, grew) = (now_size, Instant::now());
                rec.m.locked().writing = size;
                if !self.announced {
                    self.announced = true;
                    self.delay = RETRY_FIRST;
                    self.report(None);
                    rec.set_state(&self.rt, RecordingState::Recording);
                }
            }
            if let Some(why) = rec.due() {
                return Outcome::Over(why);
            }
            let lasted = size > 0 && started.elapsed() >= LASTED;
            let error = |error: String| Outcome::Failed { error, lasted };
            if let Some(why) = feed.and_then(Feed::over) {
                return error(why);
            }
            if let Some(e) = exited {
                let cut = match (feed, &run_on) {
                    (Some(f), Some((_, n))) => f.cuts() != *n,
                    // Its own connection, which lasted: the provider ended it.
                    _ => lasted,
                };
                if cut {
                    return Outcome::Cut;
                }
                let tail = proc.stderr_tail().join("\n");
                let start = tail.char_indices().rev().nth(299).map_or(0, |(i, _)| i);
                let code = e.code.map_or("null".into(), |c| c.to_string());
                return error(format!("exited (code={code}): {}", &tail[start..]));
            }
            if size == 0 && started.elapsed() > FIRST_SEGMENT_TIMEOUT {
                return failed(STARTUP_ERROR.into());
            }
            let since = feed.map_or(grew, |f| f.stall_floor().max(grew));
            if size > 0 && since.elapsed() > STALL_TIMEOUT {
                return error(format!("no data written for {} s", STALL_TIMEOUT.as_secs()));
            }
            if disk.elapsed() >= DISK_EVERY {
                disk = Instant::now();
                if self.rt.check_disk_existing(&rec.dir).await.is_err() {
                    return Outcome::Over("disk_full");
                }
            }
        }
    }
}

/// Registers the recording and starts its task; the same id again answers the one there is.
fn start(rt: &Arc<Runtime>, req: StartRecordingRequest) -> Result<RecordingSnapshot, OpenError> {
    let bad = |m: &str| Err(OpenError::BadRequest(m.into()));
    if rt.config.locked().is_none() {
        return Err(OpenError::NoConfig);
    }
    if !valid_owner(&req.recording_id) {
        return bad("recordingId: [A-Za-z0-9_.-]{1,64}");
    }
    if req.upstreams.is_empty() || req.capacity_token.is_empty() || !req.ends_at_ms.is_finite() {
        return bad("upstreams, capacityToken and endsAtMs are required");
    }
    validate_upstreams(&req.upstreams)?;
    let Some(dir) = rt.map_absolute(&req.output_dir).map(PathBuf::from) else {
        return bad("outputDir: an absolute path");
    };
    let rec = {
        let mut all = rt.live.recordings.locked();
        if let Some(r) = all.get(&req.recording_id) {
            return Ok(r.snapshot(&r.m.locked()));
        }
        let order = order_of(&req.upstreams);
        let found = parts(&dir);
        let rec = Arc::new(Recording {
            id: req.recording_id.clone(),
            channel_id: req.channel_id,
            capacity_token: req.capacity_token,
            tags: req.tags,
            dir,
            m: Mutex::new(Rec {
                index: order[0],
                upstream: req.upstreams[order[0]].clone(),
                failover: Failover::new(order.len()),
                order,
                upstreams: req.upstreams,
                generation: 0,
                ends_at_ms: req.ends_at_ms,
                stop: None,
                state: RecordingState::Recording,
                reason: None,
                connection: None,
                joined: Default::default(),
                // Parts of an earlier engine's run of this recording are its own.
                parts: found.iter().filter(|(_, size)| *size > 0).count() as u32,
                bytes: found.iter().map(|(_, size)| size).sum(),
                writing: 0,
            }),
        });
        all.insert(req.recording_id, rec.clone());
        rec
    };
    let snap = rec.snapshot(&rec.m.locked());
    rec.changed(rt);
    let recorder = Recorder {
        rt: rt.clone(),
        rec,
        feed: None,
        read: None,
        announced: false,
        delay: RETRY_FIRST,
    };
    tokio::spawn(recorder.run());
    Ok(snap)
}

/// Ends a recording with `why` and waits until its ffmpeg is gone.
async fn end(rec: &Recording, why: &'static str) {
    rec.m.locked().stop.get_or_insert(why);
    while rec.m.locked().state != RecordingState::Ended {
        tokio::time::sleep(TICK).await;
    }
}

/// Every recording, at engine shutdown.
pub(super) async fn shutdown(rt: &Arc<Runtime>) {
    let all: Vec<_> = rt.live.recordings.locked().values().cloned().collect();
    futures_util::future::join_all(all.iter().map(|r| end(r, "shutdown"))).await;
}

type S = State<Arc<AppState>>;

#[utoipa::path(post, path = "/v1/live/recordings", operation_id = "start_recording", request_body = StartRecordingRequest, responses(
    (status = 200, body = RecordingSnapshot, description = "the recording, started or already there"),
    (status = 400, description = "an invalid request"),
    (status = 503, description = "no config set yet (Retry-After: 1)")))]
pub async fn start_recording(State(s): S, Json(req): Json<StartRecordingRequest>) -> Response {
    match start(&s.rt, req) {
        Ok(snap) => Json(snap).into_response(),
        Err(OpenError::BadRequest(m)) => (StatusCode::BAD_REQUEST, m).into_response(),
        Err(_) => crate::not_ready().into_response(),
    }
}

#[utoipa::path(get, path = "/v1/live/recordings", operation_id = "list_recordings",
    responses((status = 200, body = Vec<RecordingSnapshot>, description = "recordings, ended ones included")))]
pub async fn list_recordings(State(s): S) -> Json<Vec<RecordingSnapshot>> {
    let all: Vec<_> = s.rt.live.recordings.locked().values().cloned().collect();
    Json(all.iter().map(|r| r.snapshot(&r.m.locked())).collect())
}

#[utoipa::path(patch, path = "/v1/live/recordings/{recordingId}", operation_id = "update_recording", request_body = UpdateRecordingRequest, responses(
    (status = 200, body = RecordingSnapshot, description = "the recording, updated"),
    (status = 400, description = "an invalid request"),
    (status = 404, description = "unknown recording"),
    (status = 409, description = "it has ended")))]
pub async fn update_recording(
    State(s): S,
    UrlPath(id): UrlPath<String>,
    Json(req): Json<UpdateRecordingRequest>,
) -> Response {
    if let Some(u) = &req.upstreams
        && (u.is_empty() || validate_upstreams(u).is_err())
    {
        return (
            StatusCode::BAD_REQUEST,
            "upstreams: at least one, all usable",
        )
            .into_response();
    }
    let Some(rec) = s.rt.live.recordings.locked().get(&id).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if rec.m.locked().state == RecordingState::Ended {
        return refused(StatusCode::CONFLICT, "recording_ended");
    }
    rec.update(req);
    let snap = rec.snapshot(&rec.m.locked());
    Json(snap).into_response()
}

#[utoipa::path(delete, path = "/v1/live/recordings/{recordingId}", operation_id = "delete_recording",
    responses((status = 204, description = "stopped, its file closed, and forgotten (idempotent)")))]
pub async fn delete_recording(State(s): S, UrlPath(id): UrlPath<String>) -> StatusCode {
    let rec = s.rt.live.recordings.locked().get(&id).cloned();
    if let Some(rec) = rec {
        end(&rec, "stopped").await;
        let mut all = s.rt.live.recordings.locked();
        if all.get(&id).is_some_and(|r| Arc::ptr_eq(r, &rec)) {
            all.remove(&id);
        }
    }
    StatusCode::NO_CONTENT
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct CloseQuery {
    /// Sent to the viewers (`SessionEnded`) and with `LiveReleased`; `stopped` without one.
    reason: Option<String>,
}

#[utoipa::path(delete, path = "/v1/live/pipes/{capacityToken}", operation_id = "close_live_pipes", params(CloseQuery),
    responses((status = 204, description = "its viewers left and it is closed, idle or not (idempotent)")))]
pub async fn close_pipes_handler(
    State(s): S,
    UrlPath(token): UrlPath<String>,
    Query(q): Query<CloseQuery>,
) -> StatusCode {
    let reason = q.reason.as_deref().unwrap_or("stopped");
    teardown_all(&s.rt, &token, reason).await;
    StatusCode::NO_CONTENT
}
