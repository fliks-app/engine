//! Sessions: the playback state a client holds, and the registry calls that open, find and end them.

use super::{
    HOLD_WINDOW_MS, Job, JobKind, OpenError, Reg, RungRefused, Runtime, kill_all, now_ms,
    take_orphans,
};
use crate::cache::{remove_dir, valid_owner};
use crate::lock::Locked;
use crate::nodes::NodeRef;
use crate::nodes::relocate::Relocation;
use fliks_engine_core::api::{
    DecideRequest, Decision, EngineConfig, EngineEvent, Hints, HwAccel, JobKind as ScanKind,
    JobRequest, JobResult, MEDIA_INFO_SCHEMA_VERSION, MediaInfo, MediaRef, OpenSessionRequest,
    OpenSessionResponse, PauseMode, PlayMethod, QualityCaps, SessionKind, SessionNode,
    SessionSnapshot, SourceScan, StreamingConfig,
};
use fliks_engine_core::jobs::subtitles::{BurnInSource, burn_in_filter};
use fliks_engine_core::ladder::bucket_resolution_height;
use fliks_engine_core::mp4::grid_segment_index;
use fliks_engine_core::session::{
    self as core_session, OwnerStream, SessionPlan, SessionVariant, Viewer, check_devices,
    live_session_expired, seconds_to_segment, session_key, session_to_evict, tombstone_revivable,
    transcode_fits, variant_hash,
};
use fliks_engine_core::session::{GuardVerdict, InitGuard};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

