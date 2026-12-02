//! Placing a session on a node: the candidates, the reservation, the open forwarded under a
//! budget, the front's counts, node loss and the adoption of `only`.
//! Spec: `docs/spec/nodes.md` P5, P7, P10, P11, P16.
use super::session::{Admit, NodeCaps, displaced, node_counts};
use super::{JobKind, OpenError, Runtime, Session, now_ms};
use crate::lock::Locked;
use crate::nodes::{CallError, NodeRef};
use fliks_engine_core::api::{
    Decision, EngineConfig, EngineEvent, HeartbeatRequest, HostCaps, HwAccel, NodeMember,
    NodePolicy, OpenSessionRequest, OpenSessionResponse, PathAccess, SessionKind,
};
use fliks_engine_core::session::{
    self as core_session, BurnIn, FrontSession, FrontState, LocalInput, NodeInput, PlaceRequest,
    Site, Slot, place, session_kind,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Every node attempt of one open fits in this, so a node try plus a local open stay inside the
/// host's 10 s control timeout.
pub(super) const OPEN_BUDGET: Duration = Duration::from_secs(4);
/// The longest rung name taken from a node's event.
const MAX_RUNG_NAME: usize = 64;
/// One node's answer to the open.
pub(super) const OPEN_CALL: Duration = Duration::from_secs(3);

/// Where a session may run, with what the front's own decision for that place is.
pub(super) struct Cand {
    pub(super) node: Option<Node>,
    /// The device of the place; `None`: its CPU.
    pub(super) device: Option<String>,
    /// What that device calls itself: the likeliest source of an identical init (P17).
    pub(super) device_name: Option<String>,
    pub(super) decision: Decision,
    pub(super) caps: HostCaps,
}

pub(super) struct Node {
    pub(super) member: NodeMember,
    /// Reconciled since it came up (a relocation waits for it).
    pub(super) settled: bool,
}

impl Cand {
    fn hardware(&self) -> bool {
        self.device.is_some() && self.decision.response.hw_accel != HwAccel::None
    }
}

/// The request as a node gets it: the front's limits, tags and replacement stay home.
pub(super) fn forwarded(
    req: &OpenSessionRequest,
    sid: &str,
    fork: bool,
    member: &NodeMember,
    source: Option<(&str, String)>,
) -> OpenSessionRequest {
    let mut f = req.clone();
    f.owner_limit = None;
    f.device_key = None;
    f.transcode_limit = None;
    f.set_rate_bps(None);
    f.max_concurrent = None;
    f.replaces = None;
    f.tags.clear();
    f.sid = Some(sid.into());
    f.fork_job = Some(fork);
    if let (PathAccess::None, Some((url, token))) = (member.path_access, source) {
        f.decide.media.path.clear();
        f.decide.media.parts.clear();
        f.input_url = Some(format!(
            "{}/api/stream/{}?sid={sid}",
            url.trim_end_matches('/'),
            req.decide.media.media_file_id
        ));
        f.input_token = Some(token);
    }
    f
}

/// How a node's answer to an open ended.
enum Finish {
    Done(Box<OpenSessionResponse>),
    /// The reservation was revoked meanwhile.
    Revoked,
    /// The node is down: the attempt failed.
    Gone,
}

impl Runtime {
    pub(crate) fn node_policy(&self) -> NodePolicy {
        self.current_config()
            .nodes
            .as_ref()
            .map_or(NodePolicy::Local, |n| n.policy)
    }

    /// The front's counts of the sessions placed on node `id`: live ones, reservations and
    /// pinned included, and those of them that transcode (P7).
    pub fn placed_counts(&self, id: &str) -> (u32, u32) {
        let lifetime = self.lifetime();
        node_counts(&self.reg.locked(), id, &[], now_ms(), &lifetime)
    }

    /// The places `req` may run, in the policy's order, each with the front's decision for it
    /// (the nodes' as their own last report lets it be computed).
    pub(super) fn candidates(
        &self,
        req: &OpenSessionRequest,
        config: &EngineConfig,
        first: &HostCaps,
        // Sessions this open frees first: not counted against a node's caps.
        displaced: &[String],
    ) -> Result<Vec<Cand>, OpenError> {
        let freed: Vec<&str> = displaced.iter().map(String::as_str).collect();
        let Some(nodes) = &config.nodes else {
            return Err(OpenError::NoPlaybackNode);
        };
        let now = now_ms();
        let slot = |device: Option<String>, saturated: bool, load: u32, pending: u32| Slot {
            device,
            saturated,
            load,
            pending,
        };
        let devices = self.gpu_candidates(None, None, |_| true);
        let local = LocalInput {
            devices: devices
                .iter()
                .map(|d| {
                    let reads = self.slots.gpu_reads(&d.id) as u32;
                    slot(
                        Some(d.id.clone()),
                        self.slots.device_saturated(&d.id, now),
                        reads,
                        0,
                    )
                })
                .collect(),
            cpu: slot(
                None,
                self.slots.cpu_saturated(now),
                self.slots.software_playback() as u32,
                0,
            ),
        };
        let views = self.nodes.views();
        let inputs: Vec<NodeInput> = views
            .iter()
            .map(|v| {
                let (sessions, transcodes) = {
                    let reg = self.reg.locked();
                    node_counts(&reg, &v.member.id, &freed, now, &self.lifetime())
                };
                let pending = |d: Option<&str>| self.nodes.pending(&v.member.id, d);
                NodeInput {
                    id: v.member.id.clone(),
                    state: v.state,
                    path_access: v.member.path_access,
                    max_sessions: v.member.max_sessions,
                    max_transcodes: v.member.max_transcodes,
                    sessions,
                    transcodes,
                    devices: v
                        .load
                        .iter()
                        .flat_map(|l| &l.devices)
                        .filter(|d| d.usable)
                        .map(|d| {
                            slot(
                                Some(d.id.clone()),
                                d.saturated,
                                d.playback_reads,
                                pending(Some(&d.id)),
                            )
                        })
                        .collect(),
                    cpu: v
                        .load
                        .as_ref()
                        .map(|l| slot(None, l.cpu.saturated, l.cpu.playback_runs, pending(None))),
                }
            })
            .collect();
        let burn_in = match &req.burn_in {
            None => BurnIn::None,
            // A `filter` of the host names its own paths: read like a path until the host stops sending it.
            Some(b) if b.text.is_some() || b.path.is_some() || b.filter.is_some() => BurnIn::Paths,
            Some(_) => BurnIn::Overlay,
        };
        let request = PlaceRequest {
            policy: nodes.policy,
            source_url: nodes.source_url.is_some(),
            burn_in,
        };
        let placements = place(&request, &local, &inputs).map_err(|_| OpenError::NoPlaybackNode)?;
        let decide = |caps: &HostCaps| {
            fliks_engine_core::decide::decide(&req.decide, caps, &config.streaming)
        };
        let mut out = vec![];
        for p in placements {
            let (caps, node, device_name) = match &p.at {
                Site::Local => {
                    let device = p.device.as_deref().and_then(|id| {
                        let snap = self.hw.snapshot()?;
                        let d = snap.device(id)?;
                        Some((d.detected.host_caps(), d.name.clone()))
                    });
                    match device {
                        Some((caps, name)) => (caps, None, name),
                        None => (first.clone(), None, None),
                    }
                }
                Site::Node(id) => {
                    let Some(v) = views.iter().find(|v| v.member.id == *id) else {
                        continue;
                    };
                    let Some(load) = &v.load else { continue };
                    let found = match &p.device {
                        Some(d) => load
                            .devices
                            .iter()
                            .find(|x| x.id == *d)
                            .map(|x| (x.host_caps.clone(), x.name.clone())),
                        None => Some((load.cpu.host_caps.clone(), None)),
                    };
                    let Some((caps, name)) = found else { continue };
                    (
                        caps,
                        Some(Node {
                            member: v.member.clone(),
                            settled: v.settled,
                        }),
                        name,
                    )
                }
            };
            let decision = decide(&caps);
            let transcode = session_kind(decision.response.play_method) == SessionKind::Transcode;
            let room = p.at == Site::Local
                || inputs.iter().any(|n| {
                    Site::Node(n.id.clone()) == p.at && (!transcode || n.has_transcode_room())
                });
            if room {
                out.push(Cand {
                    node,
                    device: p.device,
                    device_name,
                    decision,
                    caps,
                });
            }
        }
        // The first device that encodes in hardware leads, else the first CPU; the others follow.
        let lead = out
            .iter()
            .position(Cand::hardware)
            .or_else(|| out.iter().position(|c| c.device.is_none()));
        if let Some(i) = lead {
            let c = out.remove(i);
            out.insert(0, c);
        }
        Ok(out)
    }

    /// Opens `req` where the policy says: on a node, tried in order within the budget, else on
    /// the front. Direct Play and items stay on the front.
    pub(super) async fn place_open(
        self: &Arc<Self>,
        req: OpenSessionRequest,
    ) -> Result<OpenSessionResponse, OpenError> {
        let config = self.config.locked().clone().ok_or(OpenError::NoConfig)?;
        if config.nodes.is_none() {
            return self.open_now(req);
        }
        let first = self.caps().ok_or(OpenError::Detecting)?;
        let (decision, caps, _) = self.decide_placed(&req.decide, &first, &config.streaming);
        let plan = core_session::plan(&req, &decision, &config.streaming, &caps);
        if plan.kind == SessionKind::Directplay || plan.item.is_some() {
            return self.open_now(req);
        }
        self.check_owner(&req)?;
        let displaced = {
            let reg = self.reg.locked();
            displaced(&reg, &req, &self.lifetime())
        };
        let ordered = self.candidates(&req, &config, &first, &displaced)?;
        let local_ok = ordered.iter().any(|c| c.node.is_none());
        // One try per node: the node picks its own device, a second candidate is the same request.
        let mut seen: Vec<String> = vec![];
        let tried: Vec<Cand> = ordered
            .into_iter()
            .take_while(|c| c.node.is_some())
            .filter(|c| {
                let id = c
                    .node
                    .as_ref()
                    .map(|n| n.member.id.clone())
                    .unwrap_or_default();
                let fresh = !seen.contains(&id);
                seen.push(id);
                fresh
            })
            .collect();
        if tried.is_empty() {
            return if local_ok {
                self.open_now(req)
            } else {
                Err(OpenError::NoPlaybackNode)
            };
        }
        if let Some(open) = self.open_on_nodes(&req, &config, tried, &first).await {
            return open;
        }
        if local_ok {
            self.open_now(req)
        } else {
            Err(OpenError::NoPlaybackNode)
        }
    }

    /// Reserves the session, tries each candidate within the budget and turns the reservation
    /// into the session on the first answer; `None`: no node took it (the reservation is gone).
    async fn open_on_nodes(
        self: &Arc<Self>,
        req: &OpenSessionRequest,
        config: &Arc<EngineConfig>,
        tried: Vec<Cand>,
        first: &HostCaps,
    ) -> Option<Result<OpenSessionResponse, OpenError>> {
        let sid = crate::random_hex(16);
        let source = config.nodes.as_ref().and_then(|n| n.source_url.clone());
        let deadline = Instant::now() + OPEN_BUDGET;
        // The reservation and whether the owner has another live session of the file.
        let mut held: Option<(Arc<Session>, bool)> = None;
        for c in &tried {
            let Some(node) = &c.node else { continue };
            let token =
                (node.member.path_access == PathAccess::None).then(|| crate::random_hex(32));
            let me = node_ref(c, token.clone());
            let caps = NodeCaps {
                id: me.id.clone(),
                max_sessions: node.member.max_sessions,
                max_transcodes: node.member.max_transcodes,
            };
            let kind = session_kind(c.decision.response.play_method);
            // Counted again under the registry lock: a node that filled up meanwhile is skipped.
            let reservation = match &held {
                Some((r, _)) => {
                    if !self.repoint(r, me.clone(), &caps, kind) {
                        continue;
                    }
                    r.clone()
                }
                None => {
                    let plan = core_session::plan(req, &c.decision, &config.streaming, &c.caps);
                    let admit = Admit {
                        decision: c.decision.clone(),
                        plan,
                        device: None,
                        node: Some(me.clone()),
                        reserved: true,
                        caps: Some(caps),
                        takes_over: None,
                    };
                    match self.admit(req.clone(), &sid, admit, config) {
                        Ok(a) => {
                            held = Some((a.session.clone(), a.others));
                            a.session
                        }
                        Err(OpenError::NodeFull) => continue,
                        Err(e) => return Some(Err(e)),
                    }
                }
            };
            let others = held.as_ref().is_some_and(|h| h.1);
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let Some(client) = self.nodes.client(&node.member.id) else {
                continue;
            };
            let body = forwarded(
                req,
                &sid,
                others,
                &node.member,
                source.as_deref().zip(token),
            );
            match client.open(&body, left.min(OPEN_CALL)).await {
                Ok(answer) if answer.session_id == sid => {
                    self.nodes.contacted(&me.id);
                    self.nodes.note_placed(&me.id, c.device.as_deref());
                    match self.finish_placed(&reservation, answer, me.clone(), config, first) {
                        Finish::Done(open) => return Some(Ok(*open)),
                        Finish::Revoked => {
                            self.nodes.delete_session(&me.id, &sid);
                            return Some(Err(OpenError::Revoked));
                        }
                        // The node went down while it answered: its copy goes, the next is tried.
                        Finish::Gone => {
                            self.nodes.delete_session(&me.id, &sid);
                            held = None;
                        }
                    }
                }
                // The request itself is refused (a file the nodes cannot read): not a node's fault.
                Err(CallError::Rejected(said)) => {
                    self.drop_reservation(&reservation);
                    tracing::warn!(node = me.id, "the node refused the open: {said}");
                    return Some(Err(OpenError::BadRequest(
                        "the playback node refused the request".into(),
                    )));
                }
                // The node may have opened it and lost the answer, or know the sid: its copy goes.
                Err(CallError::Conflict | CallError::Timeout | CallError::Other(_)) => {
                    self.nodes.delete_session(&me.id, &sid);
                }
                _ => {}
            }
        }
        if let Some((r, _)) = held {
            self.drop_reservation(&r);
        }
        None
    }

    /// The node's answer is the session's decision and hash; the reservation it replaces keeps
    /// its limits, owner and age.
    fn finish_placed(
        self: &Arc<Self>,
        reservation: &Arc<Session>,
        answer: OpenSessionResponse,
        node: NodeRef,
        config: &Arc<EngineConfig>,
        first: &HostCaps,
    ) -> Finish {
        let plan = core_session::plan(&reservation.req, &answer.decision, &config.streaming, first);
        let session = Arc::new(reservation.placed(&answer, plan, node.clone(), false));
        let mut reg = self.reg.locked();
        let kept = reg
            .sessions
            .get(&reservation.sid)
            .is_some_and(|s| Arc::ptr_eq(s, reservation));
        if !kept {
            return Finish::Revoked;
        }
        reg.sessions.insert(session.sid.clone(), session.clone());
        drop(reg);
        // A node lost since the sweep that ignored the reservation takes the session out again.
        if self.nodes.is_down(&node.id) {
            let mut reg = self.reg.locked();
            if reg
                .sessions
                .get(&session.sid)
                .is_some_and(|s| Arc::ptr_eq(s, &session))
            {
                reg.sessions.remove(&session.sid);
            }
            return Finish::Gone;
        }
        self.events.emit(EngineEvent::SessionOpened {
            session: Box::new(self.snapshot(&session)),
        });
        Finish::Done(Box::new(answer))
    }

    fn drop_reservation(&self, reservation: &Arc<Session>) {
        let mut reg = self.reg.locked();
        if reg
            .sessions
            .get(&reservation.sid)
            .is_some_and(|s| Arc::ptr_eq(s, reservation))
        {
            reg.sessions.remove(&reservation.sid);
        }
    }

    /// Session `sid` is registered on node `id`, live or reserved.
    pub(crate) fn placed_on(&self, id: &str, sid: &str) -> bool {
        self.peek(sid)
            .is_some_and(|s| s.node().is_some_and(|n| n.id == id))
    }

    /// The sessions placed on a node as reconcile reads them: live ones, reservations included.
    pub(crate) fn front_sessions(&self, instance: Option<&str>) -> Vec<FrontSession> {
        let reg = self.reg.locked();
        let state = |s: &Session, buried: bool| {
            let m = s.m.locked();
            let (node, state, instance) = match (&m.node, &m.relocating) {
                (Some(n), _) => {
                    let state = match (buried, m.reserved) {
                        (true, _) => FrontState::Buried,
                        (false, true) => FrontState::Reserved,
                        (false, false) => FrontState::Placed,
                    };
                    (n.id.clone(), state, instance.map(String::from))
                }
                (None, Some(r)) => {
                    let state = if buried {
                        FrontState::Buried
                    } else {
                        FrontState::Relocating
                    };
                    (r.last.as_ref()?.id.clone(), state, r.instance.clone())
                }
                _ => return None,
            };
            Some(FrontSession {
                sid: s.sid.clone(),
                node,
                state,
                instance_id: instance,
            })
        };
        let live = reg.sessions.values().filter_map(|s| state(s, false));
        let buried = reg.tombstones.values().filter_map(|s| state(s, true));
        live.chain(buried).collect()
    }

    /// A node's event goes out on this engine's stream when its session is placed there now;
    /// the node's other events, and every other node's, are dropped.
    pub(crate) fn relay_node_event(&self, node: &str, event: EngineEvent) {
        let session = match &event {
            EngineEvent::PipelineChanged { session_id, .. }
            | EngineEvent::SegmentServed { session_id, .. }
            | EngineEvent::SegmentAbandoned { session_id, .. } => Some(session_id.clone()),
            EngineEvent::HwFallback {
                session_id: Some(s),
                ..
            } => Some(s.clone()),
            EngineEvent::JobStarted { job_key, .. }
            | EngineEvent::JobEnded { job_key, .. }
            | EngineEvent::HwFallback { job_key, .. } => self.placed_by_job_key(node, job_key),
            _ => None,
        };
        let Some(s) = session
            .and_then(|sid| self.peek(&sid))
            .filter(|s| s.node().is_some_and(|n| n.id == node))
        else {
            return;
        };
        if let EngineEvent::PipelineChanged {
            quality, hw_accel, ..
        } = &event
        {
            // A node's own string: bounded before it is kept.
            let quality: String = quality.chars().take(MAX_RUNG_NAME).collect();
            let mut m = s.m.locked();
            m.quality = Some(quality.clone());
            m.served = Some((quality, *hw_accel));
        }
        self.events.emit(event);
    }

    /// The sid of the session on `node` whose run has job key `key`.
    fn placed_by_job_key(&self, node: &str, key: &str) -> Option<String> {
        let reg = self.reg.locked();
        reg.sessions
            .values()
            .filter(|s| s.node().is_some_and(|n| n.id == node))
            .find(|s| {
                [JobKind::Main, JobKind::Early, JobKind::Remux]
                    .iter()
                    .any(|k| s.key(*k) == key)
            })
            .map(|s| s.sid.clone())
    }

    /// A heartbeat of a placed session goes on to its node without the host waiting, one at a
    /// time per session (a beat is dropped while the last is in flight); a node that no longer
    /// holds the session has lost it, unless the session was placed elsewhere since.
    pub(crate) fn relay_beat(self: &Arc<Self>, s: &Arc<Session>, hb: &HeartbeatRequest) {
        let Some(node) = s.node() else { return };
        let Some(client) = self.nodes.client(&node.id) else {
            return;
        };
        if !s.begin_beat() {
            return;
        }
        let instance = self.nodes.instance(&node.id);
        let (rt, s, hb) = (self.clone(), s.clone(), hb.clone());
        tokio::spawn(async move {
            let answer = client.heartbeat(&s.sid, &hb).await;
            s.end_beat();
            match answer {
                Ok(r) if r.session_lost => {
                    rt.node_lost_session_on(&s.sid, &node.id, instance.as_deref())
                        .await;
                }
                Ok(_) => rt.nodes.contacted(&node.id),
                Err(_) => {}
            }
        });
    }

    /// Node `node` (as `instance`) says the session is not its: it is lost only if it is still
    /// placed there, not placed elsewhere since a delayed answer.
    pub(crate) async fn node_lost_session_on(
        self: &Arc<Self>,
        sid: &str,
        node: &str,
        instance: Option<&str>,
    ) {
        let still = self
            .peek(sid)
            .is_some_and(|s| s.node().is_some_and(|n| n.id == node))
            && self.nodes.instance(node).as_deref() == instance;
        if still {
            self.node_lost_session(sid).await;
        }
    }

    /// Takes the sessions placed on node `id` out of the front's hands: the pinned ones, live or
    /// buried, start relocating (P17); the other tombstones go; the other live ones (reservations
    /// excepted) are returned to be ended.
    pub(crate) fn lose_node_sessions(&self, id: &str, instance: Option<String>) -> Vec<String> {
        let mut reg = self.reg.locked();
        let on_node = |s: &Arc<Session>| s.node().is_some_and(|n| n.id == id);
        reg.tombstones.retain(|_, s| {
            let keep = s.pinned() && on_node(s);
            if keep {
                s.begin_relocation(instance.clone());
            }
            keep || !on_node(s)
        });
        let mut ended = vec![];
        for s in reg.sessions.values().filter(|s| on_node(s)) {
            if s.m.locked().reserved {
                continue;
            }
            if s.pinned() {
                s.begin_relocation(instance.clone());
            } else {
                ended.push(s.sid.clone());
            }
        }
        ended
    }

    /// A session lost its node (the node says it does not hold it): a pinned one relocates,
    /// the others end `node_lost`.
    pub(crate) async fn node_lost_session(self: &Arc<Self>, sid: &str) {
        // The node's instance is asked before the registry lock: a link never locks under it.
        let instance = self
            .peek(sid)
            .and_then(|s| s.node())
            .and_then(|n| self.nodes.attached_instance(&n.id));
        let relocating = {
            let reg = self.reg.locked();
            reg.sessions
                .get(sid)
                .filter(|s| s.pinned() && s.node().is_some())
                .map(|s| s.begin_relocation(instance))
                .is_some()
        };
        if !relocating {
            self.stop(sid, "node_lost").await;
        }
    }

    /// Node `id` is gone or no longer allowed: its sessions end `node_lost` (the player reopens,
    /// the new open is placed again).
    pub(crate) async fn node_lost(self: &Arc<Self>, id: &str) {
        // The node's instance is asked before the registry lock: a link never locks under it.
        let instance = self.nodes.attached_instance(id);
        let sids = self.lose_node_sessions(id, instance);
        self.end_lost(id, sids).await;
    }

    pub(crate) async fn end_lost(self: &Arc<Self>, id: &str, sids: Vec<String>) {
        for sid in sids {
            tracing::warn!(node = id, sid, "node lost, ending its session");
            self.stop(&sid, "node_lost").await;
        }
    }

    /// A push that moves the policy to `only`: the front runs no playback ffmpeg from now on, so
    /// every HLS session it holds ends `node_lost` (its player reopens, placed) and its tombstones go.
    pub(crate) async fn adopt_policy(self: &Arc<Self>, old: NodePolicy) {
        if old == NodePolicy::Only || self.node_policy() != NodePolicy::Only {
            return;
        }
        let local_hls = |s: &Arc<Session>| {
            s.node().is_none()
                && !s.relocating()
                && s.plan.kind != SessionKind::Directplay
                && s.plan.item.is_none()
        };
        let (ended, orphans, torn_down) = {
            let mut reg = self.reg.locked();
            let mut ended: Vec<Arc<Session>> = vec![];
            let mut moving: Vec<Arc<Session>> = vec![];
            for s in reg.sessions.values().filter(|s| local_hls(s)) {
                // A download keeps its sid: it moves to a node while its run here is torn down.
                if s.pinned() {
                    s.begin_relocation(None);
                    moving.push(s.clone());
                } else {
                    ended.push(s.clone());
                }
            }
            let torn_down: Vec<_> = moving
                .iter()
                .flat_map(|s| [JobKind::Main, JobKind::Early, JobKind::Remux].map(|k| s.key(k)))
                .filter_map(|key| reg.jobs.remove(&key))
                .collect();
            for s in &ended {
                reg.sessions.remove(&s.sid);
            }
            // A buried session of this engine can no longer be revived into a run here.
            reg.tombstones.retain(|_, s| s.node_id().is_some());
            (ended, super::take_orphans(&mut reg, now_ms()), torn_down)
        };
        super::kill_all(torn_down).await;
        for s in &ended {
            self.events.emit(EngineEvent::SessionEnded {
                session_id: s.sid.clone(),
                reason: "node_lost".into(),
            });
        }
        self.release(orphans, ended).await;
    }
}

pub(super) fn node_ref(c: &Cand, input_token: Option<String>) -> NodeRef {
    let n = c.node.as_ref().expect("a node candidate");
    NodeRef {
        id: n.member.id.clone(),
        name: n.member.name.clone(),
        device: c.device.clone(),
        device_name: c.device_name.clone(),
        input_token,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fliks_engine_core::api::DecU64;

    #[test]
    fn the_relayed_open_drops_both_forms_of_the_owner_rate() {
        let f: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../fixtures/decide/web-chrome-hevc-hdr10-mkv-nvenc-auto.json"
        ))
        .unwrap();
        let mut req: OpenSessionRequest = serde_json::from_value(serde_json::json!({
            "decide": f["input"],
            "rateBps": 9_007_199_254_740_992_u64,
            "rateBpsExact": "9007199254740993",
            "maxBitrateBpsExact": "9007199254740993",
        }))
        .unwrap();
        assert_eq!(req.rate_bps_value(), Some((1 << 53) + 1));
        let member: NodeMember = serde_json::from_value(serde_json::json!({
            "id": "t1", "name": "n", "url": "http://node:4849", "token": "fkn_x",
            "pathAccess": "shared",
        }))
        .unwrap();
        let out = forwarded(&req, "sid1", false, &member, None);
        assert_eq!((out.rate_bps, out.rate_bps_exact), (None, None));
        assert_eq!(out.rate_bps_value(), None);
        assert_eq!(out.max_bitrate_bps_exact, Some(DecU64((1 << 53) + 1)));
        let v = serde_json::to_value(&out).unwrap();
        assert!(v.get("rateBps").is_none() && v.get("rateBpsExact").is_none());
        req.set_rate_bps(None);
        assert_eq!(req.rate_bps_value(), None);
    }
}
