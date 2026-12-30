//! Pinned sessions of a lost node keep their sid and are placed again: the rounds, the candidates
//! in the order of `relocation_order`, the re-attach of a node that still holds the session, and
//! the wait of a request meanwhile. Spec: `docs/spec/nodes.md` P17.
use super::place::{Cand, OPEN_BUDGET, OPEN_CALL, forwarded, node_ref};
use super::session::{Admit, NodeCaps, TakeOver, node_full};
use super::{OpenError, Runtime, Session, now_ms};
use crate::lock::Locked;
use crate::nodes::CallError;
use fliks_engine_core::api::{
    EngineConfig, HostCaps, OpenSessionResponse, PathAccess, SessionKind,
};
use fliks_engine_core::session::{
    self as core_session, LostRun, Placement, RelocationCandidate, RelocationStep, Site,
    relocation_order, relocation_start_seconds, relocation_step, session_kind,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

impl Runtime {
    /// One pass over the relocating sessions: each whose round is due starts a placement try.
    pub(crate) fn relocate_tick(self: &Arc<Self>) {
        let (round, lifetime, now) = (self.nodes.pace().relocate, self.lifetime(), now_ms());
        let due: Vec<Arc<Session>> = {
            let reg = self.reg.locked();
            reg.sessions
                .values()
                .filter(|s| {
                    let mut m = s.m.locked();
                    let beat = m.last_beat_ms;
                    let Some(r) = m.relocating.as_mut() else {
                        return false;
                    };
                    if r.in_flight {
                        return false;
                    }
                    let step = relocation_step(
                        r.last_attempt_ms,
                        beat,
                        now,
                        &lifetime,
                        round.as_millis() as i64,
                    );
                    let attempt = step == RelocationStep::Attempt;
                    if attempt {
                        r.last_attempt_ms = Some(now);
                        r.in_flight = true;
                    }
                    attempt
                })
                .cloned()
                .collect()
        };
        for s in due {
            let rt = self.clone();
            tokio::spawn(async move { rt.relocate_one(s).await });
        }
    }

    /// One placement try; the next round starts once it is over.
    async fn relocate_one(self: &Arc<Self>, s: Arc<Session>) {
        self.relocate_round(&s).await;
        if let Some(r) = s.m.locked().relocating.as_mut() {
            r.in_flight = false;
            r.input_token = None;
        }
    }

    /// Places the session again: the lost node first, then the places running the same
    /// hardware, then the policy's order. A 409 there is a stale copy: deleted, tried next round.
    async fn relocate_round(self: &Arc<Self>, s: &Arc<Session>) {
        let Some(config) = self.config.locked().clone() else {
            return;
        };
        let Some(first) = self.caps() else { return };
        let Some(rel) = s.m.locked().relocating.clone() else {
            return;
        };
        let start = relocation_start_seconds(
            s.last_requested_segment(),
            s.plan.segment_duration,
            s.plan.source_fps,
        );
        let mut req = s.req.clone();
        req.start_at_s = Some(start);
        // No nodes configured any more: only the front is left.
        if config.nodes.is_none() {
            self.relocate_local(s, req, &config, &first);
            return;
        }
        // The session being placed is not counted against the node it is placed on.
        let Ok(cands) = self.candidates(&req, &config, &first, std::slice::from_ref(&s.sid)) else {
            return;
        };
        let lost = LostRun {
            node: rel.last.as_ref().map(|n| n.id.clone()).unwrap_or_default(),
            hw_accel: rel.lost_hw,
            device_name: rel.last.as_ref().and_then(|n| n.device_name.clone()),
        };
        let ordered = order_candidates(&lost, cands);
        let source = config.nodes.as_ref().and_then(|n| n.source_url.clone());
        let mut seen: Vec<String> = vec![];
        let deadline = Instant::now() + OPEN_BUDGET;
        for c in ordered {
            let Some(node) = &c.node else {
                if self.relocate_local(s, req.clone(), &config, &first) {
                    return;
                }
                continue;
            };
            // A node not yet reconciled may still hold the session: its listing decides first.
            if !node.settled || seen.contains(&node.member.id) {
                continue;
            }
            seen.push(node.member.id.clone());
            let Some(client) = self.nodes.client(&node.member.id) else {
                continue;
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            let token =
                (node.member.path_access == PathAccess::None).then(|| crate::random_hex(32));
            let me = node_ref(&c, token.clone());
            let caps = NodeCaps {
                id: me.id.clone(),
                max_sessions: node.member.max_sessions,
                max_transcodes: node.member.max_transcodes,
            };
            let kind = session_kind(c.decision.response.play_method);
            if self.node_full_for(s, &caps, kind) {
                continue;
            }
            if let Some(r) = s.m.locked().relocating.as_mut() {
                r.input_token.clone_from(&token);
            }
            let others = self.owner_has_other_session(s);
            let body = forwarded(
                &req,
                &s.sid,
                others,
                &node.member,
                source.as_deref().zip(token),
            );
            match client.open(&body, left.min(OPEN_CALL)).await {
                Ok(answer) if answer.session_id == s.sid => {
                    self.nodes.contacted(&me.id);
                    self.nodes.note_placed(&me.id, c.device.as_deref());
                    if !self.finish_relocation(s, &answer, me.clone(), &config, &first) {
                        self.nodes.delete_session(&me.id, &s.sid);
                    }
                    return;
                }
                // A stale copy of the sid on that node: gone now, the next round takes the place.
                Err(CallError::Conflict) => {
                    self.nodes.delete_session(&me.id, &s.sid);
                    return;
                }
                Err(CallError::Timeout | CallError::Other(_)) => {
                    self.nodes.delete_session(&me.id, &s.sid);
                }
                _ => {}
            }
        }
    }

    fn node_full_for(&self, s: &Session, caps: &NodeCaps, kind: SessionKind) -> bool {
        let lifetime = self.lifetime();
        let reg = self.reg.locked();
        node_full(
            &reg,
            caps,
            kind == SessionKind::Transcode,
            &[s.sid.as_str()],
            now_ms(),
            &lifetime,
        )
    }

    /// The owner holds another live session of this file anywhere.
    fn owner_has_other_session(&self, s: &Session) -> bool {
        let reg = self.reg.locked();
        reg.sessions
            .values()
            .any(|o| o.sid != s.sid && o.owner == s.owner && o.media_file_id == s.media_file_id)
    }

    /// The node's answer replaces the relocating session: its decision and hash, the guard armed
    /// (the init may differ), no event (the session never ended). False: it left, or was placed
    /// again, meanwhile.
    fn finish_relocation(
        self: &Arc<Self>,
        old: &Arc<Session>,
        answer: &OpenSessionResponse,
        node: crate::nodes::NodeRef,
        config: &Arc<EngineConfig>,
        first: &HostCaps,
    ) -> bool {
        let plan = core_session::plan(&old.req, &answer.decision, &config.streaming, first);
        let session = Arc::new(old.placed(answer, plan, node.clone(), true));
        {
            let mut reg = self.reg.locked();
            let waiting = reg
                .sessions
                .get(&old.sid)
                .is_some_and(|s| Arc::ptr_eq(s, old) && s.relocating());
            if !waiting {
                return false;
            }
            reg.sessions.insert(session.sid.clone(), session.clone());
        }
        self.relocated.notify_waiters();
        // A node lost since its sweep ran: the session relocates again.
        if self.nodes.is_down(&node.id) {
            let instance = self.nodes.attached_instance(&node.id);
            let reg = self.reg.locked();
            if reg
                .sessions
                .get(&session.sid)
                .is_some_and(|s| Arc::ptr_eq(s, &session))
            {
                session.begin_relocation(instance);
            }
        }
        true
    }

    /// The front takes the session back (the policy allows it and no node did): its own run,
    /// from the segment past the last served, on the same grid.
    fn relocate_local(
        self: &Arc<Self>,
        old: &Arc<Session>,
        mut req: fliks_engine_core::api::OpenSessionRequest,
        config: &Arc<EngineConfig>,
        first: &HostCaps,
    ) -> bool {
        if self.check_paths(&mut req).is_err() || self.cap_local_conversion(&mut req).is_err() {
            return false;
        }
        let (decision, caps, device) = self.decide_placed(&req.decide, first, &config.streaming);
        let plan = core_session::plan(&req, &decision, &config.streaming, &caps);
        let guard = {
            let mut g = old.m.locked().guard.clone();
            g.arm();
            g
        };
        let admit = Admit {
            decision,
            plan,
            device,
            node: None,
            reserved: false,
            caps: None,
            takes_over: Some(TakeOver {
                old: old.clone(),
                guard,
            }),
        };
        match self.admit(req, &old.sid, admit, config) {
            Ok(_) => {
                if let Some(n) = old.node_to_clean() {
                    self.nodes.delete_session(&n.id, &old.sid);
                }
                self.relocated.notify_waiters();
                true
            }
            Err(OpenError::Revoked) => false,
            Err(e) => {
                tracing::warn!(sid = old.sid, "relocation to the front refused: {e:?}");
                false
            }
        }
    }

    /// The node holds the relocating session still, under the instance it had: placed there
    /// again with its init (no guard to arm).
    pub(crate) fn reattach(&self, sid: &str) {
        let done = {
            let reg = self.reg.locked();
            reg.sessions.get(sid).is_some_and(|s| {
                let mut m = s.m.locked();
                match m.relocating.take() {
                    Some(r) if r.last.is_some() => {
                        m.node = r.last;
                        true
                    }
                    other => {
                        m.relocating = other;
                        false
                    }
                }
            })
        };
        if done {
            self.relocated.notify_waiters();
        }
    }

    /// A request of a relocating session waits for its new run, up to the segment wait; the
    /// session as it is then, or `None` when it is still relocating.
    pub(crate) async fn wait_relocated(&self, sid: &str) -> Option<Arc<Session>> {
        let deadline = tokio::time::Instant::now() + self.nodes.pace().relocating_wait;
        loop {
            let notified = self.relocated.notified();
            let s = self.peek(sid)?;
            if !s.relocating() {
                return Some(s);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return None;
            }
        }
    }

    /// Runs the relocation rounds for as long as the engine lives, from the first nodes config.
    pub(crate) fn ensure_relocation(self: &Arc<Self>) {
        if self
            .relocation_started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let rt = self.clone();
        tokio::spawn(async move {
            loop {
                let round = rt.nodes.pace().relocate;
                tokio::time::sleep(
                    (round / 4).clamp(Duration::from_millis(20), Duration::from_secs(1)),
                )
                .await;
                rt.relocate_tick();
            }
        });
    }
}

/// The policy's candidates in relocation order: the lost node, then the same hardware.
fn order_candidates(lost: &LostRun, cands: Vec<Cand>) -> Vec<Cand> {
    let key = |c: &Cand| {
        (
            c.node
                .as_ref()
                .map_or(Site::Local, |n| Site::Node(n.member.id.clone())),
            c.device.clone(),
        )
    };
    let described: Vec<RelocationCandidate> = cands
        .iter()
        .map(|c| {
            let (at, device) = key(c);
            RelocationCandidate {
                placement: Placement { at, device },
                hw_accel: c.decision.response.hw_accel,
                device_name: c.device_name.clone(),
            }
        })
        .collect();
    let mut rest = cands;
    relocation_order(lost, described)
        .into_iter()
        .filter_map(|rc| {
            let at = rest
                .iter()
                .position(|c| key(c) == (rc.placement.at.clone(), rc.placement.device.clone()))?;
            Some(rest.remove(at))
        })
        .collect()
}