/// A session id: 32 lowercase hex.
pub(crate) fn valid_sid(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The owner's live sessions as the limits count them, `except` (a session being replaced or
/// re-kinded) left out.
fn owner_streams(
    reg: &Reg,
    owner: &str,
    except: Option<&str>,
    now: i64,
    lifetime: &fliks_engine_core::api::LifetimeConfig,
) -> Vec<OwnerStream> {
    reg.sessions
        .values()
        .filter(|s| s.owner.as_deref() == Some(owner) && except != Some(s.sid.as_str()))
        .filter_map(|s| {
            let m = s.m.locked();
            (!live_session_expired(m.last_beat_ms, s.pinned(), now, lifetime)).then(|| {
                OwnerStream {
                    sid: s.sid.clone(),
                    device_key: s.req.device_key.clone(),
                    pinned: s.pinned(),
                    opened_at_ms: s.opened_at_ms,
                    transcoding: m.kind == SessionKind::Transcode,
                }
            })
        })
        .collect()
}

/// Why `req`, a new session of `owner`, must not open: too many devices, or too many transcodes.
/// The session `req` replaces is not counted.
fn refusal(
    reg: &Reg,
    req: &OpenSessionRequest,
    transcodes: bool,
    owner: &str,
    now: i64,
    lifetime: &fliks_engine_core::api::LifetimeConfig,
) -> Option<OpenError> {
    if req.owner_limit.is_none() && req.transcode_limit.is_none() {
        return None;
    }
    let live = owner_streams(reg, owner, req.replaces.as_deref(), now, lifetime);
    let key = req.device_key.as_deref();
    if let (false, Some(limit)) = (req.pinned, req.owner_limit)
        && let Err(sessions) = check_devices(&live, key, limit)
    {
        return Some(OpenError::OwnerAtCapacity { limit, sessions });
    }
    match req.transcode_limit {
        Some(limit) if transcodes && !transcode_fits(&live, key, req.pinned, limit) => {
            Some(OpenError::TranscodeAtCapacity { limit })
        }
        _ => None,
    }
}

pub(super) struct SessionMut {
    pub(super) last_beat_ms: i64,
    position_s: f64,
    pub(super) state: String,
    pub(super) quality: Option<String>,
    pub(super) last_requested_segment: Option<u32>,
    last_segment_at_ms: Option<i64>,
    pub(super) served: Option<(String, HwAccel)>,
    /// Where its hardware runs land: kept while the device qualifies, so one rendition keeps one backend.
    pub(super) device: Option<String>,
    /// A hardware failure already retried on another device; cleared by a run that works.
    pub(super) hw_retried: bool,
    /// `release` finished its runs and now owns the removal of the sibling dirs.
    pub(super) released: bool,
    /// Bumped when a fallback rewrites the rung's init: playlists name it, so a reload refetches.
    pub(super) init_gen: u32,
    /// What the client plays now: an ABR switch moves a DirectStream session to a rung.
    pub(super) kind: SessionKind,
    /// The rung the client last requested; `None` until its first video request.
    pub(super) rung: Option<String>,
    /// When each rendition (`remux` or a rung) was last requested or prewarmed, in ms.
    pub(super) asked: HashMap<String, i64>,
    /// The node its runs are on; `None`: this engine.
    pub(super) node: Option<NodeRef>,
    /// A node open in flight: counted by the limits, absent from the lists.
    pub(super) reserved: bool,
    /// A pinned session whose node is lost, waiting to be placed again under its sid.
    pub(super) relocating: Option<Relocation>,
    /// The inits a pinned session served, to compare after a relocation or a hardware fallback.
    pub(super) guard: InitGuard,
    /// A heartbeat is on its way to the node.
    pub(super) beating: bool,
}

pub struct Session {
    pub sid: String,
    pub owner: Option<String>,
    pub media_file_id: u32,
    pub path: String,
    pub req: OpenSessionRequest,
    pub decision: Decision,
    pub streaming: StreamingConfig,
    pub config_revision: u32,
    pub plan: SessionPlan,
    /// Profile hash with the instance suffix of a concurrent playback.
    pub hash: String,
    pub opened_at_ms: i64,
    pub(super) m: Mutex<SessionMut>,
}

impl Session {
    /// The ffmpeg argv with the input options of a source read over HTTP (`inputUrl`), if it is one.
    pub(super) fn with_source(&self, argv: Vec<String>) -> Vec<String> {
        match &self.req.input_url {
            Some(url) => fliks_engine_core::jobs::optimize::http_input(
                argv,
                url,
                self.req.input_token.as_deref(),
            ),
            None => argv,
        }
    }

    /// Points a reservation at the node of the attempt in hand, with that attempt's own kind.
    fn place_on(&self, node: NodeRef, kind: SessionKind) {
        let mut m = self.m.locked();
        m.node = Some(node);
        m.kind = kind;
    }

    /// The session a node's answer makes of this reservation: its decision and hash, the
    /// reservation's owner, limits, age and position.
    pub(super) fn placed(
        &self,
        answer: &OpenSessionResponse,
        plan: SessionPlan,
        node: NodeRef,
        relocated: bool,
    ) -> Session {
        let m = self.m.locked();
        let mut guard = m.guard.clone();
        if relocated {
            guard.arm();
        }
        Session {
            sid: self.sid.clone(),
            owner: self.owner.clone(),
            media_file_id: self.media_file_id,
            path: self.path.clone(),
            req: self.req.clone(),
            hash: answer
                .profile_hash
                .clone()
                .unwrap_or_else(|| plan.profile_hash.clone()),
            decision: answer.decision.clone(),
            streaming: self.streaming.clone(),
            config_revision: self.config_revision,
            opened_at_ms: self.opened_at_ms,
            m: Mutex::new(SessionMut {
                last_beat_ms: m.last_beat_ms,
                position_s: m.position_s,
                state: m.state.clone(),
                quality: Some(answer.decision.response.quality.clone()),
                last_requested_segment: m.last_requested_segment,
                last_segment_at_ms: m.last_segment_at_ms,
                served: None,
                device: None,
                hw_retried: false,
                released: false,
                init_gen: 0,
                kind: plan.kind,
                rung: None,
                asked: HashMap::new(),
                node: Some(node),
                reserved: false,
                relocating: None,
                guard,
                beating: false,
            }),
            plan,
        }
    }

    /// Its node is lost and it is pinned: it keeps its sid, waits to be placed again, and stays
    /// counted against that node.
    pub(super) fn begin_relocation(&self, instance: Option<String>) {
        let mut m = self.m.locked();
        let lost_hw = m
            .served
            .as_ref()
            .map_or(self.decision.response.hw_accel, |(_, hw)| *hw);
        m.relocating = Some(Relocation {
            last: m.node.take(),
            instance,
            lost_hw,
            last_attempt_ms: None,
            in_flight: false,
            input_token: None,
        });
    }

    /// The state of the session this one replaces on a relocation: the init guard, the position
    /// and the segment last served.
    pub(super) fn inherit(&self, old: &Session, guard: InitGuard) {
        let o = old.m.locked();
        let mut m = self.m.locked();
        m.guard = guard;
        m.last_beat_ms = o.last_beat_ms;
        m.position_s = o.position_s;
        m.state.clone_from(&o.state);
        m.last_requested_segment = o.last_requested_segment;
    }

    /// A heartbeat starts its relay to the node: false while the last one is still in flight.
    pub(super) fn begin_beat(&self) -> bool {
        !std::mem::replace(&mut self.m.locked().beating, true)
    }

    pub(super) fn end_beat(&self) {
        self.m.locked().beating = false;
    }

    /// The inits the client holds, as guard keys.
    pub fn guard_keys(&self) -> Vec<String> {
        self.m.locked().guard.renditions()
    }

    /// The guard wants the init of `key` as it is now before letting its segments flow.
    pub fn guard_needs(&self, key: &str) -> bool {
        self.m.locked().guard.needs_current(key)
    }

    pub fn guard_verdict(&self, key: &str, current: &str) -> GuardVerdict {
        self.m.locked().guard.segment(key, current)
    }

    /// The client was served this init: it is what it holds.
    pub fn guard_record(&self, key: &str, digest: &str) {
        self.m.locked().guard.record(key, digest);
    }

    /// A run replaced the one the client's inits came from.
    pub fn guard_arm(&self) {
        self.m.locked().guard.arm();
    }

    /// Waiting to be placed again: its node is lost.
    pub fn relocating(&self) -> bool {
        self.m.locked().relocating.is_some()
    }

    /// The node it runs on, or the one it was lost with.
    pub fn node_id(&self) -> Option<String> {
        let m = self.m.locked();
        match (&m.node, &m.relocating) {
            (Some(n), _) => Some(n.id.clone()),
            (None, Some(r)) => r.last.as_ref().map(|n| n.id.clone()),
            _ => None,
        }
    }

    /// The node its copy of the session may still be on, to be told when the session ends.
    pub(super) fn node_to_clean(&self) -> Option<NodeRef> {
        let m = self.m.locked();
        m.node
            .clone()
            .or_else(|| m.relocating.as_ref().and_then(|r| r.last.clone()))
    }

    /// The bearer a `none` node reads this session's source with: its node's, or the one of the
    /// node a relocation is opening it on.
    pub fn input_token(&self) -> Option<String> {
        let m = self.m.locked();
        match (&m.node, &m.relocating) {
            (Some(n), _) => n.input_token.clone(),
            (None, Some(r)) => r.input_token.clone(),
            _ => None,
        }
    }

    /// The node its runs are on, if any.
    pub fn node(&self) -> Option<NodeRef> {
        self.m.locked().node.clone()
    }

    /// The device its hardware runs are placed on, once decided.
    pub fn device(&self) -> Option<String> {
        self.m.locked().device.clone()
    }

    pub(super) fn variant(&self, kind: JobKind) -> SessionVariant {
        match kind {
            JobKind::Main => SessionVariant::Main,
            JobKind::Early => SessionVariant::Early,
            JobKind::Remux => core_session::remux_variant_of(&self.req, &self.plan),
        }
    }

    /// Cache key of a run kind: the profile hash and its variant suffix.
    pub fn cache_hash(&self, kind: JobKind) -> String {
        variant_hash(&self.hash, &self.variant(kind))
    }

    pub fn key(&self, kind: JobKind) -> String {
        session_key(
            self.media_file_id,
            self.owner.as_deref(),
            &self.cache_hash(kind),
        )
    }

    pub fn job_key(&self) -> String {
        self.key(JobKind::Main)
    }

    /// The run key of one part of an item: each part has its own run and directory.
    pub fn item_key(&self, part: usize) -> String {
        session_key(
            self.media_file_id,
            self.owner.as_deref(),
            &format!("{}-p{part}", self.hash),
        )
    }

    pub fn served_kind(&self) -> SessionKind {
        self.m.locked().kind
    }

    /// The run snapshots and job commands follow: the remux one while the client plays it.
    pub fn primary_key(&self) -> String {
        if let Some(it) = &self.plan.item {
            let part = it.timeline.locate(self.position_s()).map_or(0, |l| l.part);
            return self.item_key(part);
        }
        self.key(if self.served_kind() == SessionKind::Remux {
            JobKind::Remux
        } else {
            JobKind::Main
        })
    }

    /// How many times a hardware fallback replaced the init this session's playlists point to.
    pub fn init_generation(&self) -> u32 {
        self.m.locked().init_gen
    }

    pub fn pinned(&self) -> bool {
        self.req.pinned
    }

    pub fn last_requested_segment(&self) -> Option<u32> {
        self.m.locked().last_requested_segment
    }

    pub fn position_s(&self) -> f64 {
        self.m.locked().position_s
    }

    pub(super) fn viewer(&self) -> Viewer {
        let m = self.m.locked();
        Viewer {
            position: m.position_s,
            last_requested_segment: m.last_requested_segment,
            pinned: self.req.pinned,
            paused: m.state == "paused",
        }
    }

    /// The viewer as part `part` of an item sees it: the part's own seconds and local segments.
    pub(super) fn part_viewer(&self, part: usize) -> Viewer {
        let v = self.viewer();
        let Some(span) = self
            .plan
            .item
            .as_ref()
            .and_then(|i| i.timeline.parts.get(part))
        else {
            return v;
        };
        Viewer {
            position: v.position - span.offset_s,
            last_requested_segment: v
                .last_requested_segment
                .and_then(|n| n.checked_sub(span.first_segment))
                .filter(|n| *n < span.segments),
            pinned: v.pinned,
            paused: v.paused,
        }
    }

    /// The resume floor of an init request: the job's start or the playhead's segment.
    /// [ts:modules/streaming/streaming.controller.ts:428-450]
    pub(super) fn resume_floor(&self, job: Option<&Job>) -> u32 {
        let pos = seconds_to_segment(
            self.position_s(),
            self.plan.segment_duration,
            self.plan.source_fps,
        );
        pos.max(job.map_or(0, |j| j.start_segment))
    }

    /// The resume floor of a remux run, on its keyframe grid when it has one.
    /// [ts:modules/streaming/streaming.controller.ts:428-450]
    pub(super) fn remux_floor(&self, job: Option<&Job>) -> u32 {
        let pos = match &self.plan.remux_grid {
            Some(g) => {
                grid_segment_index(&g.boundaries, self.position_s(), self.plan.timeline.origin)
                    as u32
            }
            None => seconds_to_segment(
                self.position_s(),
                self.plan.segment_duration,
                self.plan.source_fps,
            ),
        };
        pos.max(job.map_or(0, |j| j.start_segment))
    }
}

/// What a session is made of before it is registered.
pub(super) struct Admit {
    pub decision: Decision,
    pub plan: SessionPlan,
    pub device: Option<String>,
    pub node: Option<NodeRef>,
    pub reserved: bool,
    /// The caps of that node, counted again under the registry lock.
    pub caps: Option<NodeCaps>,
    /// A relocating session this one takes over under the same lock.
    pub takes_over: Option<TakeOver>,
}

/// The relocating session a new run of the front replaces, and the init guard it passes on.
pub(super) struct TakeOver {
    pub old: Arc<Session>,
    pub guard: InitGuard,
}

/// A node's admission caps (P7): `None` is no cap.
pub(super) struct NodeCaps {
    pub id: String,
    pub max_sessions: Option<u32>,
    pub max_transcodes: Option<u32>,
}

/// Live sessions placed on `node` and those of them that transcode, reservations included,
/// `except` left out.
pub(super) fn node_counts(
    reg: &Reg,
    node: &str,
    except: &[&str],
    now: i64,
    lifetime: &fliks_engine_core::api::LifetimeConfig,
) -> (u32, u32) {
    reg.sessions
        .values()
        .filter(|s| !except.contains(&s.sid.as_str()))
        .filter(|s| s.node_id().as_deref() == Some(node))
        .filter(|s| !live_session_expired(s.m.locked().last_beat_ms, s.pinned(), now, lifetime))
        .fold((0, 0), |(n, t), s| {
            (
                n + 1,
                t + u32::from(s.served_kind() == SessionKind::Transcode),
            )
        })
}

/// One more session of this kind would pass a cap of the node.
pub(super) fn node_full(
    reg: &Reg,
    caps: &NodeCaps,
    transcode: bool,
    except: &[&str],
    now: i64,
    lifetime: &fliks_engine_core::api::LifetimeConfig,
) -> bool {
    let (sessions, transcodes) = node_counts(reg, &caps.id, except, now, lifetime);
    caps.max_sessions.is_some_and(|m| sessions >= m)
        || (transcode && caps.max_transcodes.is_some_and(|m| transcodes >= m))
}

/// The sessions an open of `req` frees first: the one it replaces and the one the owner's cap
/// would evict. They no longer count against a node's caps for that open.
pub(super) fn displaced(
    reg: &Reg,
    req: &OpenSessionRequest,
    lifetime: &fliks_engine_core::api::LifetimeConfig,
) -> Vec<String> {
    let Some(owner) = req.owner_id.as_deref() else {
        return vec![];
    };
    let replaced = req
        .replaces
        .as_deref()
        .filter(|old| {
            reg.sessions
                .get(*old)
                .is_some_and(|s| s.owner.as_deref() == Some(owner))
        })
        .map(String::from);
    let own: Vec<(String, i64)> = reg
        .sessions
        .values()
        .filter(|s| s.owner.as_deref() == Some(owner))
        .filter(|s| replaced.as_deref() != Some(s.sid.as_str()))
        .map(|s| (s.sid.clone(), s.m.locked().last_beat_ms))
        .collect();
    let beats: Vec<i64> = own.iter().map(|o| o.1).collect();
    let evicted = session_to_evict(&beats, lifetime).map(|i| own[i].0.clone());
    replaced.into_iter().chain(evicted).collect()
}

pub(super) struct Admitted {
    pub session: Arc<Session>,
    /// The owner has another live session of this file.
    pub others: bool,
}

fn check_item_parts(req: &OpenSessionRequest, plan: &SessionPlan) -> Result<(), OpenError> {
    if plan.item.is_some()
        && let Some(i) = req
            .decide
            .media
            .parts
            .iter()
            .position(|p| p.duration_s() <= 0.0)
    {
        return Err(OpenError::BadRequest(format!(
            "parts[{i}]: an HLS item needs every part's duration (info.durationSeconds, or endS after startS)"
        )));
    }
    Ok(())
}

/// A 4K software conversion peaks near 700 MB, beside the host and one paused background run.
const UHD_CONVERSION_MEMORY: u64 = 1536 << 20;

fn fits_memory(info: &MediaInfo, memory: Option<u64>) -> bool {
    let uhd = info
        .video
        .first()
        .is_some_and(|v| bucket_resolution_height(v.width, v.height) > 1080);
    !uhd || memory.is_none_or(|m| m >= UHD_CONVERSION_MEMORY)
}

/// What an open's probe, scan and placement share, inside a host's 10 s control timeout.
pub(super) const OPEN_DEADLINE: Duration = Duration::from_secs(8);
/// The most one step takes of it; a scan still running leaves the uniform grid.
const OPEN_STEP_WAIT: Duration = Duration::from_secs(5);

impl Runtime {
    /// A remux freezes its keyframe grid at open: without the host's scan, the file is scanned first.
    pub async fn open(
        self: &Arc<Self>,
        mut req: OpenSessionRequest,
    ) -> Result<OpenSessionResponse, OpenError> {
        // The node listener's fields: a host never places a session by itself.
        (req.sid, req.fork_job, req.input_url, req.input_token) = (None, None, None, None);
        let deadline = std::time::Instant::now() + OPEN_DEADLINE;
        self.settle_open(&mut req, OPEN_STEP_WAIT).await;
        self.cap_conversion(&mut req)?;
        let scan_missing = req.decide.scan.is_none();
        let scan = if scan_missing && self.opens_remux(&req) {
            // Placing on a node keeps its share of the deadline.
            let nodes = self
                .config
                .locked()
                .as_ref()
                .is_some_and(|c| c.nodes.is_some());
            let reserve = if nodes {
                super::place::OPEN_BUDGET
            } else {
                Duration::ZERO
            };
            let left = (deadline - reserve).saturating_duration_since(std::time::Instant::now());
            self.scan_for_open(&req.decide, left.min(OPEN_STEP_WAIT))
                .await
        } else {
            None
        };
        if scan.is_some() {
            req.decide.scan.clone_from(&scan);
        }
        let mut open = self.place_open(req, deadline).await?;
        open.hints.scan_missing = scan_missing;
        open.scan = scan;
        Ok(open)
    }

    /// The request's info, settled from the file it opens (over HTTP on a node without it).
    pub(crate) async fn settle_open(&self, req: &mut OpenSessionRequest, within: Duration) {
        let url = req.input_url.clone();
        // Refused by `open_on_node` right after: never handed to ffprobe.
        if url.as_deref().is_some_and(|u| !u.starts_with("http")) {
            return;
        }
        // `check_paths` refuses a relative path later: ffprobe must not see it first.
        let mapped = self.map_absolute(&req.decide.media.path);
        let Some(input) = url.clone().or(mapped) else {
            return;
        };
        let token = req.input_token.clone();
        let source = |args| match &url {
            Some(url) => fliks_engine_core::jobs::optimize::http_input(args, url, token.as_deref()),
            None => args,
        };
        let info = &mut req.decide.info;
        crate::probe::settle(&self.ffprobe, info, &input, Some(within), source).await;
    }

    /// An open on the node listener: the front chose the sid and scanned the file (`decide.scan`),
    /// so nothing is scanned here.
    pub fn open_on_node(
        self: &Arc<Self>,
        mut req: OpenSessionRequest,
    ) -> Result<OpenSessionResponse, OpenError> {
        let bad = |m: &str| OpenError::BadRequest(m.into());
        if !req.sid.as_deref().is_some_and(valid_sid) {
            return Err(bad("sid: 32 lowercase hex"));
        }
        if let Some(url) = &req.input_url
            && !(url.starts_with("http://") || url.starts_with("https://"))
        {
            return Err(bad("inputUrl must be http(s)"));
        }
        if req
            .input_token
            .as_deref()
            .is_some_and(|t| !t.bytes().all(|b| b.is_ascii_graphic()))
        {
            return Err(bad("inputToken: printable ascii without spaces"));
        }
        self.cap_conversion(&mut req)?;
        let scan_missing = req.decide.scan.is_none();
        let mut open = self.open_now(req)?;
        open.hints.scan_missing = scan_missing;
        Ok(open)
    }

    /// Sets the caps of `req`; an open that would convert while conversions are off is refused.
    fn cap_conversion(&self, req: &mut OpenSessionRequest) -> Result<(), OpenError> {
        req.decide.caps = self.session_quality_caps(req);
        if req.decide.caps.conversion_off() {
            self.refuse_conversion(req)?;
        }
        Ok(())
    }

    fn session_quality_caps(&self, req: &OpenSessionRequest) -> QualityCaps {
        let config = self.config.locked().clone();
        QualityCaps {
            max_height: req.max_height,
            max_bitrate_bps: req.max_bitrate_bps,
            max_converted_height: config.and_then(|c| self.conversion_limit(&c, &req.decide.info)),
        }
    }

    /// The configured limit; off for a 4K source when only this machine's processor could convert
    /// it and its memory cannot hold the run.
    pub(crate) fn conversion_limit(&self, config: &EngineConfig, info: &MediaInfo) -> Option<u32> {
        if config.nodes.is_none() && !self.holds_conversion(info) {
            return Some(0);
        }
        config.streaming.conversion_limit(info)
    }

    /// Whether this machine can convert `info`: on a card, or with the memory its processor needs.
    fn holds_conversion(&self, info: &MediaInfo) -> bool {
        !self.gpu_candidates(None, None, |_| true).is_empty()
            || fits_memory(info, *self.memory_limit.locked())
    }

    /// For a session known to run here, nodes or not: the memory limit of `conversion_limit`.
    pub(super) fn cap_local_conversion(
        &self,
        req: &mut OpenSessionRequest,
    ) -> Result<(), OpenError> {
        if !self.holds_conversion(&req.decide.info) {
            req.decide.caps.max_converted_height = Some(0);
            self.refuse_conversion(req)?;
        }
        Ok(())
    }

    fn refuse_conversion(&self, req: &OpenSessionRequest) -> Result<(), OpenError> {
        let (Some(config), Some(first)) = (self.config.locked().clone(), self.caps()) else {
            return Ok(());
        };
        let (decision, ..) = self.decide_placed(&req.decide, &first, &config.streaming);
        match decision.response.play_method {
            PlayMethod::Transcode => Err(OpenError::VideoConversionOff),
            _ => Ok(()),
        }
    }

    /// Decides once per usable device, best first, with that device's own caps, and keeps the
    /// first decision whose video encode is hardware there; none: `first`'s caps, on the CPU.
    pub(crate) fn decide_placed(
        &self,
        req: &DecideRequest,
        first: &fliks_engine_core::api::HostCaps,
        streaming: &StreamingConfig,
    ) -> (Decision, fliks_engine_core::api::HostCaps, Option<String>) {
        let devices = self.gpu_candidates(None, None, |_| true);
        decide_on(&devices, first, req, streaming)
    }

    fn opens_remux(&self, req: &OpenSessionRequest) -> bool {
        let (Some(config), Some(first)) = (self.config.locked().clone(), self.caps()) else {
            return false;
        };
        let (decision, caps, _) = self.decide_placed(&req.decide, &first, &config.streaming);
        let plan = core_session::plan(req, &decision, &config.streaming, &caps);
        plan.kind == SessionKind::Remux && plan.item.is_none()
    }

    /// The file's `Scan` job (an identical one in flight is joined), urgent while waited on: if it
    /// ends within `wait`.
    async fn scan_for_open(
        self: &Arc<Self>,
        d: &DecideRequest,
        wait: Duration,
    ) -> Option<SourceScan> {
        let mut events = self.events.subscribe();
        let job = JobRequest {
            kind: ScanKind::Scan {
                info: d.info.clone(),
            },
            media: MediaRef {
                media_file_id: d.media.media_file_id,
                path: d.media.path.clone(),
            },
            priority: None,
            force: false,
        };
        let (id, _urgent) = crate::jobs::submit_urgent(self, job)
            .inspect_err(|e| tracing::warn!(path = d.media.path, "scan before a remux: {e}"))
            .ok()?;
        match tokio::time::timeout(wait, self.job_result(&mut events, &id)).await {
            Ok(Some(JobResult::Scan { scan })) => Some(scan),
            _ => None,
        }
    }

    /// The result of job `id`, once it ends; `events` subscribed before it was submitted.
    pub(crate) async fn job_result(
        &self,
        events: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
        id: &str,
    ) -> Option<JobResult> {
        loop {
            match events.recv().await {
                Ok(EngineEvent::BgJobDone { job_id, result, .. }) if job_id == id => {
                    return result;
                }
                Err(RecvError::Closed) => return None,
                // Events were dropped: the job's own state says whether it ended meanwhile.
                Err(RecvError::Lagged(_)) => match self.jobs.get(id).map(|j| j.snapshot()) {
                    Some(j) if !j.state.ended() => {}
                    j => return j.and_then(|j| j.result),
                },
                Ok(_) => {}
            }
        }
    }

    /// The cached ASS an embedded text burn-in renders from, written by the `SubtitleExtract` job.
    pub(super) fn burn_in_extract(&self, req: &OpenSessionRequest) -> Option<PathBuf> {
        let t = req.burn_in.as_ref()?.text.as_ref()?;
        if t.path.is_some() {
            return None;
        }
        let stream = req
            .decide
            .info
            .subtitles
            .get(t.ordinal? as usize)?
            .stream_index;
        let dir = self.cache.subtitles_dir(req.decide.media.media_file_id);
        Some(crate::jobs::subtitles::ass_path(&dir, stream))
    }

    /// Whether the burn-in's extract is there, waiting up to `wait` (`None`: until its job ends)
    /// for the one job shared by every run and session of the file, urgent while the session lives.
    pub(super) async fn burn_in_ready(
        self: &Arc<Self>,
        s: &Session,
        wait: Option<Duration>,
    ) -> Result<bool, String> {
        let Some(ass) = self.burn_in_extract(&s.req) else {
            return Ok(true);
        };
        if ass.exists() {
            self.burn_in_fonts(s, &ass).await;
            return Ok(true);
        }
        let mut events = self.events.subscribe();
        let d = &s.req.decide;
        let job = JobRequest {
            kind: ScanKind::SubtitleExtract {
                info: d.info.clone(),
            },
            media: MediaRef {
                media_file_id: d.media.media_file_id,
                path: d.media.path.clone(),
            },
            priority: None,
            force: false,
        };
        let (id, urgent) = crate::jobs::submit_urgent(self, job)?;
        // The player's retries leave gaps: the session is the waiter, not one request.
        let (rt, sid, job_id) = (self.clone(), s.sid.clone(), id.clone());
        tokio::spawn(async move {
            let running = |id: &str| rt.jobs.get(id).is_some_and(|j| !j.snapshot().state.ended());
            while rt.registered(&sid) && running(&job_id) {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            drop(urgent);
        });
        let done = self.job_result(&mut events, &id);
        let ended = match wait {
            Some(w) => tokio::time::timeout(w, done).await.is_ok(),
            None => {
                done.await;
                true
            }
        };
        if !ended {
            return Ok(false);
        }
        if !ass.exists() {
            return Err(format!("subtitle extract {id} wrote no {}", ass.display()));
        }
        self.burn_in_fonts(s, &ass).await;
        Ok(true)
    }

    /// The video's attachments in `fonts/` beside the extract, dumped once per file and published
    /// whole; without them libass falls back to the system fonts.
    async fn burn_in_fonts(&self, s: &Session, ass: &std::path::Path) {
        use crate::hw::ProcRunner;
        use fliks_engine_core::hw::{Runner, cmd};
        use fliks_engine_core::jobs::subtitles::{count_attachments, fonts_args, list_args};
        let Some(dir) = ass.parent() else { return };
        let fonts = crate::jobs::subtitles::fonts_dir(dir);
        let id = s.media_file_id;
        let done = || fonts.exists() || self.fonts_failed.locked().contains(&id);
        if done() {
            return;
        }
        let lock = self.lock_for(&format!("fonts:{id}"));
        let _held = lock.lock().await;
        if done() {
            return;
        }
        // Outside the capture queue: a header read, ahead of a waiting segment request.
        let run = |tool: &str, args: Vec<String>| {
            let runner = ProcRunner {
                ffmpeg: tool.into(),
            };
            async move { runner.run(&cmd(args, 30_000)).await }
        };
        let count = match s.req.decide.info.attachments {
            Some(n) => Some(n),
            None => {
                let out = run(&self.ffprobe, list_args(&s.path)).await;
                out.ok.then(|| count_attachments(&out.stdout))
            }
        };
        let tmp = dir.join(format!("fonts.{}", crate::random_hex(4)));
        let dumped = match count {
            Some(n) => {
                tokio::fs::create_dir_all(&tmp).await.is_ok()
                    && (n == 0 || {
                        let video = s.req.decide.info.video.first().map(|v| v.stream_index);
                        run(
                            &self.ffmpeg,
                            fonts_args(&s.path, &tmp.to_string_lossy(), n, video),
                        )
                    }
                    .await
                    .ok)
            }
            None => false,
        };
        if !(dumped && tokio::fs::rename(&tmp, &fonts).await.is_ok()) {
            tracing::warn!(file = id, "burn-in: attached fonts not dumped");
            let _ = tokio::fs::remove_dir_all(&tmp).await;
            self.fonts_failed.locked().insert(id);
        }
    }

    /// Every host path is absolute once mapped on this host; the burn-in paths are rewritten and its filter built.
    pub(super) fn check_paths(&self, req: &mut OpenSessionRequest) -> Result<(), OpenError> {
        // A session reading over `inputUrl` has no host path to map.
        if req.input_url.is_none()
            && (self.map_absolute(&req.decide.media.path).is_none()
                || req
                    .decide
                    .media
                    .parts
                    .iter()
                    .any(|p| self.map_absolute(&p.path).is_none()))
        {
            return Err(OpenError::BadRequest(
                "media.path and parts[].path must be absolute".into(),
            ));
        }
        let extract = self.burn_in_extract(req);
        let info = &req.decide.info;
        let format_start = info.format_start_seconds.unwrap_or(0.0);
        let fonts_dir = extract.as_ref().and_then(|p| p.parent()).map(|d| {
            crate::jobs::subtitles::fonts_dir(d)
                .to_string_lossy()
                .into_owned()
        });
        // `subtitles` on the video wrapped lines without spaces for any non-ASS track, with a
        // libass that can.
        let wrap_unicode = self.hw.snapshot().is_some_and(|h| h.subtitles_wrap_unicode)
            && req
                .burn_in
                .as_ref()
                .and_then(|b| b.text.as_ref()?.ordinal)
                .and_then(|o| info.subtitles.get(o as usize))
                .is_some_and(|t| !matches!(t.codec.as_str(), "ass" | "ssa"));
        // Text and external image burn-in read files by path: only a node that shares the paths can.
        if req.input_url.is_some()
            && req
                .burn_in
                .as_ref()
                .is_some_and(|b| b.text.is_some() || b.path.is_some())
        {
            return Err(OpenError::BadRequest(
                "burnIn.text and burnIn.path need a node that reads the same paths (no inputUrl)"
                    .into(),
            ));
        }
        if let Some(b) = req.burn_in.as_mut() {
            if let Some(p) = b.path.as_mut() {
                *p = self
                    .map_absolute(p)
                    .ok_or_else(|| OpenError::BadRequest("burnIn.path must be absolute".into()))?;
            }
            if let Some(t) = b.text.as_mut() {
                if let Some(p) = t.path.as_mut() {
                    *p = self.map_absolute(p).ok_or_else(|| {
                        OpenError::BadRequest("burnIn.text.path must be absolute".into())
                    })?;
                }
                if t.path.is_none() && t.ordinal.is_some() && extract.is_none() {
                    return Err(OpenError::BadRequest(
                        "burnIn.text.ordinal: no such subtitle in info".into(),
                    ));
                }
                // The extract's cues start at the container start, as ffmpeg shifts them.
                let src = match &t.path {
                    Some(p) => BurnInSource {
                        kind: b.kind,
                        subtitle_path: Some(p.clone()),
                        fonts_dir: None,
                        wrap_unicode: false,
                        cue_offset_seconds: t.cue_offset_s,
                    },
                    None => BurnInSource {
                        kind: b.kind,
                        subtitle_path: extract.map(|p| p.to_string_lossy().into_owned()),
                        fonts_dir,
                        wrap_unicode,
                        cue_offset_seconds: Some(format_start),
                    },
                };
                if let Some(f) = burn_in_filter(&src) {
                    b.filter = Some(f);
                }
            }
        }
        Ok(())
    }

    pub(super) fn open_now(
        self: &Arc<Self>,
        mut req: OpenSessionRequest,
    ) -> Result<OpenSessionResponse, OpenError> {
        let config = self.config.locked().clone().ok_or(OpenError::NoConfig)?;
        let first = self.caps().ok_or(OpenError::Detecting)?;
        self.check_owner(&req)?;
        self.check_paths(&mut req)?;
        self.cap_local_conversion(&mut req)?;
        let (decision, caps, device) = self.decide_placed(&req.decide, &first, &config.streaming);
        let plan = core_session::plan(&req, &decision, &config.streaming, &caps);
        check_item_parts(&req, &plan)?;
        let sid = req.sid.clone().unwrap_or_else(|| crate::random_hex(16));
        let session = self
            .admit(
                req,
                &sid,
                Admit {
                    decision: decision.clone(),
                    plan,
                    device,
                    node: None,
                    reserved: false,
                    caps: None,
                    takes_over: None,
                },
                &config,
            )?
            .session;
        self.events.emit(EngineEvent::SessionOpened {
            session: Box::new(self.snapshot(&session)),
        });
        if session.plan.item.is_some() {
            self.prewarm_item(&session, session.req.start_at_s.unwrap_or(0.0));
        } else if decision.response.play_method == PlayMethod::Transcode {
            // An `auto` session warms the rung the decision starts on.
            let asked = session.req.decide.selection.requested_quality.as_deref();
            let caps = session.req.decide.caps;
            // A pick above the conversion limit warms the rung served in its place.
            let q = asked
                .filter(|q| *q != "auto")
                .filter(|q| caps.max_converted_height.is_none() || caps.allows_quality(q))
                .unwrap_or(&decision.response.quality);
            self.prewarm(&session, Some(q), session.req.start_at_s);
        }
        let report = core_session::open_report(
            &session.req.decide,
            &decision,
            &config.streaming,
            &caps,
            session.req.burn_in.as_ref().map(|b| b.kind),
        );
        Ok(OpenSessionResponse {
            session_id: sid.clone(),
            profile_hash: (session.plan.kind != SessionKind::Directplay)
                .then(|| session.hash.clone()),
            play_path: core_session::play_path(&decision.response.play_url, &sid),
            hints: Hints {
                probe_stale: session
                    .req
                    .decide
                    .info
                    .schema_version
                    .is_none_or(|v| v < MEDIA_INFO_SCHEMA_VERSION),
                scan_missing: session.req.decide.scan.is_none(),
            },
            decision,
            scan: None,
            playback_clock_offset_s: Some(report.playback_clock_offset_s),
            tonemap_algo: report.tonemap_algo,
            tonemap_curve: report.tonemap_curve,
            qoe_pipeline: Some(report.qoe_pipeline),
        })
    }

    /// Moves a reservation to the next candidate node, unless that node filled up meanwhile.
    pub(super) fn repoint(
        &self,
        reservation: &Session,
        node: NodeRef,
        caps: &NodeCaps,
        kind: SessionKind,
    ) -> bool {
        let lifetime = self.lifetime();
        let reg = self.reg.locked();
        if node_full(
            &reg,
            caps,
            kind == SessionKind::Transcode,
            &[reservation.sid.as_str()],
            now_ms(),
            &lifetime,
        ) {
            return false;
        }
        reservation.place_on(node, kind);
        true
    }

    pub(super) fn check_owner(&self, req: &OpenSessionRequest) -> Result<(), OpenError> {
        if req.owner_id.as_deref().is_some_and(|o| !valid_owner(o)) {
            return Err(OpenError::BadRequest(
                "ownerId: [A-Za-z0-9_.-]{1,64}".into(),
            ));
        }
        Ok(())
    }

    /// Registers the session `a` describes under the registry lock: the owner's limits, the
    /// session it replaces, the owner's oldest one when over the cap, and the job-key suffix of a
    /// concurrent playback. The replaced and evicted sessions end here.
    pub(super) fn admit(
        self: &Arc<Self>,
        req: OpenSessionRequest,
        sid: &str,
        a: Admit,
        config: &Arc<fliks_engine_core::api::EngineConfig>,
    ) -> Result<Admitted, OpenError> {
        let Admit {
            decision,
            plan,
            device,
            node,
            reserved,
            caps,
            takes_over,
        } = a;
        let now = now_ms();
        let lifetime = config.lifetime.clone();
        let owner = req.owner_id.clone();
        let file = req.decide.media.media_file_id;
        let mut evicted = None;
        let mut replaced = None;
        let mut ended: Vec<Arc<Session>> = vec![];
        let (session, orphans) = 'locked: {
            let mut reg = self.reg.locked();
            // The relocating session leaves before the limits count, and comes back on a refusal.
            if let Some(t) = &takes_over {
                if !reg
                    .sessions
                    .get(sid)
                    .is_some_and(|s| Arc::ptr_eq(s, &t.old))
                {
                    break 'locked (Err(OpenError::Revoked), vec![]);
                }
                reg.sessions.remove(sid);
            }
            let restore = |reg: &mut Reg| {
                if let Some(t) = &takes_over {
                    reg.sessions.insert(sid.into(), t.old.clone());
                }
            };
            if req.sid.is_some()
                && (reg.sessions.contains_key(sid) || reg.tombstones.contains_key(sid))
            {
                restore(&mut reg);
                break 'locked (Err(OpenError::SessionExists), vec![]);
            }
            if let Some(e) = owner.as_deref().and_then(|o| {
                refusal(
                    &reg,
                    &req,
                    plan.kind == SessionKind::Transcode,
                    o,
                    now,
                    &lifetime,
                )
            }) {
                restore(&mut reg);
                let orphans = take_orphans(&mut reg, now_ms());
                break 'locked (Err(e), orphans);
            }
            if let Some(c) = &caps {
                let freed = displaced(&reg, &req, &lifetime);
                let freed: Vec<&str> = freed.iter().map(String::as_str).collect();
                let transcode = plan.kind == SessionKind::Transcode;
                if node_full(&reg, c, transcode, &freed, now, &lifetime) {
                    restore(&mut reg);
                    break 'locked (Err(OpenError::NodeFull), vec![]);
                }
            }
            if let (Some(old), Some(_)) = (req.replaces.as_deref(), owner.as_ref()) {
                let mine = |s: &Arc<Session>| s.owner == owner;
                if reg.sessions.get(old).is_some_and(mine) {
                    ended.extend(reg.sessions.remove(old));
                    replaced = Some(old.to_string());
                }
                // The host already heard an expired sid end: it only must not come back.
                if reg.tombstones.get(old).is_some_and(mine) {
                    ended.extend(reg.tombstones.remove(old));
                }
            }
            let live = |s: &Arc<Session>| {
                !live_session_expired(s.m.locked().last_beat_ms, s.pinned(), now, &lifetime)
            };
            // Another live session of the owner on this file, wherever it runs: a node suffixes
            // its job key on the front's word.
            let others = reg
                .sessions
                .values()
                .any(|s| s.owner == owner && s.media_file_id == file && live(s));
            // [ts:modules/streaming/live-session.service.ts:409-432]
            let sibling = req.fork_job == Some(true)
                || reg.sessions.values().any(|s| {
                    s.owner == owner
                        && s.media_file_id == file
                        && s.node().is_none()
                        && s.plan.profile_hash == plan.profile_hash
                        && live(s)
                });
            let hash = if sibling && node.is_none() {
                let alnum: String = sid
                    .chars()
                    .filter(char::is_ascii_alphanumeric)
                    .take(8)
                    .collect();
                format!("{}~i{alnum}", plan.profile_hash)
            } else {
                plan.profile_hash.clone()
            };
            if owner.is_some() {
                let own: Vec<(String, i64)> = reg
                    .sessions
                    .values()
                    .filter(|s| s.owner == owner)
                    .map(|s| (s.sid.clone(), s.m.locked().last_beat_ms))
                    .collect();
                let beats: Vec<i64> = own.iter().map(|o| o.1).collect();
                if let Some(i) = session_to_evict(&beats, &lifetime) {
                    ended.extend(reg.sessions.remove(&own[i].0));
                    evicted = Some(own[i].0.clone());
                }
            }
            let s = Arc::new(Session {
                sid: sid.into(),
                owner: owner.clone(),
                media_file_id: file,
                path: req
                    .input_url
                    .clone()
                    .unwrap_or_else(|| self.map_media_path(&req.decide.media.path)),
                decision: decision.clone(),
                streaming: config.streaming.clone(),
                config_revision: config.revision,
                hash,
                opened_at_ms: now,
                m: Mutex::new(SessionMut {
                    last_beat_ms: now,
                    position_s: req.start_at_s.unwrap_or(0.0),
                    state: "opened".into(),
                    quality: Some(decision.response.quality.clone()),
                    last_requested_segment: None,
                    last_segment_at_ms: None,
                    served: None,
                    device,
                    hw_retried: false,
                    released: false,
                    init_gen: 0,
                    kind: plan.kind,
                    rung: None,
                    asked: HashMap::new(),
                    node,
                    reserved,
                    relocating: None,
                    guard: InitGuard::default(),
                    beating: false,
                }),
                plan,
                req,
            });
            if let Some(t) = takes_over {
                s.inherit(&t.old, t.guard);
            }
            reg.sessions.insert(sid.into(), s.clone());
            (Ok((s, others)), take_orphans(&mut reg, now_ms()))
        };
        self.refresh_hold();
        if !orphans.is_empty() || !ended.is_empty() {
            let rt = self.clone();
            tokio::spawn(async move { rt.release(orphans, ended).await });
        }
        if let Some(r) = replaced {
            self.events.emit(EngineEvent::SessionEnded {
                session_id: r,
                reason: "replaced".into(),
            });
        }
        let (session, others) = session?;
        if let Some(e) = evicted {
            self.events.emit(EngineEvent::SessionEnded {
                session_id: e,
                reason: "evicted".into(),
            });
        }
        Ok(Admitted { session, others })
    }

    /// Warms the pinned rung at the resume segment. [ts:modules/streaming/streaming.controller.ts:612-690]
    pub fn prewarm(
        self: &Arc<Self>,
        s: &Arc<Session>,
        start_quality: Option<&str>,
        start_at: Option<f64>,
    ) {
        let Some(q) = start_quality.filter(|q| !matches!(*q, "" | "auto" | "remux" | "original"))
        else {
            return;
        };
        if s.plan.kind != SessionKind::Transcode {
            return;
        }
        let v = s.req.decide.info.video.first();
        let (w, h) = core_session::rung_source_size(v);
        let quality = fliks_engine_core::hls::pinned_rung_name(q, w, h, s.decision.use_hdr_ladder);
        if !core_session::is_valid_quality(&quality) || !s.req.decide.caps.allows_quality(&quality)
        {
            return;
        }
        let start = seconds_to_segment(
            start_at.unwrap_or(0.0),
            s.plan.segment_duration,
            s.plan.source_fps,
        );
        self.note_prewarm(s, &quality);
        let (rt, s) = (self.clone(), s.clone());
        tokio::spawn(async move {
            let key = s.job_key();
            if rt.job(&key).is_some_and(|j| j.producing()) {
                return;
            }
            if let Err(e) = rt.burn_in_ready(&s, None).await {
                tracing::error!(key, "burn-in: {e}");
                return;
            }
            // Players that fetch seg-0 on a load-then-seek get it from the early companion.
            if start > 0 && s.plan.probes_seg_zero {
                rt.early_job(&s, &quality).await;
            }
            let lock = rt.lock_for(&key);
            let _g = rt.lock_settled(&lock, &key).await;
            let prev = rt.job(&key);
            if prev.as_ref().is_none_or(|j| !j.producing()) {
                let (hw, restarts) = (
                    rt.run_hw(prev.as_deref()),
                    prev.map_or(0, |j| j.restarts + 1),
                );
                rt.spawn_job(&s, &quality, start, hw, restarts, JobKind::Main, None)
                    .await;
            }
        });
    }

    pub fn job(&self, key: &str) -> Option<Arc<Job>> {
        self.reg.locked().jobs.get(key).cloned()
    }

    /// A live session, never a tombstone.
    pub fn peek(&self, sid: &str) -> Option<Arc<Session>> {
        self.reg.locked().sessions.get(sid).cloned()
    }

    /// A session, and whether it is a tombstone still within the revive window (left buried).
    pub fn lookup(&self, sid: &str) -> Option<(Arc<Session>, bool)> {
        let reg = self.reg.locked();
        if let Some(s) = reg.sessions.get(sid) {
            return Some((s.clone(), false));
        }
        let buried = reg.tombstones.get(sid)?;
        let lifetime = &self.current_config().lifetime;
        tombstone_revivable(
            buried.m.locked().last_beat_ms,
            now_ms(),
            buried.pinned(),
            lifetime,
        )
        .then(|| (buried.clone(), true))
    }

    /// Brings a tombstone back to life and tells the host, which saw it end.
    pub fn revive(&self, s: &Arc<Session>) {
        let revived = {
            let mut reg = self.reg.locked();
            let buried = reg.tombstones.remove(&s.sid);
            buried.is_some_and(|b| reg.sessions.insert(s.sid.clone(), b).is_none())
        };
        if revived {
            tracing::info!(sid = s.sid, "revived a session");
            self.events.emit(EngineEvent::SessionOpened {
                session: Box::new(self.snapshot(s)),
            });
        }
    }

    /// The owner's most recently active session of a file (requests without a sid).
    pub fn current_session(&self, owner: Option<&str>, file: u32) -> Option<Arc<Session>> {
        let reg = self.reg.locked();
        reg.sessions
            .values()
            .filter(|s| s.owner.as_deref() == owner && s.media_file_id == file)
            .filter(|s| !s.m.locked().reserved)
            .max_by_key(|s| s.m.locked().last_beat_ms)
            .cloned()
    }

    pub fn touch(&self, s: &Session, segment: Option<u32>) {
        {
            let mut m = s.m.locked();
            m.last_beat_ms = now_ms();
            if let Some(n) = segment {
                m.last_requested_segment = Some(n);
                m.last_segment_at_ms = Some(m.last_beat_ms);
            }
        }
        self.refresh_hold();
    }

    /// Whether a live video session reads this engine's library: the slots hold the background
    /// work (and pause or restart an optimization) while one does, and release it once none beat.
    pub fn refresh_hold(&self) {
        let now = now_ms();
        let restart = self.optimize_pause() == PauseMode::Restart;
        let reg = self.reg.locked();
        let held = reg.sessions.values().any(|s| holds_background(s, now));
        // Under the registry guard: two refreshes cannot land out of order.
        self.slots.set_held(held, restart);
    }

    /// Makes every session's last beat `ms` older, for tests of the hold window.
    pub fn age_beats(&self, ms: i64) {
        for s in self.reg.locked().sessions.values() {
            s.m.locked().last_beat_ms -= ms;
        }
    }

    pub fn heartbeat(&self, s: &Session, hb: &fliks_engine_core::api::HeartbeatRequest) {
        let mut m = s.m.locked();
        m.last_beat_ms = now_ms();
        if let Some(p) = hb.position_s.filter(|p| p.is_finite()) {
            m.position_s = p;
        }
        if let Some(st) = &hb.state {
            m.state = st.clone();
        }
        drop(m);
        self.refresh_hold();
    }

    /// Refuses a rendition above the session's caps: the remux of a source over them, or a rung.
    pub fn check_quality(&self, s: &Session, rung: &str) -> Result<(), RungRefused> {
        let caps = &s.req.decide.caps;
        let over = if rung == "remux" {
            caps.exceeded_by(&s.decision.response.source)
        } else {
            !caps.allows_quality(rung)
        };
        if over {
            return Err(RungRefused::AboveCaps);
        }
        Ok(())
    }

    /// A video request names what the client plays: the remux variant or a rung. A rung that
    /// would turn the session into a transcode past the owner's limit is refused.
    /// [ts:modules/streaming/streaming.controller.ts:2274-2282]
    pub fn note_kind(&self, s: &Session, rung: &str) -> Result<(), RungRefused> {
        self.check_quality(s, rung)?;
        let becomes_transcode = rung != "remux" && s.m.locked().kind != SessionKind::Transcode;
        // Held to the write below: two sessions of an owner cannot both pass the check.
        let reg = self.reg.locked();
        if let (Some(limit), Some(owner)) = (s.req.transcode_limit, s.owner.as_deref())
            && becomes_transcode
        {
            let live = owner_streams(
                &reg,
                owner,
                Some(&s.sid),
                now_ms(),
                &self.current_config().lifetime,
            );
            if !transcode_fits(&live, s.req.device_key.as_deref(), s.pinned(), limit) {
                return Err(RungRefused::TranscodeAtCapacity { limit });
            }
        }
        let mut m = s.m.locked();
        m.asked.insert(rung.into(), now_ms());
        if rung == "remux" {
            m.kind = SessionKind::Remux;
        } else {
            m.kind = SessionKind::Transcode;
            m.rung = Some(rung.into());
        }
        Ok(())
    }

    /// A prewarm keeps its run for the grace window without making it the one the client plays.
    pub(super) fn note_prewarm(&self, s: &Session, rendition: &str) {
        s.m.locked().asked.insert(rendition.into(), now_ms());
    }

    /// Notes the rung and hardware a segment came from; a change is a `PipelineChanged`.
    pub fn note_served(&self, s: &Session, quality: &str, hw: HwAccel) {
        let changed = {
            let mut m = s.m.locked();
            let now = (quality.to_string(), hw);
            let changed = m.served.as_ref() != Some(&now);
            m.served = Some(now);
            m.quality = Some(quality.into());
            changed
        };
        if changed {
            self.events.emit(EngineEvent::PipelineChanged {
                session_id: s.sid.clone(),
                quality: quality.into(),
                hw_accel: hw,
            });
        }
    }

    pub fn snapshot(&self, s: &Session) -> SessionSnapshot {
        let node = s.node();
        let job = match &node {
            // A placed session's run is the node's: its stats as of the last poll.
            Some(n) => self.nodes.job_stats(&n.id, &s.sid),
            None => self.job(&s.primary_key()).map(|j| j.stats()),
        };
        let m = s.m.locked();
        SessionSnapshot {
            session_id: s.sid.clone(),
            owner_id: s.owner.clone(),
            media_file_id: s.media_file_id,
            profile_hash: (s.plan.kind != SessionKind::Directplay).then(|| s.hash.clone()),
            kind: m.kind,
            quality: m.quality.clone(),
            client: s.req.client.clone(),
            tags: s.req.tags.clone(),
            opened_at_ms: s.opened_at_ms as f64,
            last_beat_ms: m.last_beat_ms as f64,
            last_segment_at_ms: m.last_segment_at_ms.map(|t| t as f64),
            position_s: m.position_s,
            state: m.state.clone(),
            pinned: s.req.pinned,
            config_revision: s.config_revision,
            decision: s.decision.clone(),
            job,
            node: m.node.as_ref().map(|n| SessionNode {
                id: n.id.clone(),
                name: n.name.clone(),
                device: n.device.clone(),
            }),
            bytes_served: self.egress.served(&s.sid),
        }
    }

    pub fn list(&self, owner: Option<&str>, file: Option<u32>) -> Vec<SessionSnapshot> {
        let sessions: Vec<Arc<Session>> = {
            let reg = self.reg.locked();
            reg.sessions.values().cloned().collect()
        };
        let mut out: Vec<SessionSnapshot> = sessions
            .iter()
            .filter(|s| !s.m.locked().reserved)
            .filter(|s| owner.is_none_or(|o| s.owner.as_deref() == Some(o)))
            .filter(|s| file.is_none_or(|f| s.media_file_id == f))
            .map(|s| self.snapshot(s))
            .collect();
        out.sort_by(|a, b| a.opened_at_ms.total_cmp(&b.opened_at_ms));
        out
    }

    /// Idempotent; jobs no other session owns stop before it returns. [ts:modules/streaming/live-session.service.ts:553-558]
    pub async fn stop(&self, sid: &str, reason: &str) -> bool {
        let (known, gone, orphans) = {
            let mut reg = self.reg.locked();
            let mut gone: Vec<Arc<Session>> = reg.sessions.remove(sid).into_iter().collect();
            gone.extend(reg.tombstones.remove(sid));
            (!gone.is_empty(), gone, take_orphans(&mut reg, now_ms()))
        };
        if known {
            self.events.emit(EngineEvent::SessionEnded {
                session_id: sid.into(),
                reason: reason.into(),
            });
        }
        self.release(orphans, gone).await;
        known
    }

    /// Sessions matching every given filter go, with their jobs and resolver answers.
    pub async fn revoke(&self, owner: Option<&str>, files: &[u32]) -> u32 {
        let matches = |s: &Session| {
            owner.is_none_or(|o| s.owner.as_deref() == Some(o))
                && (files.is_empty() || files.contains(&s.media_file_id))
        };
        let (gone, orphans) = {
            let mut reg = self.reg.locked();
            let gone: Vec<Arc<Session>> = reg
                .sessions
                .values()
                .filter(|s| matches(s))
                .cloned()
                .collect();
            reg.sessions.retain(|_, s| !matches(s));
            reg.tombstones.retain(|_, s| !matches(s));
            (gone, take_orphans(&mut reg, now_ms()))
        };
        self.resolver.purge(owner, files);
        self.release(orphans, gone.clone()).await;
        for s in &gone {
            self.events.emit(EngineEvent::SessionEnded {
                session_id: s.sid.clone(),
                reason: "revoked".into(),
            });
        }
        // Live viewers belong to no media file: only an owner-wide revoke reaches them.
        let live = match owner {
            Some(o) if files.is_empty() => self.live.revoke(self, o),
            _ => 0,
        };
        gone.len() as u32 + live
    }

    /// Rescan or deletion: every job of the file dies, its cache and sprite go; sessions stay.
    pub async fn invalidate(self: &Arc<Self>, file: u32) -> (u32, u32) {
        let background = crate::jobs::cancel_file(self, file).await;
        let jobs: Vec<Arc<Job>> = {
            let mut reg = self.reg.locked();
            let keys: Vec<String> = reg
                .jobs
                .iter()
                .filter(|(_, j)| j.media_file_id == file)
                .map(|(k, _)| k.clone())
                .collect();
            keys.iter().filter_map(|k| reg.jobs.remove(k)).collect()
        };
        kill_all(jobs.clone()).await;
        self.resolver.purge(None, &[file]);
        self.fonts_failed.locked().remove(&file);
        self.extracts_failed.locked().retain(|(f, _), _| *f != file);
        let entries = self.scan_cache().await;
        let mut removed = 0;
        for e in entries.iter().filter(|e| e.media_file_id == file) {
            let dir = e.dir.clone();
            let _ = tokio::task::spawn_blocking(move || remove_dir(&dir)).await;
            removed += 1;
        }
        let dirs = [
            self.cache.subtitles_dir(file),
            self.cache.sprite_dir(file),
            self.cache.cover_dir(file),
            self.cache.still_dir(file),
        ];
        let _ = tokio::task::spawn_blocking(move || dirs.iter().for_each(|d| remove_dir(d))).await;
        (jobs.len() as u32 + background, removed)
    }

    /// Stops the runs no session serves, then clears the cache a sibling-instance session kept
    /// to itself (`~i` hash): nothing else can reach it.
    pub(super) async fn release(&self, orphans: Vec<Arc<Job>>, ended: Vec<Arc<Session>>) {
        self.refresh_hold();
        // A session dropped for good leaves its node too, without waiting for it.
        for s in &ended {
            if let Some(n) = s.node_to_clean() {
                self.nodes.delete_session(&n.id, &s.sid);
            }
        }
        let cache = self.cache.clone();
        // Detached so a cancelled caller (request timeout) does not skip the removal.
        let _ = tokio::spawn(async move {
            kill_all(orphans).await;
            ended.iter().for_each(|s| s.m.locked().released = true);
            let mut dirs: Vec<_> = ended
                .iter()
                .flat_map(|s| instance_dirs(&cache, s))
                .collect();
            dirs.sort();
            dirs.dedup();
            if !dirs.is_empty() {
                let _ =
                    tokio::task::spawn_blocking(move || dirs.iter().for_each(|d| remove_dir(d)))
                        .await;
            }
        })
        .await;
    }

    pub async fn pause_job(&self, s: &Session, pause: bool) -> bool {
        if let Some(n) = s.node() {
            return self.nodes.command(&n.id, &s.sid, pause).await;
        }
        match self.job(&s.primary_key()) {
            Some(j) => j.pause(self.pause_capability(), pause).await,
            None => false,
        }
    }
}

/// The cache dirs a sibling-instance session (`~i` hash) kept to itself; none for other sessions.
pub(super) fn instance_dirs(cache: &crate::cache::Cache, s: &Session) -> Vec<std::path::PathBuf> {
    if !s.hash.contains("~i") {
        return vec![];
    }
    [JobKind::Main, JobKind::Early, JobKind::Remux]
        .map(|k| cache.entry_dir(s.owner.as_deref(), s.media_file_id, &s.cache_hash(k)))
        .into()
}

/// A video session of this engine's own library, playing or about to: audio items and sessions
/// placed on a node read no disk here, and a paused, ended or silent one stops holding.
fn holds_background(s: &Session, now: i64) -> bool {
    let m = s.m.locked();
    s.plan.item.is_none()
        && !s.req.decide.info.video.is_empty()
        && m.node.is_none()
        && now - m.last_beat_ms < HOLD_WINDOW_MS
        && !s.pinned()
        && !matches!(m.state.as_str(), "paused" | "ended" | "error" | "idle")
}

/// The decision of the first of `devices` that encodes in hardware, with its caps and id.
pub(super) fn decide_on(
    devices: &[crate::hw::HwDevice],
    first: &fliks_engine_core::api::HostCaps,
    req: &DecideRequest,
    streaming: &StreamingConfig,
) -> (Decision, fliks_engine_core::api::HostCaps, Option<String>) {
    for d in devices {
        let caps = d.detected.host_caps();
        let decision = fliks_engine_core::decide::decide(req, &caps, streaming);
        if decision.response.hw_accel != HwAccel::None {
            return (decision, caps, Some(d.id.clone()));
        }
    }
    let decision = fliks_engine_core::decide::decide(req, first, streaming);
    (decision, first.clone(), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hw::HwDevice;
    use fliks_engine_core::api::HostCaps;
    use fliks_engine_core::hw::Detected;

    const FIXTURE: &str =
        include_str!("../../../../fixtures/decide/web-chrome-hevc-hdr10-mkv-nvenc-auto.json");

    #[test]
    fn a_4k_source_needs_memory_to_be_converted() {
        let fixture: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        let mut req: DecideRequest = serde_json::from_value(fixture["input"].clone()).unwrap();
        let mut fits = |height, memory: Option<u64>| {
            let v = &mut req.info.video[0];
            (v.width, v.height) = (Some(height * 16 / 9), Some(height));
            fits_memory(&req.info, memory.map(|m| m << 20))
        };
        assert!(!fits(2160, Some(991)), "half of a 2 GB box");
        assert!(fits(1080, Some(991)));
        assert!(fits(2160, Some(1983)));
        assert!(fits(2160, None));
    }

    fn device(id: &str, caps: &HostCaps) -> HwDevice {
        HwDevice {
            id: id.into(),
            render_node: format!("/dev/dri/{id}"),
            name: None,
            kind: None,
            cuda_index: None,
            detected: Detected {
                hw_accel: caps.hw_accel,
                platform: caps.platform,
                libfdk_aac: false,
                vaapi_writes_hdr_metadata: false,
                probes: caps.probes.clone(),
                encoders: vec![],
                decoders: vec![],
                disabled_encoders: caps.disabled_encoders.clone(),
                disabled_decoders: caps.disabled_decoders.clone(),
                rejected: vec![],
            },
        }
    }

    #[test]
    fn an_av1_only_client_gets_the_device_that_encodes_av1() {
        let f: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        let mut req: DecideRequest = serde_json::from_value(f["input"].clone()).unwrap();
        for p in &mut req.device.direct_play_profiles {
            p.video_codecs = vec!["av1".into()];
        }
        let streaming: StreamingConfig = serde_json::from_value(f["config"].clone()).unwrap();
        let nvenc: HostCaps = serde_json::from_value(f["hostCaps"].clone()).unwrap();
        let mut vaapi = nvenc.clone();
        vaapi.hw_accel = HwAccel::Vaapi;
        vaapi.disabled_encoders = ["av1_vaapi", "av1_vaapi_hdr10", "av1_vaapi_hlg"]
            .map(String::from)
            .to_vec();
        let devices = [device("gpu0", &vaapi), device("gpu1", &nvenc)];
        let (d, caps, on) = decide_on(&devices, &vaapi, &req, &streaming);
        assert_eq!(on.as_deref(), Some("gpu1"));
        assert_eq!(caps.hw_accel, HwAccel::Nvenc);
        assert_eq!(d.response.output_video_codec, "av1");
        assert_eq!(d.response.hw_accel, HwAccel::Nvenc);
    }

    #[test]
    fn open_checks_every_path_once_mapped() {
        let (from, to, path) = crate::runtime::FOREIGN;
        let rt = Runtime::with_mapping(from, to);
        let f: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        let req = |media: &str, burn: &str| -> OpenSessionRequest {
            let mut decide = f["input"].clone();
            decide["media"]["path"] = media.into();
            serde_json::from_value(serde_json::json!({
                "decide": decide,
                "burnIn": { "type": "image", "path": burn }
            }))
            .unwrap()
        };
        let mut ok = req(path, path);
        rt.check_paths(&mut ok).unwrap();
        assert_eq!(ok.burn_in.unwrap().path.unwrap(), format!("{to}/x.mkv"));
        assert!(rt.check_paths(&mut req("x.mkv", path)).is_err());
        assert!(rt.check_paths(&mut req(path, "x.sup")).is_err());
    }

    #[test]
    fn open_builds_the_burn_in_filter_from_the_mapped_source() {
        let (from, to, path) = crate::runtime::FOREIGN;
        let rt = Runtime::with_mapping(from, to);
        let f: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        let mut decide = f["input"].clone();
        decide["media"]["path"] = path.into();
        let req = |text: serde_json::Value| -> OpenSessionRequest {
            serde_json::from_value(serde_json::json!({
                "decide": decide.clone(),
                "burnIn": { "type": "text", "filter": "sent", "text": text }
            }))
            .unwrap()
        };
        let mut a = req(serde_json::json!({ "path": path, "cueOffsetS": 1.5 }));
        rt.check_paths(&mut a).unwrap();
        let sub = format!("{to}/x.mkv");
        // The filter escapes a Windows drive path (`:` and `\`).
        let esc = if cfg!(windows) {
            r"D\:\\media/x.mkv".to_string()
        } else {
            sub.clone()
        };
        let b = a.burn_in.unwrap();
        assert_eq!(b.text.unwrap().path.unwrap(), sub);
        assert_eq!(
            b.filter.unwrap(),
            format!("setpts=PTS-1.5/TB,subtitles='{esc}',setpts=PTS+1.5/TB")
        );
        // An embedded track renders the extract of its stream (20), never the whole video.
        let mut e = req(serde_json::json!({ "ordinal": 0 }));
        rt.check_paths(&mut e).unwrap();
        let f = e.burn_in.unwrap().filter.unwrap();
        // No detected ffmpeg here, so no `wrap_unicode`: `runtime_watchdog` covers it.
        assert!(
            f.starts_with("ass='") && f.contains("20.ass':fontsdir='") && f.ends_with("fonts'"),
            "{f}"
        );
        assert_eq!(
            rt.burn_in_extract(&req(serde_json::json!({ "ordinal": 0 }))),
            Some(rt.cache.subtitles_dir(1).join("20.ass"))
        );
        assert!(
            rt.check_paths(&mut req(serde_json::json!({ "ordinal": 2 })))
                .is_err()
        );
        assert!(
            rt.check_paths(&mut req(serde_json::json!({ "path": "x.srt" })))
                .is_err()
        );
    }
}
