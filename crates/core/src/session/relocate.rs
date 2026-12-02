//! A pinned session whose node is lost keeps its sid and is placed again: where to try, when,
//! from which segment, and whether the new run's init still matches what the client holds.
//! Spec: `docs/spec/nodes.md` P17.
use super::{Placement, Site, live_session_expired, segment_index_to_seconds};
use crate::api::{HwAccel, LifetimeConfig};
use std::collections::{HashMap, HashSet};

/// The re-placement tries once per round until the pinned TTL ends.
pub const RELOCATION_ROUND_MS: i64 = 10_000;

/// The run that was lost: where it ran and on what, the likeliest source of an identical init.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LostRun {
    pub node: String,
    pub hw_accel: HwAccel,
    pub device_name: Option<String>,
}

/// A place the policy offers (`place`), with what the init depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelocationCandidate {
    pub placement: Placement,
    pub hw_accel: HwAccel,
    pub device_name: Option<String>,
}

/// The lost node first (re-attached or opened again), then the candidates running the same
/// accelerator on the same device name, then the policy's own order.
pub fn relocation_order(
    lost: &LostRun,
    candidates: Vec<RelocationCandidate>,
) -> Vec<RelocationCandidate> {
    let rank = |c: &RelocationCandidate| {
        if c.placement.at == Site::Node(lost.node.clone()) {
            0
        } else if c.hw_accel == lost.hw_accel && c.device_name == lost.device_name {
            1
        } else {
            2
        }
    };
    let mut ordered = candidates;
    ordered.sort_by_key(rank);
    ordered
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelocationStep {
    /// A round ran less than [`RELOCATION_ROUND_MS`] ago.
    Wait,
    Attempt,
    /// The pinned session expired: nobody beats for it any more.
    GiveUp,
}

/// What a pinned relocating session does at `now_ms`, a round lasting `round_ms`
/// ([`RELOCATION_ROUND_MS`] outside tests).
pub fn relocation_step(
    last_attempt_ms: Option<i64>,
    last_beat_ms: i64,
    now_ms: i64,
    cfg: &LifetimeConfig,
    round_ms: i64,
) -> RelocationStep {
    if live_session_expired(last_beat_ms, true, now_ms, cfg) {
        RelocationStep::GiveUp
    } else if last_attempt_ms.is_none_or(|at| now_ms - at >= round_ms) {
        RelocationStep::Attempt
    } else {
        RelocationStep::Wait
    }
}

/// The start of the first segment past the last one served, on the session's own grid.
pub fn relocation_start_seconds(
    last_served: Option<u32>,
    segment_duration: f64,
    fps: Option<f64>,
) -> f64 {
    let first = last_served.map_or(0, |n| n.saturating_add(1));
    segment_index_to_seconds(first, segment_duration, fps)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardVerdict {
    Flow,
    /// 409 `download_restart`: the client must fetch the init again.
    Restart,
}

/// The sha256 of each init a pinned session served, per rendition, and the check after a
/// relocation or a local hardware fallback changed the run under it.
#[derive(Debug, Clone, Default)]
pub struct InitGuard {
    recorded: HashMap<String, String>,
    armed: bool,
    stale: HashSet<String>,
    /// Renditions compared since the guard was armed.
    checked: HashSet<String>,
}

impl InitGuard {
    /// An init was served or relayed: it is what the client holds from now on.
    pub fn record(&mut self, rendition: &str, digest: &str) {
        self.recorded.insert(rendition.into(), digest.into());
        self.stale.remove(rendition);
        self.checked.insert(rendition.into());
    }

    /// The renditions whose init the client holds.
    pub fn renditions(&self) -> Vec<String> {
        self.recorded.keys().cloned().collect()
    }

    /// The caller must fetch the rendition's current init and ask [`InitGuard::segment`]: the
    /// guard is armed and it has not compared this rendition since.
    pub fn needs_current(&self, rendition: &str) -> bool {
        self.armed && self.recorded.contains_key(rendition) && !self.checked.contains(rendition)
    }

    /// The run changed (relocation, `HwFallback`): the next segment of each rendition compares.
    /// A re-attach keeps the init and never arms it.
    pub fn arm(&mut self) {
        self.armed = true;
        self.checked.clear();
    }

    /// A segment is asked: `current` is the digest of the rendition's init on the run now.
    pub fn segment(&mut self, rendition: &str, current: &str) -> GuardVerdict {
        if !self.armed {
            return GuardVerdict::Flow;
        }
        if self.stale.contains(rendition) {
            return GuardVerdict::Restart;
        }
        match self.recorded.get(rendition) {
            Some(held) if held != current => {
                self.stale.insert(rendition.into());
                GuardVerdict::Restart
            }
            _ => {
                self.checked.insert(rendition.into());
                GuardVerdict::Flow
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(
        at: Site,
        hw: HwAccel,
        name: Option<&str>,
        device: Option<&str>,
    ) -> RelocationCandidate {
        RelocationCandidate {
            placement: Placement {
                at,
                device: device.map(String::from),
            },
            hw_accel: hw,
            device_name: name.map(String::from),
        }
    }

    fn node(id: &str) -> Site {
        Site::Node(id.into())
    }

    fn order(lost: &LostRun, c: Vec<RelocationCandidate>) -> Vec<String> {
        relocation_order(lost, c)
            .into_iter()
            .map(|c| match (c.placement.at, c.placement.device) {
                (Site::Local, d) => format!(".{}", d.unwrap_or_default()),
                (Site::Node(n), d) => format!("{n}/{}", d.unwrap_or_default()),
            })
            .collect()
    }

    #[test]
    fn order_is_the_lost_node_then_the_same_hardware_then_the_policy() {
        let lost = LostRun {
            node: "t1".into(),
            hw_accel: HwAccel::Nvenc,
            device_name: Some("RTX 4090".into()),
        };
        let policy = vec![
            cand(Site::Local, HwAccel::Vaapi, Some("Arc"), Some("l0")),
            cand(node("t2"), HwAccel::Nvenc, Some("RTX 3060"), Some("a")),
            cand(node("t2"), HwAccel::Nvenc, Some("RTX 4090"), Some("b")),
            cand(node("t1"), HwAccel::Nvenc, Some("RTX 4090"), Some("c")),
            cand(Site::Local, HwAccel::None, None, None),
        ];
        assert_eq!(order(&lost, policy), ["t1/c", "t2/b", ".l0", "t2/a", "."]);
    }

    #[test]
    fn a_software_run_prefers_a_cpu_the_same_way() {
        let lost = LostRun {
            node: "t1".into(),
            hw_accel: HwAccel::None,
            device_name: None,
        };
        let policy = vec![
            cand(node("t2"), HwAccel::Vaapi, Some("Arc"), Some("a")),
            cand(node("t2"), HwAccel::None, None, None),
        ];
        assert_eq!(order(&lost, policy), ["t2/", "t2/a"]);
    }

    #[test]
    fn a_round_runs_every_ten_seconds_until_the_pinned_ttl_ends() {
        let cfg = LifetimeConfig::default();
        let ttl = i64::from(cfg.resolved().pinned_session_ttl_ms);
        let now = 1_000_000_000;
        let beat = now - 1000;
        assert_eq!(
            relocation_step(None, beat, now, &cfg, RELOCATION_ROUND_MS),
            RelocationStep::Attempt
        );
        assert_eq!(
            relocation_step(Some(now - 9_999), beat, now, &cfg, RELOCATION_ROUND_MS),
            RelocationStep::Wait
        );
        assert_eq!(
            relocation_step(Some(now - 10_000), beat, now, &cfg, RELOCATION_ROUND_MS),
            RelocationStep::Attempt
        );
        assert_eq!(
            relocation_step(
                Some(now - 10_000),
                now - ttl - 1,
                now,
                &cfg,
                RELOCATION_ROUND_MS
            ),
            RelocationStep::GiveUp
        );
        assert_eq!(
            relocation_step(None, now - ttl, now, &cfg, RELOCATION_ROUND_MS),
            RelocationStep::Attempt
        );
    }

    #[test]
    fn the_restart_is_the_segment_past_the_last_served() {
        assert_eq!(relocation_start_seconds(None, 6.0, None), 0.0);
        assert_eq!(relocation_start_seconds(Some(0), 6.0, None), 6.0);
        assert_eq!(relocation_start_seconds(Some(274), 6.0, None), 275.0 * 6.0);
    }

    #[test]
    fn the_guard_compares_each_rendition_once_armed_until_its_init_is_fetched_again() {
        let mut g = InitGuard::default();
        g.record("720p", "aa");
        g.record("remux", "bb");
        // Not armed (no relocation yet, or a re-attach): nothing to compare.
        assert_eq!(g.segment("720p", "zz"), GuardVerdict::Flow);
        g.arm();
        assert_eq!(g.segment("720p", "aa"), GuardVerdict::Flow);
        assert_eq!(g.segment("720p", "cc"), GuardVerdict::Restart);
        // Still refused until the client fetched that init, even if asked again.
        assert_eq!(g.segment("720p", "cc"), GuardVerdict::Restart);
        // Another rendition is judged on its own.
        assert_eq!(g.segment("remux", "bb"), GuardVerdict::Flow);
        // The client fetches the new init: it is recorded, segments flow.
        g.record("720p", "cc");
        assert_eq!(g.segment("720p", "cc"), GuardVerdict::Flow);
        // A rendition never served has nothing recorded to differ from.
        assert_eq!(g.segment("480p", "dd"), GuardVerdict::Flow);
    }

    #[test]
    fn the_current_init_is_fetched_once_per_rendition_after_each_arming() {
        let mut g = InitGuard::default();
        g.record("720p", "aa");
        assert!(!g.needs_current("720p"), "not armed");
        g.arm();
        assert!(g.needs_current("720p") && !g.needs_current("480p"));
        assert_eq!(g.segment("720p", "aa"), GuardVerdict::Flow);
        assert!(
            !g.needs_current("720p"),
            "compared: segments flow without a fetch"
        );
        g.arm();
        assert!(g.needs_current("720p"), "a new change compares again");
        assert_eq!(g.segment("720p", "bb"), GuardVerdict::Restart);
        g.record("720p", "bb");
        assert!(!g.needs_current("720p"));
        assert_eq!(g.renditions(), ["720p"]);
    }
}
