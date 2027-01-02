//! Background jobs: queue, priority, cancellation, progress, disk check, and their ffmpeg runs on
//! the shared slot budget. Spec: `docs/spec/jobs.md`.
mod alass;
pub(crate) mod cover;
mod ctx;
pub(crate) mod disk;
mod disk_gate;
mod dynamic_hdr;
mod fingerprint;
mod merge;
mod ocr;
mod optimize;
mod pcm;
mod remux;
mod run;
mod scan;
pub(crate) mod sprite;
mod srt;
pub(crate) mod still;
pub(crate) mod subtitles;
mod sync;
mod transcribe;
mod verify;

pub use ctx::{Cmd, Ctx, ModelBusy, is_url, read_limit_ms, tail};

use crate::AppState;
use crate::lock::Locked;
use crate::runtime::{Runtime, now_ms};
use crate::slots::Lane;
use axum::{
    Json,
    extract::{Path as UrlPath, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use fliks_engine_core::api::{
    BgJobState, DeviceKind, EngineEvent, FingerprintWindow, JobAccepted, JobDevice, JobKind,
    JobPriority, JobPriorityRequest, JobRequest, JobResult, JobSnapshot, MediaInfo, PauseMode,
    PauseReason,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Jobs running at once. [ts:modules/streaming/thumbnail.service.ts:56]
const MAX_RUNNING: usize = 2;
/// Ended jobs stay this long, so a host that reconnects after an event lag still finds its job.
pub const KEEP_ENDED_FOR: Duration = Duration::from_secs(600);
/// The most ended jobs kept, whatever their age.
const KEEP_ENDED_MAX: usize = 2000;
const TICK: Duration = Duration::from_millis(200);
const PROGRESS_EVERY: Duration = Duration::from_secs(1);
pub const CANCELLED: &str = "cancelled";
/// A run that must yield and cannot be paused is killed: the job goes back to its queue.
const REQUEUED: &str = "requeued";

struct JobMut {
    /// `Queued`, `Running` or an end state; `Paused` is derived from the runs.
    state: BgJobState,
    pct: f64,
    started_ms: Option<i64>,
    ended_ms: Option<i64>,
    result: Option<JobResult>,
    error: Option<String>,
    runs: u32,
    paused_runs: u32,
    /// Runs of a leased job waiting for a slot.
    waiting: u32,
    last_progress: Option<Instant>,
    /// What the job's runs use now, set by the kind that knows (a lane gives the default).
    device: Option<JobDevice>,
    /// Why the paused runs yield; set with `paused_runs`.
    reason: Option<PauseReason>,
    /// The state and pause reason last sent in a `BgJobProgress`.
    announced: Option<(BgJobState, Option<PauseReason>)>,
}

pub struct BgJob {
    pub id: String,
    pub req: JobRequest,
    /// Bearer of a remote source read, set once for a leased job before it starts; never in `req`.
    pub input_token: std::sync::OnceLock<String>,
    /// Where a leased `Sprite` writes its sheet, for the worker loop to upload; set like `input_token`.
    pub stage: OnceLock<PathBuf>,
    /// A run could not read its remote source to the end.
    pub source_lost: AtomicBool,
    /// `req.priority`, raised by a more urgent identical request or `raise_by_id`.
    priority: Mutex<JobPriority>,
    seq: u64,
    dedupe: String,
    created_ms: i64,
    cancel: watch::Sender<bool>,
    /// Who waits on the job: while anyone does, it waits for no slot and the hold skips it.
    urgent: watch::Sender<Waiters>,
    /// The device id of the rotational disk the media is on, once looked up; `None`: not gated.
    disk: OnceLock<Option<String>>,
    /// The lookup outlived its limit: the job no longer waits for it.
    ungated: AtomicBool,
    /// A forced extraction is pending: requested, or joined while the job ran.
    force: AtomicBool,
    /// The job this one awaits: it is raised along.
    child: OnceLock<Arc<BgJob>>,
    /// A leased optimization: its own device slot, outside `MAX_RUNNING`; a software fallback on
    /// a GPU lane moves it to the CPU lane (`Ctx::set_lane`).
    lane: Mutex<Option<Lane>>,
    /// Unpaused milliseconds of the last pipeline run.
    last_active_ms: AtomicU64,
    /// Bumped by `Ctx::pulse`: work the tools' stderr and CPU do not show (reading a file).
    activity: AtomicU64,
    /// A model thread is computing: the stall rule waits `MODEL_STALL_MS`, not the lifetime's.
    model_busy: AtomicBool,
    /// The run is paused for playback: model threads wait in `Ctx::wait_while_paused`.
    held: AtomicBool,
    /// The slot rank of the job's runs, kept in step with `priority` by `raise`.
    slot_rank: Arc<AtomicU8>,
    /// The job's optimization slot state: rank, age and wait reason, kept across its runs.
    opt: crate::slots::OptJob,
    m: Mutex<JobMut>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl BgJob {
    fn priority(&self) -> JobPriority {
        *self.priority.locked()
    }

    fn is_urgent(&self) -> bool {
        self.urgent.borrow().all > 0
    }

    /// CPU-only work of a job leased on a GPU lane runs on the CPU lane: weighed and paused there.
    pub fn enter_cpu_lane(&self) {
        let mut l = self.lane.locked();
        if l.as_ref().is_some_and(Lane::gpu) {
            *l = Some(Lane::cpu());
        }
    }

    /// The device of the lane the job runs on now.
    pub fn lane_device(&self) -> Option<String> {
        self.lane.locked().as_ref().map(|l| l.device.clone())
    }

    fn base_state(&self) -> BgJobState {
        self.m.locked().state
    }

    /// No run of the job progresses: each yields its slot or waits for one.
    pub fn paused(&self) -> bool {
        self.snapshot().state == BgJobState::Paused
    }

    pub fn snapshot(&self) -> JobSnapshot {
        let m = self.m.locked();
        let held = m.runs > 0 && m.paused_runs == m.runs;
        let lane = self.lane.locked().is_some();
        // A waiting optimization shows any reason; other work only the session hold's.
        let queued = (m.runs == 0 && m.waiting > 0)
            .then(|| *self.opt.why.locked())
            .flatten()
            .filter(|r| lane || *r == PauseReason::Session);
        let reason = if held { m.reason } else { queued };
        let paused = m.state == BgJobState::Running && reason.is_some();
        JobSnapshot {
            job_id: self.id.clone(),
            kind: self.req.kind.name().into(),
            media_file_id: self.req.media.media_file_id,
            priority: self.priority(),
            state: if paused { BgJobState::Paused } else { m.state },
            pct: m.pct,
            created_ms: self.created_ms as f64,
            started_ms: m.started_ms.map(|t| t as f64),
            ended_ms: m.ended_ms.map(|t| t as f64),
            result: m.result.clone(),
            error: m.error.clone(),
            pause_reason: reason.filter(|_| paused),
            device: m.device.or_else(|| {
                self.lane.locked().as_ref().map(|l| JobDevice {
                    kind: if l.gpu() {
                        DeviceKind::Gpu
                    } else {
                        DeviceKind::Cpu
                    },
                    accel: None,
                })
            }),
        }
    }

    /// The `BgJobProgress` of now; marks its state as announced.
    fn progress_event(&self) -> EngineEvent {
        let snap = self.snapshot();
        self.m.locked().announced = Some((snap.state, snap.pause_reason));
        EngineEvent::BgJobProgress {
            job_id: snap.job_id,
            pct: snap.pct,
            state: snap.state,
            device: snap.device,
            pause_reason: snap.pause_reason,
        }
    }

    /// Emits a `BgJobProgress` when the state or pause reason moved since the last one.
    fn announce_state(&self, events: &crate::events::Events) {
        let snap = self.snapshot();
        if !snap.state.ended() && self.m.locked().announced != Some((snap.state, snap.pause_reason))
        {
            events.emit(self.progress_event());
        }
    }
}

/// Every job of the engine, in creation order (ended ones trimmed by age, then by count).
#[derive(Default)]
pub struct Jobs {
    q: Mutex<Queue>,
    /// Replaces the rotational-disk lookup, in tests.
    pub disk_of: Mutex<Option<DiskLookup>>,
    /// Disk lookups not answered yet, by path.
    lookups: Mutex<HashMap<String, Lookup>>,
}

/// A lookup's answer, `None` until it lands.
type Lookup = watch::Receiver<Option<Option<String>>>;

/// The id of the rotational disk a path is on, `None` for any other.
pub type DiskLookup = fn(&str) -> Option<String>;

/// The jobs and the indexes `submit`, `pump` and `finish` keep in step, all under one lock.
#[derive(Default)]
struct Queue {
    next_seq: u64,
    all: BTreeMap<u64, Arc<BgJob>>,
    by_id: HashMap<String, u64>,
    /// Unfinished jobs by request, to answer an identical one with the same job.
    open: HashMap<String, u64>,
    /// Queued jobs, next to start first: by priority, then age.
    waiting: BTreeMap<(JobPriority, u64), Arc<BgJob>>,
    /// Started jobs that count against `MAX_RUNNING`, with their priority (raised in place).
    running: Vec<(u64, JobPriority)>,
    ended: VecDeque<u64>,
}

impl Queue {
    /// Drops the oldest ended jobs past `KEEP_ENDED_FOR` at `now`, then any beyond `KEEP_ENDED_MAX`.
    fn trim_ended(&mut self, now: i64) {
        let stale = now - KEEP_ENDED_FOR.as_millis() as i64;
        while let Some(&oldest) = self.ended.front() {
            let aged = self
                .all
                .get(&oldest)
                .is_none_or(|j| j.m.locked().ended_ms.is_some_and(|t| t < stale));
            if self.ended.len() <= KEEP_ENDED_MAX && !aged {
                break;
            }
            self.ended.pop_front();
            if let Some(old) = self.all.remove(&oldest) {
                self.by_id.remove(&old.id);
            }
        }
    }
}

impl Jobs {
    /// The retention trim as of `now`: ended jobs are otherwise only trimmed as another one ends.
    pub fn trim_ended_at(&self, now: i64) {
        self.q.locked().trim_ended(now);
    }

    pub fn get(&self, id: &str) -> Option<Arc<BgJob>> {
        let q = self.q.locked();
        q.all.get(q.by_id.get(id)?).cloned()
    }

    pub fn snapshots(&self) -> Vec<JobSnapshot> {
        let all: Vec<_> = self.q.locked().all.values().cloned().collect();
        all.iter().map(|j| j.snapshot()).collect()
    }

    fn live(&self, keep: impl Fn(&BgJob) -> bool) -> Vec<Arc<BgJob>> {
        let q = self.q.locked();
        let open: Vec<_> = q
            .open
            .values()
            .filter_map(|s| q.all.get(s))
            .cloned()
            .collect();
        drop(q);
        open.into_iter()
            .filter(|j| !j.base_state().ended() && keep(j))
            .collect()
    }
}

fn validate(rt: &Runtime, kind: &JobKind) -> Result<(), String> {
    if let Some(family) = kind.info().and_then(MediaInfo::family)
        && !kind.families().contains(&family)
    {
        return Err(format!(
            "{} does not apply to {} files",
            kind.name(),
            family.as_str()
        ));
    }
    match kind {
        JobKind::Sprite { info } => {
            if !info
                .duration_seconds
                .is_some_and(|d| d.is_finite() && d > 0.0)
            {
                return Err("Sprite needs a positive info.durationSeconds".into());
            }
        }
        JobKind::Scan { info } => {
            if info.video.is_empty() && info.audio.is_empty() {
                return Err("Scan needs a video or audio stream in info".into());
            }
        }
        JobKind::Fingerprint { window, .. } => {
            if let FingerprintWindow::Outro { duration_seconds } = window
                && !(duration_seconds.is_finite() && *duration_seconds > 0.0)
            {
                return Err("Fingerprint outro needs a positive durationSeconds".into());
            }
        }
        JobKind::SubtitleExtract { info } => subtitles::validate(info)?,
        JobKind::SubtitleOcr {
            info,
            stream_index,
            language,
        } => ocr::validate(info, *stream_index, language.as_deref())?,
        JobKind::Transcribe {
            info,
            audio_index,
            language,
            ..
        } => transcribe::validate(info, *audio_index, language.as_deref())?,
        JobKind::SubtitleSync {
            info,
            subtitle,
            reference,
            max_offset_seconds,
            ..
        } => sync::validate(rt, info, subtitle, reference, *max_offset_seconds)?,
        JobKind::SubtitleToSrt { info, source } => srt::validate(rt, info, source)?,
        JobKind::Cover { info } => {
            fliks_engine_core::jobs::cover::validate(info)?;
        }
        JobKind::Still { info, at_seconds } => {
            fliks_engine_core::jobs::still::validate(info, *at_seconds)?;
        }
        JobKind::Merge { parts, output, .. } => {
            fliks_engine_core::jobs::merge::validate(parts, output)?;
        }
        JobKind::RecordingRemux { parts, output } => {
            fliks_engine_core::jobs::recording::validate(parts, output)?;
        }
        JobKind::Pcm {
            output,
            rate,
            channels,
        } => fliks_engine_core::jobs::pcm::validate(output, *rate, *channels)?,
        JobKind::Separate { .. } => fliks_engine_core::jobs::separate::validate(kind)?,
        JobKind::Align { .. } => fliks_engine_core::jobs::align::validate(kind)?,
        JobKind::Melody { .. } => fliks_engine_core::jobs::melody::validate(kind)?,
        JobKind::Optimize { payload } => optimize::validate(rt, payload)?,
        JobKind::Verify { payload } => verify::validate(payload)?,
    }
    Ok(())
}

/// Optional kinds and routes the host may surface in `hello.features`.
pub fn optional_features() -> Vec<String> {
    let mut out = vec![];
    if ocr::announced() {
        out.push("subtitle-ocr".into());
    }
    if sync::announced() {
        out.push("subtitle-sync".into());
    }
    out
}

/// The analysis kinds this engine can run for a host, as its worker hello names them.
pub fn leased_features(rt: &Runtime) -> Vec<String> {
    let mut out = vec!["sprite".to_string()];
    if Path::new(&rt.fpcalc).is_file() || ocr::on_path(&rt.fpcalc) {
        out.push("fingerprint".into());
    }
    if ocr::announced() {
        out.push("subtitle-ocr".into());
    }
    out
}

/// Queues a job, or answers the in-flight one of an identical request.
pub fn submit(rt: &Arc<Runtime>, req: JobRequest) -> Result<String, String> {
    submit_as(rt, req, Claim::Queued).map(|(j, _)| j.id.clone())
}

#[derive(Clone, Copy, Default)]
struct Waiters {
    all: u32,
    /// Those whose runs also drop the background niceness.
    boost: u32,
}

/// One waiter on a job; dropped, the job loses it.
pub struct Urgent {
    job: Arc<BgJob>,
    boost: bool,
}

impl Drop for Urgent {
    fn drop(&mut self) {
        let boost = u32::from(self.boost);
        self.job.urgent.send_modify(|w| {
            w.all -= 1;
            w.boost -= boost;
        });
    }
}

/// How a request holds its job.
#[derive(Clone, Copy, PartialEq)]
enum Claim {
    /// Queued by priority.
    Queued,
    /// Started past the queue: for a job that already has its turn.
    AtOnce,
    /// Started past the queue and the hold for as long as the [`Urgent`] lives.
    Waiter { boost: bool },
}

/// `submit` for work a session open waits on: the job, or the identical one in flight, runs at
/// once, outside the slots, at normal priority, for as long as the [`Urgent`] is held.
pub fn submit_urgent(rt: &Arc<Runtime>, req: JobRequest) -> Result<(String, Urgent), String> {
    submit_waiting(rt, req, true)
}

/// `submit_urgent` for a waiter that leaves the disk to playback: the runs stay niced.
pub fn submit_lifted(rt: &Arc<Runtime>, req: JobRequest) -> Result<(String, Urgent), String> {
    submit_waiting(rt, req, false)
}

/// The job another one awaits, started now: that one already has its turn.
fn submit_child(rt: &Arc<Runtime>, req: JobRequest) -> Result<Arc<BgJob>, String> {
    submit_as(rt, req, Claim::AtOnce).map(|(j, _)| j)
}

fn submit_waiting(
    rt: &Arc<Runtime>,
    req: JobRequest,
    boost: bool,
) -> Result<(String, Urgent), String> {
    let (j, urgent) = submit_as(rt, req, Claim::Waiter { boost })?;
    urgent
        .map(|u| (j.id.clone(), u))
        .ok_or_else(|| "job gone".into())
}

/// A request's identity. What `probe::settle` changes is left out: a session's jobs carry settled
/// info, a host's carry it as saved.
fn dedupe_key(req: &JobRequest) -> String {
    let mut kind = serde_json::to_value(&req.kind).unwrap_or_default();
    // An extraction is its file's text tracks: a route knows no more of the info.
    if let JobKind::SubtitleExtract { info } = &req.kind {
        let mut streams = fliks_engine_core::jobs::subtitles::text_stream_indices(info);
        streams.sort_unstable();
        kind = serde_json::json!({ "type": "SubtitleExtract", "streams": streams });
    }
    if let Some(serde_json::Value::Object(video)) = kind.pointer_mut("/info/video/0") {
        for settled in ["rotation", "mirrored", "crop", "cropStable"] {
            video.remove(settled);
        }
    }
    // One extraction per file: a forced request joins it (`BgJob::force`).
    let force = req.force && !matches!(req.kind, JobKind::SubtitleExtract { .. });
    serde_json::to_string(&(kind, &req.media, force)).unwrap_or_default()
}

impl Jobs {
    /// Takes the ending job off the dedupe index, unless a forced request joined it meanwhile.
    fn close_unless_forced(&self, j: &BgJob) -> bool {
        let mut q = self.q.locked();
        if j.force.load(Relaxed) {
            return false;
        }
        if q.open.get(&j.dedupe) == Some(&j.seq) {
            q.open.remove(&j.dedupe);
        }
        true
    }
}

fn check_media_path(rt: &Runtime, req: &JobRequest) -> Result<(), String> {
    rt.map_absolute(&req.media.path)
        .map(drop)
        .ok_or_else(|| "media.path must be absolute".into())
}

fn submit_as(
    rt: &Arc<Runtime>,
    req: JobRequest,
    claim: Claim,
) -> Result<(Arc<BgJob>, Option<Urgent>), String> {
    check_media_path(rt, &req)?;
    validate(rt, &req.kind)?;
    let dedupe = dedupe_key(&req);
    let wait_on = |j: &Arc<BgJob>| match claim {
        Claim::Waiter { boost } => {
            j.urgent.send_modify(|w| {
                w.all += 1;
                w.boost += u32::from(boost);
            });
            let job = j.clone();
            Some(Urgent { job, boost })
        }
        _ => None,
    };
    let (job, guard, now, new) = {
        let mut q = rt.jobs.q.locked();
        if let Some(j) = q.open.get(&dedupe).and_then(|s| q.all.get(s)).cloned()
            && !j.base_state().ended()
        {
            if req.force {
                j.force.store(true, Relaxed);
            }
            if claim == Claim::Queued {
                raise(rt, q, &j, req.priority.unwrap_or_default());
                return Ok((j, None));
            }
            let guard = wait_on(&j);
            let now = q.waiting.remove(&(j.priority(), j.seq)).is_some() && begin(&mut q, &j);
            (j.clone(), guard, now, false)
        } else {
            let lane = matches!(req.kind, JobKind::Optimize { .. } | JobKind::Verify { .. })
                .then(Lane::cpu);
            let j = queue(&mut q, req, dedupe, lane);
            let guard = wait_on(&j);
            let now = claim != Claim::Queued && begin(&mut q, &j);
            if !now {
                q.waiting.insert((j.priority(), j.seq), j.clone());
            }
            (j, guard, now, true)
        }
    };
    if new {
        disk_gate::locate(rt, job.clone());
    }
    if now {
        launch(rt, job.clone());
    }
    pump(rt);
    Ok((job, guard))
}

/// Raises a job to `to` (a lower or equal one is a no-op); a `High` one is no longer held by a
/// session, a begun job included, and resumes in place.
fn raise(rt: &Arc<Runtime>, mut q: MutexGuard<'_, Queue>, j: &Arc<BgJob>, to: JobPriority) {
    if to < j.priority() {
        if let Some(w) = q.waiting.remove(&(j.priority(), j.seq)) {
            q.waiting.insert((to, j.seq), w);
        } else if let Some(r) = q.running.iter_mut().find(|(s, _)| *s == j.seq) {
            r.1 = to;
        }
        *j.priority.locked() = to;
        rt.slots.set_rank(&j.slot_rank, crate::slots::rank_of(to));
    }
    drop(q);
    if let Some(c) = j.child.get() {
        raise(rt, rt.jobs.q.locked(), c, to);
    }
    pump(rt);
}

/// `POST /v1/jobs/{id}/priority`: the job's snapshot, `None` when unknown or ended.
pub fn raise_by_id(rt: &Arc<Runtime>, id: &str, to: JobPriority) -> Option<JobSnapshot> {
    let q = rt.jobs.q.locked();
    let j = q
        .all
        .get(q.by_id.get(id)?)
        .filter(|j| !j.base_state().ended())?
        .clone();
    raise(rt, q, &j, to);
    Some(j.snapshot())
}

/// The kinds a worker leases besides optimization and karaoke: background work as on the main engine.
pub fn is_analysis(kind: &JobKind) -> bool {
    matches!(
        kind,
        JobKind::Sprite { .. } | JobKind::Fingerprint { .. } | JobKind::SubtitleOcr { .. }
    )
}

/// What a lease adds to its `JobRequest`.
pub struct Lease {
    pub req: JobRequest,
    pub input_token: Option<String>,
    pub stage: Option<PathBuf>,
}

/// Starts the job a worker leased, at once on `lane`: no wait for `MAX_RUNNING`, the device's own
/// limit applies in the slots. An analysis job takes the background slots instead, like a local one.
/// `lease` names it (never deduped).
pub fn submit_leased(
    rt: &Arc<Runtime>,
    Lease {
        req,
        input_token,
        stage,
    }: Lease,
    lane: Lane,
    lease: &str,
) -> Result<Arc<BgJob>, String> {
    validate(rt, &req.kind)?;
    let lane = (!is_analysis(&req.kind)).then_some(lane);
    let j = {
        let mut q = rt.jobs.q.locked();
        let j = queue(&mut q, req, lease.into(), lane);
        if let Some(t) = input_token {
            let _ = j.input_token.set(t);
        }
        if let Some(dir) = stage {
            let _ = j.stage.set(dir);
        }
        begin(&mut q, &j);
        j
    };
    launch(rt, j.clone());
    Ok(j)
}

/// A new job, indexed but neither waiting nor started.
fn queue(q: &mut Queue, req: JobRequest, dedupe: String, lane: Option<Lane>) -> Arc<BgJob> {
    let seq = q.next_seq;
    q.next_seq += 1;
    let priority = req.priority.unwrap_or_default();
    let force = req.force;
    let j = Arc::new(BgJob {
        id: crate::random_hex(8),
        priority: Mutex::new(priority),
        req,
        input_token: std::sync::OnceLock::new(),
        stage: OnceLock::new(),
        source_lost: AtomicBool::new(false),
        seq,
        dedupe: dedupe.clone(),
        lane: Mutex::new(lane),
        last_active_ms: AtomicU64::new(0),
        created_ms: now_ms(),
        cancel: watch::channel(false).0,
        urgent: watch::channel(Waiters::default()).0,
        disk: OnceLock::new(),
        ungated: AtomicBool::new(false),
        force: AtomicBool::new(force),
        child: OnceLock::new(),
        activity: AtomicU64::new(0),
        model_busy: AtomicBool::new(false),
        held: AtomicBool::new(false),
        slot_rank: Arc::new(AtomicU8::new(crate::slots::rank_of(priority))),
        opt: Default::default(),
        m: Mutex::new(JobMut {
            state: BgJobState::Queued,
            pct: 0.0,
            started_ms: None,
            ended_ms: None,
            result: None,
            error: None,
            runs: 0,
            paused_runs: 0,
            waiting: 0,
            reason: None,
            last_progress: None,
            device: None,
            announced: None,
        }),
        task: Mutex::new(None),
    });
    q.all.insert(seq, j.clone());
    q.by_id.insert(j.id.clone(), seq);
    q.open.insert(dedupe, seq);
    j
}

/// Marks a queued job running; false when it already left the queue.
fn begin(q: &mut Queue, j: &BgJob) -> bool {
    let mut m = j.m.locked();
    if m.state != BgJobState::Queued {
        return false;
    }
    m.state = BgJobState::Running;
    m.started_ms = Some(now_ms());
    if j.lane.locked().is_none() {
        q.running.push((j.seq, j.priority()));
    }
    true
}

fn launch(rt: &Arc<Runtime>, j: Arc<BgJob>) {
    let task = tokio::spawn(run(rt.clone(), j.clone()));
    *j.task.locked() = Some(task);
}

/// Starts queued jobs by priority, then age, while fewer than `MAX_RUNNING` jobs at least as urgent
/// run, so held lower jobs never keep a more urgent one waiting; one file at a time per disk.
fn pump(rt: &Arc<Runtime>) {
    let start: Vec<Arc<BgJob>> = {
        let mut q = rt.jobs.q.locked();
        let mut picked = vec![];
        let keys: Vec<(JobPriority, u64)> = q.waiting.keys().copied().collect();
        for key @ (next, _) in keys {
            if q.running.iter().filter(|(_, p)| *p <= next).count() >= MAX_RUNNING {
                break;
            }
            let Some(j) = q.waiting.get(&key).cloned() else {
                continue;
            };
            if disk_gate::busy(&q, &j, next) {
                continue;
            }
            q.waiting.remove(&key);
            if begin(&mut q, &j) {
                picked.push(j);
            }
        }
        picked
    };
    for j in start {
        launch(rt, j);
    }
}

async fn run(rt: Arc<Runtime>, job: Arc<BgJob>) {
    let ctx = Ctx {
        rt: rt.clone(),
        job: job.clone(),
    };
    ctx.announce_state();
    let out = exec(&ctx).await;
    let (state, result, error) = match out {
        Ok(r) => (BgJobState::Done, Some(r), None),
        Err(_) if ctx.cancelled() => (BgJobState::Cancelled, None, Some(CANCELLED.into())),
        Err(e) => {
            tracing::warn!(job = job.id, kind = job.req.kind.name(), "job failed: {e}");
            (BgJobState::Failed, None, Some(e))
        }
    };
    finish(&rt, &job, state, result, error);
    pump(&rt);
}

async fn exec(ctx: &Ctx) -> Result<JobResult, String> {
    let job = &ctx.job;
    match &job.req.kind {
        JobKind::Sprite { info } => sprite::run(ctx, info).await,
        JobKind::Scan { info } => scan::run(ctx, info).await,
        JobKind::Cover { info } => cover::run(ctx, info).await,
        JobKind::Still { info, at_seconds } => still::run(ctx, info, *at_seconds).await,
        JobKind::Merge {
            parts,
            output,
            tags,
        } => merge::run(ctx, parts, output, tags.as_ref()).await,
        JobKind::RecordingRemux { parts, output } => remux::run(ctx, parts, output).await,
        JobKind::Pcm {
            output,
            rate,
            channels,
        } => pcm::run(ctx, output, *rate, *channels).await,
        JobKind::Fingerprint {
            window,
            max_lookup_minutes,
        } => fingerprint::run(ctx, window, *max_lookup_minutes).await,
        JobKind::SubtitleExtract { info } => subtitles::run(ctx, info).await,
        JobKind::SubtitleOcr {
            info,
            stream_index,
            language,
        } => ocr::run(ctx, info, *stream_index, language.as_deref()).await,
        JobKind::Transcribe {
            info,
            audio_index,
            language,
            model,
        } => {
            transcribe::run(
                ctx,
                info,
                *audio_index,
                language.as_deref(),
                model.as_deref(),
            )
            .await
        }
        JobKind::SubtitleSync {
            info,
            subtitle,
            reference,
            max_offset_seconds,
            no_fix_framerate,
            gss,
        } => {
            sync::run(
                ctx,
                info,
                subtitle,
                reference,
                *max_offset_seconds,
                no_fix_framerate.unwrap_or(false),
                gss.unwrap_or(false),
            )
            .await
        }
        JobKind::SubtitleToSrt { info, source } => srt::run(ctx, info, source).await,
        JobKind::Separate { .. } => crate::karaoke::run_separate(ctx, &job.req.kind).await,
        JobKind::Align {
            lines,
            language,
            model,
            providers,
            voicing,
        } => {
            let (language, model) = (language.as_deref(), model.as_deref());
            let voicing = voicing.as_deref();
            crate::karaoke::run_align(ctx, lines, language, model, providers.as_deref(), voicing)
                .await
        }
        JobKind::Melody { spans, model } => {
            crate::karaoke::run_melody(ctx, spans, model.as_deref()).await
        }
        JobKind::Optimize { payload } => optimize::run(ctx, payload).await,
        JobKind::Verify { payload } => verify::run(ctx, payload).await,
    }
}

fn finish(
    rt: &Runtime,
    job: &BgJob,
    state: BgJobState,
    result: Option<JobResult>,
    error: Option<String>,
) {
    let was = {
        let mut m = job.m.locked();
        if m.state.ended() {
            return;
        }
        let was = m.state;
        m.state = state;
        m.ended_ms = Some(now_ms());
        m.result = result.clone();
        m.error = error.clone();
        if state == BgJobState::Done {
            m.pct = 100.0;
        }
        was
    };
    rt.events.emit(EngineEvent::BgJobDone {
        job_id: job.id.clone(),
        state,
        result,
        error,
    });
    let mut q = rt.jobs.q.locked();
    if q.open.get(&job.dedupe) == Some(&job.seq) {
        q.open.remove(&job.dedupe);
    }
    match was {
        BgJobState::Queued => {
            q.waiting.remove(&(job.priority(), job.seq));
        }
        BgJobState::Running => q.running.retain(|(s, _)| *s != job.seq),
        _ => {}
    }
    q.ended.push_back(job.seq);
    q.trim_ended(now_ms());
}

/// Cancels `jobs` and waits until their runs are gone.
async fn stop(rt: &Arc<Runtime>, jobs: Vec<Arc<BgJob>>) {
    for j in &jobs {
        j.cancel.send_replace(true);
        if j.base_state() == BgJobState::Queued {
            finish(rt, j, BgJobState::Cancelled, None, Some(CANCELLED.into()));
        }
    }
    for j in jobs {
        let task = j.task.locked().take();
        if let Some(t) = task {
            let _ = t.await;
        }
    }
}

/// `DELETE /v1/jobs/{id}`: false when unknown.
pub async fn cancel(rt: &Arc<Runtime>, id: &str) -> bool {
    let Some(j) = rt.jobs.get(id) else {
        return false;
    };
    if !j.base_state().ended() {
        stop(rt, vec![j]).await;
    }
    true
}

/// Invalidate: every unfinished job of the file. Returns how many were cancelled.
pub async fn cancel_file(rt: &Arc<Runtime>, file: u32) -> u32 {
    let jobs = rt.jobs.live(|j| j.req.media.media_file_id == file);
    let n = jobs.len() as u32;
    stop(rt, jobs).await;
    n
}

pub async fn shutdown(rt: &Arc<Runtime>) {
    stop(rt, rt.jobs.live(|_| true)).await;
}

impl Runtime {
    /// How an optimization yields to playback: suspended, or killed and requeued where the OS
    /// cannot suspend it (`optimizePauseRestart` forces it, for a GPU short of memory).
    pub fn optimize_pause(&self) -> PauseMode {
        let forced = self.current_config().streaming.optimize_pause_restart;
        let none = self.pause_capability() == fliks_engine_core::session::PauseCapability::None;
        if forced || none {
            PauseMode::Restart
        } else {
            PauseMode::Suspend
        }
    }
}

type S = State<Arc<AppState>>;

#[utoipa::path(post, path = "/v1/jobs", operation_id = "create_job", request_body = JobRequest, responses(
    (status = 200, body = JobAccepted, description = "queued, or the in-flight identical request"),
    (status = 400, description = "relative path or unusable request")))]
pub async fn create(State(s): S, Json(req): Json<JobRequest>) -> Response {
    match submit(&s.rt, req) {
        Ok(job_id) => Json(JobAccepted { job_id }).into_response(),
        Err(m) => (StatusCode::BAD_REQUEST, m).into_response(),
    }
}

#[utoipa::path(get, path = "/v1/jobs", operation_id = "list_jobs", responses((status = 200, body = Vec<JobSnapshot>, description = "jobs")))]
pub async fn list(State(s): S) -> Json<Vec<JobSnapshot>> {
    Json(s.rt.jobs.snapshots())
}

#[utoipa::path(get, path = "/v1/jobs/{id}", operation_id = "get_job", responses(
    (status = 200, body = JobSnapshot, description = "the job"), (status = 404, description = "unknown job")))]
