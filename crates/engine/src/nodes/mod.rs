//! The front's registry of playback nodes: one link per member of `EngineConfig.nodes` that dials the
//! node, checks its version, projects the config onto it (P13), polls its load every 5 s and keeps
//! its state (P16, P18-P20). Spec: `docs/spec/nodes.md`.
mod client;
mod events;
pub(crate) mod proxy;
pub(crate) mod relocate;

use crate::AppState;
use crate::events::Events;
use crate::lock::Locked;
use crate::runtime::{Runtime, now_ms};
use axum::{Json, extract::State};
pub(crate) use client::{CallError, Held, NodeClient};
use fliks_engine_core::api::{
    EngineConfig, EngineEvent, JobStats, LifetimeConfig, NodeCpuStatus, NodeDeviceStatus, NodeLoad,
    NodeMember, NodeState, NodeStatus, NodeUpdate, NodeUpdateState, PROTOCOL_VERSION, PathAccess,
    SessionAction, StreamingConfig,
};
use fliks_engine_core::decide::codec::usable_encoders;
use fliks_engine_core::session::{
    NodeListing, RELOCATION_ROUND_MS, SEGMENT_WAIT_MS, reconcile as reconcile_plan,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// How often a node is polled, and how long without a successful contact makes it `down`.
#[derive(Debug, Clone, Copy)]
pub struct NodesPace {
    pub poll: Duration,
    pub contact: Duration,
    /// A round of re-placing the pinned sessions of a lost node.
    pub relocate: Duration,
    /// How long a request of a relocating session waits for its new run.
    pub relocating_wait: Duration,
    /// A node's event stream or relayed segment body that stays silent this long is cut.
    pub idle: Duration,
}

impl Default for NodesPace {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(5),
            contact: Duration::from_secs(10),
            relocate: Duration::from_millis(RELOCATION_ROUND_MS as u64),
            relocating_wait: Duration::from_millis(u64::from(SEGMENT_WAIT_MS)),
            idle: crate::http_client::STALL,
        }
    }
}

#[derive(Default)]
pub struct Nodes {
    links: Mutex<Vec<Link>>,
    pace: Mutex<NodesPace>,
}

/// The node a placed session runs on. `input_token` is the bearer its ffmpeg inputs read the
/// source with (`none` access), never printed.
#[derive(Clone)]
pub struct NodeRef {
    pub id: String,
    pub name: String,
    pub device: Option<String>,
    /// What the device calls itself, when it is known.
    pub device_name: Option<String>,
    pub input_token: Option<String>,
}

