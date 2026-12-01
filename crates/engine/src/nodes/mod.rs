//! The front's registry of playback nodes: one link per member of `EngineConfig.nodes` that dials the
//! node, checks its version, projects the config onto it (P13), polls its load every 5 s and keeps
//! its state (P16, P18-P20). Spec: `docs/spec/nodes.md`.
mod client;

use crate::AppState;
use crate::events::Events;
use crate::lock::Locked;
use crate::runtime::{Runtime, now_ms};
use axum::{Json, extract::State};
use client::{CallError, NodeClient};
use fliks_engine_core::api::{
    EngineConfig, EngineEvent, HostCaps, HwAccel, LifetimeConfig, NodeCpuStatus, NodeDeviceStatus,
    NodeLoad, NodeMember, NodeState, NodeStatus, NodeUpdate, NodeUpdateState, PROTOCOL_VERSION,
    PathAccess, StreamingConfig,
};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// How often a node is polled, and how long without a successful contact makes it `down`.
#[derive(Debug, Clone, Copy)]
pub struct NodesPace {
    pub poll: Duration,
    pub contact: Duration,
}

impl Default for NodesPace {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(5),
            contact: Duration::from_secs(10),
        }
    }
}

#[derive(Default)]
pub struct Nodes {
    links: Mutex<Vec<Link>>,
    pace: Mutex<NodesPace>,
}

/// One member: its live state and the task that keeps it.
struct Link {
    id: String,
    url: String,
    token: String,
    shared: Arc<Shared>,
    task: Option<JoinHandle<()>>,
}

impl Drop for Link {
    fn drop(&mut self) {
        if let Some(t) = &self.task {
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

    fn pace(&self) -> NodesPace {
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
    }

    /// Stops every link (engine shutdown).
    pub fn stop(&self) {
        self.links.locked().clear();
    }

    /// `GET /v1/nodes`: the members in config order.
    pub fn statuses(&self) -> Vec<NodeStatus> {
        self.links.locked().iter().map(Link::status).collect()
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
            }),
            kick: Notify::new(),
            events: rt.events.clone(),
        });
        let task = match NodeClient::new(&m.url, &m.token) {
            Ok(client) => Some(tokio::spawn(run(
                Arc::downgrade(rt),
                shared.clone(),
                client,
            ))),
            Err(e) => {
                shared.set(NodeState::Misconfigured, Some(e));
                None
            }
        };
        Self {
            id: m.id.clone(),
            url: m.url.clone(),
            token: m.token.clone(),
            shared,
            task,
        }
    }

    fn status(&self) -> NodeStatus {
        let m = self.shared.member.locked().clone();
        let st = self.shared.status.locked();
        let devices = st
            .load
            .iter()
            .flat_map(|l| &l.devices)
            .map(|d| NodeDeviceStatus {
                id: d.id.clone(),
                name: d.name.clone(),
                hw_accel: d.hw_accel,
                encoders: encoders(&d.host_caps),
                playback_reads: d.playback_reads,
                saturated: d.saturated,
                usable: d.usable,
            });
        let (sessions, transcodes) = placed_counts(&m.id);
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

/// The front's counts of the sessions placed on node `id` (P7). No session carries a node yet:
/// placement counts the registry from here.
fn placed_counts(_id: &str) -> (u32, u32) {
    (0, 0)
}

/// The video encoders of a device's backend that passed detection.
fn encoders(caps: &HostCaps) -> Vec<String> {
    let (suffix, codecs): (&str, &[&str]) = match caps.hw_accel {
        HwAccel::Nvenc => ("nvenc", &["h264", "hevc", "av1"]),
        HwAccel::Vaapi => ("vaapi", &["h264", "hevc", "av1"]),
        HwAccel::Qsv => ("qsv", &["h264", "hevc", "av1"]),
        HwAccel::Amf => ("amf", &["h264", "hevc", "av1"]),
        HwAccel::Videotoolbox => ("videotoolbox", &["h264", "hevc"]),
        HwAccel::None => return vec![],
    };
    codecs
        .iter()
        .map(|c| format!("{c}_{suffix}"))
        .filter(|e| !caps.disabled_encoders.contains(e))
        .collect()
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
            self.events
                .emit(EngineEvent::NodeStateChanged { id, state, error });
        }
    }

    fn state(&self) -> NodeState {
        self.status.locked().state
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

async fn run(rt: Weak<Runtime>, shared: Arc<Shared>, client: NodeClient) {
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
    sh.set(NodeState::Up, None);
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
    Json(s.rt.nodes.statuses())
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
        front.streaming.throttle_enabled = false;
        front.streaming.ffmpeg_slots = Some(99);
        front.streaming.gpu_render_node = "/dev/dri/renderD129".into();
        front.lifetime.live_session_ttl_ms = 1234;
        front.lifetime.max_sessions_per_owner = 2;
        let p = project(&front, &member(PathAccess::Shared));
        assert_eq!(p.streaming.segment_duration, 6.0);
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

    #[test]
    fn a_device_lists_the_encoders_of_its_backend_that_passed_detection() {
        let caps = |hw, off: &[&str]| HostCaps {
            hw_accel: hw,
            disabled_encoders: off.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        assert_eq!(
            encoders(&caps(HwAccel::Nvenc, &["av1_nvenc"])),
            ["h264_nvenc", "hevc_nvenc"]
        );
        assert_eq!(encoders(&caps(HwAccel::Videotoolbox, &[])).len(), 2);
        assert!(encoders(&caps(HwAccel::None, &[])).is_empty());
    }
}
