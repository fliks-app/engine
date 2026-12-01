//! Placing a session on a node: the candidates, the reservation, the open forwarded under a
//! budget, the front's counts, node loss and the adoption of `only`.
//! Spec: `docs/spec/nodes.md` P5, P7, P10, P11, P16.
use super::session::{Admit, Admitted};
use super::{OpenError, Runtime, Session, now_ms};
use crate::lock::Locked;
use crate::nodes::{CallError, NodeRef};
use fliks_engine_core::api::{
    Decision, EngineConfig, EngineEvent, HostCaps, HwAccel, NodeMember, NodePolicy,
    OpenSessionRequest, OpenSessionResponse, PathAccess, SessionKind,
};
use fliks_engine_core::session::{
    self as core_session, BurnIn, LocalInput, NodeInput, PlaceRequest, Site, Slot,
    live_session_expired, place, session_kind,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Every node attempt of one open fits in this, so a node try plus a local open stay inside the
/// host's 10 s control timeout.
const OPEN_BUDGET: Duration = Duration::from_secs(4);
/// One node's answer to the open.
const OPEN_CALL: Duration = Duration::from_secs(3);

/// Where a session may run, with what the front's own decision for that place is.
struct Cand {
    node: Option<Node>,
    /// The device of the place; `None`: its CPU.
    device: Option<String>,
    decision: Decision,
    caps: HostCaps,
}

struct Node {
    member: NodeMember,
}

impl Cand {
    fn hardware(&self) -> bool {
        self.device.is_some() && self.decision.response.hw_accel != HwAccel::None
    }
}

/// The request as a node gets it: the front's limits, tags and replacement stay home.
fn forwarded(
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
    f.rate_bps = None;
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
        let now = now_ms();
        let reg = self.reg.locked();
        reg.sessions
            .values()
            .filter(|s| s.node().is_some_and(|n| n.id == id))
            .filter(|s| {
                !live_session_expired(s.m.locked().last_beat_ms, s.pinned(), now, &lifetime)
            })
            .fold((0, 0), |(n, t), s| {
                let transcode = s.served_kind() == SessionKind::Transcode;
                (n + 1, t + u32::from(transcode))
            })
    }

    /// The places `req` may run, in the policy's order, each with the front's decision for it
    /// (the nodes' as their own last report lets it be computed).
    fn candidates(
        &self,
        req: &OpenSessionRequest,
        config: &EngineConfig,
        first: &HostCaps,
    ) -> Result<Vec<Cand>, OpenError> {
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
                let (sessions, transcodes) = self.placed_counts(&v.member.id);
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
            Some(b) if b.text.is_some() || b.path.is_some() => BurnIn::Paths,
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
            let (caps, node) = match &p.at {
                Site::Local => {
                    let caps = p
                        .device
                        .as_deref()
                        .and_then(|id| {
                            self.hw
                                .snapshot()?
                                .device(id)
                                .map(|d| d.detected.host_caps())
                        })
                        .unwrap_or_else(|| first.clone());
                    (caps, None)
                }
                Site::Node(id) => {
                    let Some(v) = views.iter().find(|v| v.member.id == *id) else {
                        continue;
                    };
                    let Some(load) = &v.load else { continue };
                    let caps = match &p.device {
                        Some(d) => load
                            .devices
                            .iter()
                            .find(|x| x.id == *d)
                            .map(|x| x.host_caps.clone()),
                        None => Some(load.cpu.host_caps.clone()),
                    };
                    let Some(caps) = caps else { continue };
                    (
                        caps,
                        Some(Node {
                            member: v.member.clone(),
                        }),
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
        let ordered = self.candidates(&req, &config, &first)?;
        let local_ok = ordered.iter().any(|c| c.node.is_none());
        let tried: Vec<Cand> = ordered
            .into_iter()
            .take_while(|c| c.node.is_some())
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
        let c0 = &tried[0];
        let plan0 = core_session::plan(req, &c0.decision, &config.streaming, &c0.caps);
        let Admitted {
            session: reservation,
            others,
        } = match self.admit(
            req.clone(),
            &sid,
            Admit {
                decision: c0.decision.clone(),
                plan: plan0,
                device: None,
                node: Some(node_ref(c0, None)),
                reserved: true,
            },
            config,
        ) {
            Ok(a) => a,
            Err(e) => return Some(Err(e)),
        };
        let deadline = Instant::now() + OPEN_BUDGET;
        // A node that failed is out for this open, whichever of its devices came next.
        let mut failed: Vec<&str> = vec![];
        for c in &tried {
            let Some(node) = &c.node else { continue };
            if failed.contains(&node.member.id.as_str()) {
                continue;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let Some(client) = self.nodes.client(&node.member.id) else {
                continue;
            };
            let token =
                (node.member.path_access == PathAccess::None).then(|| crate::random_hex(32));
            let me = node_ref(c, token.clone());
            reservation.place_on(me.clone(), session_kind(c.decision.response.play_method));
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
                    return Some(self.finish_placed(&reservation, answer, me, config, first));
                }
                // A stale copy of the sid on that node: gone before the next try.
                Err(CallError::Conflict) => self.nodes.delete_session(&me.id, &sid),
                _ => {}
            }
            failed.push(&node.member.id);
        }
        self.drop_reservation(&reservation);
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
    ) -> Result<OpenSessionResponse, OpenError> {
        let plan = core_session::plan(&reservation.req, &answer.decision, &config.streaming, first);
        let session = Arc::new(reservation.placed(&answer, plan, node.clone()));
        let mut reg = self.reg.locked();
        // The reservation left meanwhile (revoked): the node's copy goes with it.
        let kept = reg
            .sessions
            .get(&reservation.sid)
            .is_some_and(|s| Arc::ptr_eq(s, reservation));
        if !kept {
            drop(reg);
            self.nodes.delete_session(&node.id, &reservation.sid);
            return Err(OpenError::Detecting);
        }
        reg.sessions.insert(session.sid.clone(), session.clone());
        drop(reg);
        self.events.emit(EngineEvent::SessionOpened {
            session: Box::new(self.snapshot(&session)),
        });
        Ok(answer)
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

    /// Node `id` is gone or no longer allowed: its sessions end `node_lost` (the player reopens,
    /// the new open is placed again); its tombstones go.
    pub(crate) async fn node_lost(self: &Arc<Self>, id: &str) {
        let sids: Vec<String> = {
            let mut reg = self.reg.locked();
            reg.tombstones
                .retain(|_, s| !s.node().is_some_and(|n| n.id == id));
            reg.sessions
                .values()
                .filter(|s| s.node().is_some_and(|n| n.id == id))
                .filter(|s| !s.m.locked().reserved)
                .map(|s| s.sid.clone())
                .collect()
        };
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
                && !s.pinned()
                && s.plan.kind != SessionKind::Directplay
                && s.plan.item.is_none()
        };
        let (ended, orphans) = {
            let mut reg = self.reg.locked();
            let ended: Vec<Arc<Session>> = reg
                .sessions
                .values()
                .filter(|s| local_hls(s))
                .cloned()
                .collect();
            for s in &ended {
                reg.sessions.remove(&s.sid);
            }
            reg.tombstones
                .retain(|_, s| s.node().is_some() || s.pinned());
            (ended, super::take_orphans(&mut reg, now_ms()))
        };
        for s in &ended {
            self.events.emit(EngineEvent::SessionEnded {
                session_id: s.sid.clone(),
                reason: "node_lost".into(),
            });
        }
        self.release(orphans, ended).await;
    }
}

fn node_ref(c: &Cand, input_token: Option<String>) -> NodeRef {
    let n = c.node.as_ref().expect("a node candidate");
    NodeRef {
        id: n.member.id.clone(),
        name: n.member.name.clone(),
        device: c.device.clone(),
        input_token,
    }
}