impl std::fmt::Debug for NodeRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeRef")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("device", &self.device)
            .field("device_name", &self.device_name)
            .field(
                "input_token",
                &self.input_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// What placement reads of a member: its config, its state and its last reported load.
pub(crate) struct NodeView {
    pub member: NodeMember,
    pub state: NodeState,
    pub load: Option<NodeLoad>,
    /// Reconciled with the node since it came up: the sessions it holds are known.
    pub settled: bool,
}

/// One member: its live state and the task that keeps it.
struct Link {
    id: String,
    url: String,
    token: String,
    shared: Arc<Shared>,
    client: Option<Arc<NodeClient>>,
    task: Option<JoinHandle<()>>,
    events: Option<JoinHandle<()>>,
}

impl Drop for Link {
    fn drop(&mut self) {
        for t in [&self.task, &self.events].into_iter().flatten() {
            t.abort();
        }
    }
}

struct Shared {
    /// The member as the last config pushed it: caps, settings and mappings change without a new link.
    member: Mutex<NodeMember>,
    status: Mutex<Status>,
    /// Woken by a config push: the projection is compared at once.
    kick: Notify,
    events: Events,
    rt: Weak<Runtime>,
    /// The `GET /v1/events` of the node is open: a listing taken now misses no event.
    subscribed: AtomicBool,
    /// Woken when the node comes up: its event stream is opened at once.
    up: Notify,
    /// Woken when the node leaves `up`: its event stream is dropped.
    left: Notify,
    /// The node's instance as of the last time its sessions were reconciled with it.
    attached: Mutex<Option<String>>,
    /// Reconcile has run since the node last came up.
    settled: AtomicBool,
}

struct Status {
    state: NodeState,
    error: Option<String>,
    engine_version: Option<String>,
    instance_id: Option<String>,
    last_contact_ms: Option<f64>,
    update: Option<NodeUpdate>,
    load: Option<NodeLoad>,
    /// Of the last successful contact, or of the link's start before any.
    last_contact: Instant,
    /// Sessions this front placed on each device (`None`: the CPU) since the last poll.
    pending: HashMap<Option<String>, u32>,
    /// The `job` of each session in the node's last `GET /v1/sessions`, by sid.
    jobs: HashMap<String, JobStats>,
}

/// What a link's task remembers between two ticks.
struct Watch {
    /// The projection the node holds, without its revision.
    pushed: Option<EngineConfig>,
    /// The revision of the last accepted push.
    rev: u32,
    instance: Option<String>,
}

impl Nodes {
    pub fn set_pace(&self, pace: NodesPace) {
        *self.pace.locked() = pace;
    }

    pub(crate) fn pace(&self) -> NodesPace {
        *self.pace.locked()
    }

    /// Brings the links in line with `config.nodes`: a member gone, or whose url or token changed,
    /// loses its link; the others take the new caps, settings and mappings.
    pub fn adopt(&self, rt: &Arc<Runtime>, config: &EngineConfig) {
        let members = config
            .nodes
            .as_ref()
            .map(|n| n.members.clone())
            .unwrap_or_default();
        let mut links = self.links.locked();
        // A member gone, or replaced by another url or token, is a node lost for its sessions.
        let lost: Vec<(String, Option<String>)> = links
            .iter()
            .filter(|l| {
                !members
                    .iter()
                    .any(|m| m.id == l.id && m.url == l.url && m.token == l.token)
            })
            .map(|l| (l.id.clone(), l.shared.attached.locked().clone()))
            .collect();
        for (id, instance) in lost {
            let sids = rt.lose_node_sessions(&id, instance);
            let rt = rt.clone();
            tokio::spawn(async move { rt.end_lost(&id, sids).await });
        }
        links.retain(|l| {
            members
                .iter()
                .any(|m| m.id == l.id && m.url == l.url && m.token == l.token)
        });
        for m in &members {
            match links.iter().find(|l| l.id == m.id) {
                Some(l) => {
                    *l.shared.member.locked() = m.clone();
                    l.shared.kick.notify_one();
                }
                None => links.push(Link::start(rt, m)),
            }
        }
        links.sort_by_key(|l| members.iter().position(|m| m.id == l.id));
        if !members.is_empty() {
            rt.ensure_relocation();
        }
    }

    /// Stops every link (engine shutdown).
    pub fn stop(&self) {
        self.links.locked().clear();
    }

    /// `GET /v1/nodes`: the members in config order, with the front's `counts` of their sessions.
    pub fn statuses(&self, counts: impl Fn(&str) -> (u32, u32)) -> Vec<NodeStatus> {
        let links = self.links.locked();
        links.iter().map(|l| l.status(&counts)).collect()
    }

    /// The members as placement reads them, in config order.
    pub(crate) fn views(&self) -> Vec<NodeView> {
        let links = self.links.locked();
        links
            .iter()
            .map(|l| {
                let st = l.shared.status.locked();
                NodeView {
                    member: l.shared.member.locked().clone(),
                    state: st.state,
                    load: st.load.clone(),
                    settled: l.shared.settled.load(Ordering::SeqCst),
                }
            })
            .collect()
    }

    /// The client of member `id`, whatever its state.
    pub(crate) fn client(&self, id: &str) -> Option<Arc<NodeClient>> {
        self.links
            .locked()
            .iter()
            .find(|l| l.id == id)
            .and_then(|l| l.client.clone())
    }

    /// The `job` the node reported for `sid` at its last poll.
    pub(crate) fn job_stats(&self, id: &str, sid: &str) -> Option<JobStats> {
        let links = self.links.locked();
        let l = links.iter().find(|l| l.id == id)?;
        l.shared.status.locked().jobs.get(sid).cloned()
    }

    /// Pause or resume the run of `sid` on node `id`: whether the node did it.
    pub(crate) async fn command(&self, id: &str, sid: &str, pause: bool) -> bool {
        let Some(c) = self.client(id) else {
            return false;
        };
        let action = if pause {
            SessionAction::PauseJob
        } else {
            SessionAction::ResumeJob
        };
        c.command(sid, action).await.is_ok()
    }

    /// Tells every node that is up to forget file `file`; a node that cannot be reached is no loss.
    pub(crate) async fn invalidate(&self, file: u32) {
        let clients: Vec<Arc<NodeClient>> = {
            let links = self.links.locked();
            links
                .iter()
                .filter(|l| l.shared.state() == NodeState::Up)
                .filter_map(|l| l.client.clone())
                .collect()
        };
        futures_util::future::join_all(clients.iter().map(|c| c.invalidate(file))).await;
    }

    /// The instance node `id` had when its sessions were last reconciled with it.
    pub(crate) fn attached_instance(&self, id: &str) -> Option<String> {
        let links = self.links.locked();
        links
            .iter()
            .find(|l| l.id == id)
            .and_then(|l| l.shared.attached.locked().clone())
    }

    /// The instance node `id` reported last.
    pub(crate) fn instance(&self, id: &str) -> Option<String> {
        let links = self.links.locked();
        let l = links.iter().find(|l| l.id == id)?;
        l.shared.status.locked().instance_id.clone()
    }

    /// The node is down or no member of that id exists.
    pub(crate) fn is_down(&self, id: &str) -> bool {
        let links = self.links.locked();
        links
            .iter()
            .find(|l| l.id == id)
            .is_none_or(|l| l.shared.state() == NodeState::Down)
    }

    /// The node answered 401 or 403 to the front's token: as a poll would find, it is unauthorized.
    pub(crate) fn unauthorized(&self, id: &str) {
        if let Some(l) = self.links.locked().iter().find(|l| l.id == id) {
            l.shared.set(NodeState::Unauthorized, None);
        }
    }

    /// A successful call to `id` counts as contact (P16).
    pub(crate) fn contacted(&self, id: &str) {
        if let Some(l) = self.links.locked().iter().find(|l| l.id == id) {
            l.shared.status.locked().last_contact = Instant::now();
        }
    }

    /// The front placed a session on `device` of node `id`: the next ranking counts it until a
    /// poll reports the node's own load again.
    pub(crate) fn note_placed(&self, id: &str, device: Option<&str>) {
        if let Some(l) = self.links.locked().iter().find(|l| l.id == id) {
            *l.shared
                .status
                .locked()
                .pending
                .entry(device.map(String::from))
                .or_default() += 1;
        }
    }

    pub(crate) fn pending(&self, id: &str, device: Option<&str>) -> u32 {
        let links = self.links.locked();
        links.iter().find(|l| l.id == id).map_or(0, |l| {
            let st = l.shared.status.locked();
            st.pending
                .get(&device.map(String::from))
                .copied()
                .unwrap_or(0)
        })
    }

    /// Drops session `sid` on node `id`, without waiting for the answer.
    pub(crate) fn delete_session(&self, id: &str, sid: &str) {
        if let Some(c) = self.client(id) {
            let sid = sid.to_string();
            tokio::spawn(async move {
                let _ = c.delete_session(&sid).await;
            });
        }
    }
}

impl Link {
    fn start(rt: &Arc<Runtime>, m: &NodeMember) -> Self {
        let shared = Arc::new(Shared {
            member: Mutex::new(m.clone()),
            status: Mutex::new(Status {
                state: NodeState::Connecting,
                error: None,
                engine_version: None,
                instance_id: None,
                last_contact_ms: None,
                update: None,
                load: None,
                last_contact: Instant::now(),
                pending: HashMap::new(),
                jobs: HashMap::new(),
            }),
            kick: Notify::new(),
            events: rt.events.clone(),
            rt: Arc::downgrade(rt),
            subscribed: AtomicBool::new(false),
            up: Notify::new(),
            left: Notify::new(),
            attached: Mutex::new(None),
            settled: AtomicBool::new(false),
        });
        let (client, task, events) = match NodeClient::new(&m.url, &m.token) {
            Ok(client) => {
                let client = Arc::new(client);
                let (weak, sh) = (Arc::downgrade(rt), shared.clone());
                let task = tokio::spawn(run(weak.clone(), sh.clone(), client.clone()));
                let events = tokio::spawn(events::run(weak, sh, client.clone()));
                (Some(client), Some(task), Some(events))
            }
            Err(e) => {
                shared.set(NodeState::Misconfigured, Some(e));
                (None, None, None)
            }
        };
        Self {
            id: m.id.clone(),
            url: m.url.clone(),
            token: m.token.clone(),
            shared,
            client,
            task,
            events,
        }
    }

    fn status(&self, counts: &impl Fn(&str) -> (u32, u32)) -> NodeStatus {
        let m = self.shared.member.locked().clone();
        let st = self.shared.status.locked();
        let devices = st
            .load
            .iter()
            .flat_map(|l| &l.devices)
            .map(|d| NodeDeviceStatus {
                id: d.id.clone(),
                name: d.name.clone(),
                render_node: d.render_node.clone(),
                kind: d.kind,
                hw_accel: d.hw_accel,
                encoders: usable_encoders(d.hw_accel, &d.host_caps),
                playback_reads: d.playback_reads,
                saturated: d.saturated,
                usable: d.usable,
            });
        let (sessions, transcodes) = counts(&m.id);
        NodeStatus {
            id: m.id,
            name: m.name,
            url: m.url,
            state: st.state,
            error: st.error.clone(),
            engine_version: st.engine_version.clone(),
            instance_id: st.instance_id.clone(),
            last_contact_ms: st.last_contact_ms,
            update: st.update.clone(),
            sessions,
            transcodes,
            max_sessions: m.max_sessions,
            max_transcodes: m.max_transcodes,
            cache_used_bytes: st.load.as_ref().map(|l| l.cache_used_bytes),
            devices: devices.collect(),
            cpu: st.load.as_ref().map(|l| NodeCpuStatus {
                playback_runs: l.cpu.playback_runs,
                ffmpeg_slots: l.cpu.ffmpeg_slots,
                saturated: l.cpu.saturated,
            }),
        }
    }
}

impl Shared {
    /// Sets the state; a change of state or error is a `NodeStateChanged`.
    fn set(&self, state: NodeState, error: Option<String>) {
        let id = self.member.locked().id.clone();
        let changed = {
            let mut st = self.status.locked();
            let changed = st.state != state || st.error != error;
            st.state = state;
            st.error = error.clone();
            changed
        };
        if changed {
            self.events.emit(EngineEvent::NodeStateChanged {
                id: id.clone(),
                state,
                error,
            });
        }
        if changed && state != NodeState::Up {
            self.settled.store(false, Ordering::SeqCst);
            self.left.notify_waiters();
        }
        if changed && state == NodeState::Up {
            self.up.notify_one();
        }
        // Only the transition to `down` is a loss: a node that is merely connecting keeps its sessions.
        if changed
            && state == NodeState::Down
            && let Some(rt) = self.rt.upgrade()
        {
            tokio::spawn(async move { rt.node_lost(&id).await });
        }
    }

    fn state(&self) -> NodeState {
        self.status.locked().state
    }

    fn id(&self) -> String {
        self.member.locked().id.clone()
    }

    /// A byte from the node: it is alive.
    fn touch(&self) {
        self.status.locked().last_contact = Instant::now();
    }

    fn set_subscribed(&self, on: bool) {
        self.subscribed.store(on, Ordering::SeqCst);
    }

    /// Reconcile is over: the node's sessions are known and the instance they belong to is this one.
    fn settle(&self, instance: Option<String>) {
        *self.attached.locked() = instance;
        self.settled.store(true, Ordering::SeqCst);
    }

    fn take_jobs(&self, listing: &[Held]) {
        self.status.locked().jobs = listing
            .iter()
            .filter_map(|s| Some((s.session_id.clone(), s.job.clone()?)))
            .collect();
    }

    /// A successful contact, with what the node reported.
    fn contact(&self, version: &str, instance: &str) {
        let mut st = self.status.locked();
        st.last_contact = Instant::now();
        st.last_contact_ms = Some(now_ms() as f64);
        st.engine_version = Some(version.into());
        st.instance_id = Some(instance.into());
    }
}

async fn run(rt: Weak<Runtime>, shared: Arc<Shared>, client: Arc<NodeClient>) {
    let mut watch = Watch {
        pushed: None,
        rev: 0,
        instance: None,
    };
    loop {
        let Some(rt) = rt.upgrade() else { return };
        let pace = rt.nodes.pace();
        tick(&rt, &shared, &client, &mut watch, pace).await;
        drop(rt);
        tokio::select! {
            () = tokio::time::sleep(pace.poll) => {}
            () = shared.kick.notified() => {}
        }
    }
}

/// One poll: `GET /v1/node` carries identity, version, update state and load; a failure is
/// confirmed by `GET /v1/hello` before the node is called down.
async fn tick(rt: &Arc<Runtime>, sh: &Shared, c: &NodeClient, w: &mut Watch, pace: NodesPace) {
    match c.load().await {
        Ok(load) => on_load(rt, sh, c, w, load).await,
        Err(CallError::Unauthorized) => unauthorized(sh, w),
        // An engine without `/v1/node` predates the nodes: its hello names the version.
        Err(CallError::NotFound) => match c.hello().await {
            Ok(h) => {
                sh.contact(&h.engine_version, &h.instance_id);
                w.pushed = None;
                sh.status.locked().update = None;
                sh.set(NodeState::Incompatible, Some("version_mismatch".into()));
            }
            Err(e) => fail(sh, w, e, pace),
        },
        Err(poll) => match c.hello().await {
            Ok(h) => sh.contact(&h.engine_version, &h.instance_id),
            Err(CallError::Unauthorized) => unauthorized(sh, w),
            Err(e) => fail(
                sh,
                w,
                if matches!(e, CallError::Refused(_)) {
                    e
                } else {
                    poll
                },
                pace,
            ),
        },
    }
}

fn unauthorized(sh: &Shared, w: &mut Watch) {
    w.pushed = None;
    sh.set(NodeState::Unauthorized, None);
}

/// A node is down after a refused connection that a hello confirmed, or after `pace.contact`
/// without a successful contact (P16).
fn fail(sh: &Shared, w: &mut Watch, e: CallError, pace: NodesPace) {
    let silent = sh.status.locked().last_contact.elapsed() >= pace.contact;
    if matches!(e, CallError::Refused(_)) || silent {
        w.pushed = None;
        sh.set(NodeState::Down, Some(e.to_string()));
    }
}

async fn on_load(rt: &Arc<Runtime>, sh: &Shared, c: &NodeClient, w: &mut Watch, load: NodeLoad) {
    sh.contact(&load.engine_version, &load.instance_id);
    {
        let mut st = sh.status.locked();
        st.update = load.update.clone();
        st.load = Some(load.clone());
        st.pending.clear();
    }
    if load.engine_version != env!("CARGO_PKG_VERSION") || load.protocol_version != PROTOCOL_VERSION
    {
        w.pushed = None;
        let (state, error) = mismatch(load.update.as_ref());
        sh.set(state, (state != NodeState::Updating).then_some(error));
        return;
    }
    // A new instance lost its sessions: the node was down in between, whatever the poll saw.
    if w.instance.as_ref().is_some_and(|i| *i != load.instance_id) {
        w.pushed = None;
        if sh.state() != NodeState::Down {
            sh.set(NodeState::Down, Some("restarted".into()));
        }
    }
    w.instance = Some(load.instance_id);
    let desired = project(&rt.current_config(), &sh.member.locked());
    if w.pushed.as_ref() != Some(&desired) {
        if let Err(e) = push(c, &desired, w).await {
            sh.set(
                NodeState::Connecting,
                Some(format!("config push failed: {e}")),
            );
            return;
        }
        w.pushed = Some(desired);
    }
    let connected = sh.state() != NodeState::Up;
    sh.set(NodeState::Up, None);
    if connected {
        reconcile(rt, sh, c).await;
    } else if let Ok(listing) = c.sessions().await {
        sh.take_jobs(&listing);
    }
}

/// The node's own listing, once its events are subscribed (the listing then misses none): the
/// sessions it holds that are not the front's are deleted there, the front's that it lost end (P14).
async fn reconcile(rt: &Arc<Runtime>, sh: &Shared, c: &NodeClient) {
    for _ in 0..10 {
        if sh.subscribed.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (id, instance) = (sh.id(), sh.status.locked().instance_id.clone());
    // The front's sessions as they are before the listing is asked for: one placed after it is
    // newer than the list, never lost by it.
    let front = rt.front_sessions(instance.as_deref());
    let Ok(listing) = c.sessions().await else {
        sh.settle(instance);
        return;
    };
    sh.take_jobs(&listing);
    let plan = reconcile_plan(
        &NodeListing {
            node: id.clone(),
            instance_id: instance.clone().unwrap_or_default(),
            sids: listing.iter().map(|s| s.session_id.clone()).collect(),
        },
        &front,
    );
    for sid in plan.lost {
        tracing::warn!(node = id, sid, "the node does not hold the session");
        rt.node_lost_session(&sid).await;
    }
    for sid in plan.reattach {
        rt.reattach(&sid);
    }
    for sid in plan.delete {
        // Opened on this node since the snapshot: the node's copy is the session's own.
        if !rt.placed_on(&id, &sid) {
            let _ = c.delete_session(&sid).await;
        }
    }
    sh.settle(instance);
}

/// The state of a node whose version is not the front's: catching up, or what stops it.
fn mismatch(update: Option<&NodeUpdate>) -> (NodeState, String) {
    match update {
        Some(u) if u.state == NodeUpdateState::Downloading => (NodeState::Updating, String::new()),
        Some(u) => {
            let error = u.reason.clone().unwrap_or_else(|| {
                if u.state == NodeUpdateState::Failed {
                    "failed".into()
                } else {
                    "version_mismatch".into()
                }
            });
            (NodeState::Incompatible, error)
        }
        None => (NodeState::Incompatible, "version_mismatch".into()),
    }
}

/// `PUT /v1/config` with this link's own revision counter; a 409 refetches the node's revision.
async fn push(c: &NodeClient, desired: &EngineConfig, w: &mut Watch) -> Result<(), CallError> {
    for _ in 0..2 {
        let mut config = desired.clone();
        config.revision = w.rev + 1;
        match c.put_config(&config).await {
            Ok(()) => {
                w.rev = config.revision;
                return Ok(());
            }
            Err(CallError::Conflict) => w.rev = c.config().await?.revision,
            Err(e) => return Err(e),
        }
    }
    Err(CallError::Conflict)
}

/// What a node is told (P13): the session-shaping fields of the front, the member's own host-local
/// settings, its path mappings when it reads the same paths. Never the host callback, live TV, the
/// worker switch, the download rate or `nodes`.
fn project(front: &EngineConfig, member: &NodeMember) -> EngineConfig {
    let (f, s) = (&front.streaming, &member.settings);
    EngineConfig {
        streaming: StreamingConfig {
            segment_duration: f.segment_duration,
            qsv_preset: f.qsv_preset,
            tonemap_algo: f.tonemap_algo,
            tonemap_curve: f.tonemap_curve,
            auto_quality_mode: f.auto_quality_mode,
            auto_crop_enabled: f.auto_crop_enabled,
            video_conversion_max_height: f.video_conversion_max_height,
            subtitle_prewarm: f.subtitle_prewarm,
            throttle_enabled: f.throttle_enabled,
            throttle_threshold_seconds: f.throttle_threshold_seconds,
            ffmpeg_slots: s.ffmpeg_slots,
            gpu_render_node: s
                .gpu_render_node
                .clone()
                .unwrap_or_else(|| StreamingConfig::default().gpu_render_node),
            opencl_device: s.opencl_device.clone(),
            ort_threads: s.ort_threads,
            cache_max_bytes: s.cache_max_bytes,
            cache_ttl_ms: s.cache_ttl_ms,
            optimize_pause_restart: s.optimize_pause_restart.unwrap_or(false),
            job_min_free_bytes: s.job_min_free_bytes,
            ..StreamingConfig::default()
        },
        // The front is the only owner authority: a node never evicts on its own.
        lifetime: LifetimeConfig {
            max_sessions_per_owner: u32::MAX,
            ..front.lifetime.clone()
        },
        path_mappings: match member.path_access {
            PathAccess::Shared => member.path_mappings.clone(),
            PathAccess::None => vec![],
        },
        ..EngineConfig::default()
    }
}

#[utoipa::path(get, path = "/v1/nodes", responses(
    (status = 200, body = Vec<NodeStatus>, description = "the playback nodes of this front, in config order")))]