pub async fn get_one(State(s): S, UrlPath(id): UrlPath<String>) -> Response {
    match s.rt.jobs.get(&id) {
        Some(j) => Json(j.snapshot()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[utoipa::path(post, path = "/v1/jobs/{id}/priority", operation_id = "raise_job", request_body = JobPriorityRequest, responses(
    (status = 200, body = JobSnapshot, description = "the job, raised (a lower or equal priority changes nothing)"),
    (status = 404, description = "unknown or ended job")))]
pub async fn raise_priority(
    State(s): S,
    UrlPath(id): UrlPath<String>,
    Json(req): Json<JobPriorityRequest>,
) -> Response {
    match raise_by_id(&s.rt, &id, req.priority) {
        Some(snap) => Json(snap).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[utoipa::path(delete, path = "/v1/jobs/{id}", operation_id = "cancel_job", responses(
    (status = 204, description = "cancelled (an ended job is left as is)"),
    (status = 404, description = "unknown job")))]
pub async fn delete(State(s): S, UrlPath(id): UrlPath<String>) -> StatusCode {
    if cancel(&s.rt, &id).await {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(lane: Option<Lane>) -> Arc<BgJob> {
        let req = serde_json::from_value(serde_json::json!({
            "kind": { "type": "Verify", "payload": { "info": { "video": [], "audio": [], "subtitles": [] } } },
            "media": { "mediaFileId": 1, "path": "/m/a.mkv" }
        }))
        .unwrap();
        queue(&mut Queue::default(), req, "d".into(), lane)
    }

    #[test]
    fn settled_info_shares_the_job_of_the_saved_one() {
        let key = |video: serde_json::Value| {
            let req = serde_json::from_value(serde_json::json!({
                "kind": { "type": "Sprite",
                    "info": { "video": [video], "audio": [], "subtitles": [] } },
                "media": { "mediaFileId": 1, "path": "/m/a.mkv" }
            }))
            .unwrap();
            dedupe_key(&req)
        };
        let saved = serde_json::json!({ "streamIndex": 0, "codec": "h264",
            "crop": { "width": 8, "height": 8, "x": 0, "y": 0 }, "cropStable": true });
        let settled = serde_json::json!({ "streamIndex": 0, "codec": "h264", "rotation": 90 });
        assert_eq!(key(saved), key(settled.clone()));
        let other = serde_json::json!({ "streamIndex": 1, "codec": "h264" });
        assert_ne!(key(other), key(settled));
    }

    #[test]
    fn cpu_only_work_leaves_a_gpu_lane_and_never_creates_one() {
        let j = job(Some(Lane::new("gpu0")));
        assert_eq!(j.lane_device().as_deref(), Some("gpu0"));
        j.enter_cpu_lane();
        assert_eq!(*j.lane.locked(), Some(Lane::cpu()));
        assert_eq!(j.lane_device(), Some(Lane::cpu().device));
        let unleased = job(None);
        unleased.enter_cpu_lane();
        assert_eq!(*unleased.lane.locked(), None);
    }

    #[test]
    fn a_raise_moves_the_priority_and_the_slot_rank() {
        let rt = Runtime::with_mapping("", "");
        let j = job(None);
        raise(&rt, rt.jobs.q.locked(), &j, JobPriority::High);
        assert_eq!(j.priority(), JobPriority::High);
        assert_eq!(j.slot_rank.load(Relaxed), 0);
    }

    #[tokio::test]
    async fn a_raised_lane_job_keeps_yielding_to_the_hold() {
        let rt = Runtime::with_mapping("", "");
        let j = job(Some(Lane::cpu()));
        let lane = j.lane.locked().clone().unwrap();
        let slot = rt.slots.optimize(lane, j.opt.clone()).await;
        raise(&rt, rt.jobs.q.locked(), &j, JobPriority::High);
        rt.slots.set_held(true, false);
        assert!(slot.preempted.borrow().is_some());
    }

    #[test]
    fn submit_checks_the_media_path_once_mapped() {
        let (from, to, path) = crate::runtime::FOREIGN;
        let rt = Runtime::with_mapping(from, to);
        let req = |p: &str| {
            let mut r = job(None).req.clone();
            r.media.path = p.into();
            r
        };
        assert!(check_media_path(&rt, &req(path)).is_ok());
        assert!(check_media_path(&rt, &req("x.mkv")).is_err());
        assert!(check_media_path(&Runtime::with_mapping(from, "rel"), &req(path)).is_err());
    }
}