pub async fn get_nodes(State(s): State<Arc<AppState>>) -> Json<Vec<NodeStatus>> {
    Json(s.rt.nodes.statuses(|id| s.rt.placed_counts(id)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fliks_engine_core::api::{NodeSettings, PathMapping};

    fn member(access: PathAccess) -> NodeMember {
        NodeMember {
            id: "t1".into(),
            name: "gpu box".into(),
            url: "http://node:4849".into(),
            token: "fkn_x".into(),
            path_access: access,
            path_mappings: vec![PathMapping {
                from: "/media".into(),
                to: "/mnt/media".into(),
            }],
            max_sessions: None,
            max_transcodes: None,
            settings: NodeSettings {
                ffmpeg_slots: Some(3),
                optimize_pause_restart: Some(true),
                ..Default::default()
            },
        }
    }

    #[test]
    fn the_projection_takes_the_front_session_fields_and_the_members_own_settings() {
        let mut front = EngineConfig {
            host_url: Some("http://host".into()),
            host_token: Some("secret".into()),
            worker: true,
            log_events: true,
            downloads_total_rate_bps: Some(9),
            ..Default::default()
        };
        front.streaming.segment_duration = 6.0;
        front.streaming.video_conversion_max_height = Some(480);
        front.streaming.throttle_enabled = false;
        front.streaming.ffmpeg_slots = Some(99);
        front.streaming.gpu_render_node = "/dev/dri/renderD129".into();
        front.lifetime.live_session_ttl_ms = 1234;
        front.lifetime.max_sessions_per_owner = 2;
        let p = project(&front, &member(PathAccess::Shared));
        assert_eq!(p.streaming.segment_duration, 6.0);
        assert_eq!(p.streaming.video_conversion_max_height, Some(480));
        assert!(!p.streaming.throttle_enabled);
        assert_eq!(
            p.streaming.ffmpeg_slots,
            Some(3),
            "the member's, not the front's"
        );
        assert_eq!(
            p.streaming.gpu_render_node, "auto",
            "unset: the node's default"
        );
        assert!(p.streaming.optimize_pause_restart);
        assert_eq!(p.lifetime.live_session_ttl_ms, 1234);
        assert_eq!(p.lifetime.max_sessions_per_owner, u32::MAX);
        assert_eq!(p.path_mappings.len(), 1);
        assert!(p.host_url.is_none() && p.host_token.is_none() && p.nodes.is_none());
        assert!(!p.worker && !p.log_events && p.downloads_total_rate_bps.is_none());
        assert!(
            project(&front, &member(PathAccess::None))
                .path_mappings
                .is_empty()
        );
    }

    #[test]
    fn a_version_mismatch_is_updating_while_it_downloads_else_incompatible() {
        let update = |state, reason: Option<&str>| NodeUpdate {
            target: "1.2.3".into(),
            state,
            reason: reason.map(String::from),
        };
        let at = |u| mismatch(Some(&u));
        assert_eq!(
            at(update(NodeUpdateState::Downloading, None)).0,
            NodeState::Updating
        );
        assert_eq!(
            at(update(NodeUpdateState::Off, Some("container"))),
            (NodeState::Incompatible, "container".into())
        );
        assert_eq!(
            at(update(NodeUpdateState::Failed, None)),
            (NodeState::Incompatible, "failed".into())
        );
        assert_eq!(
            at(update(NodeUpdateState::Unavailable, Some("no_artefact"))).1,
            "no_artefact"
        );
        assert_eq!(
            mismatch(None),
            (NodeState::Incompatible, "version_mismatch".into())
        );
    }
}
