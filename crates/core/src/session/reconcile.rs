//! What the front does with a node's session list when it (re)connects, and which dropped
//! tombstones it deletes on the node. Spec: `docs/spec/nodes.md` P14.
use super::tombstone_revivable;
use crate::api::LifetimeConfig;
use std::collections::HashSet;

/// How the front holds a session whose last node is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontState {
    Placed,
    /// An open in flight: the node may or may not hold it yet.
    Reserved,
    /// A pinned session waiting to be placed again (P17), against its last node.
    Relocating,
    /// Tombstoned on the front while the node may still hold it, revivable: kept, never lost.
    Buried,
}

/// A front session as reconcile reads it: keyed on (sid, node).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontSession {
    pub sid: String,
    /// The node it is placed on, or the last one while relocating.
    pub node: String,
    pub state: FrontState,
    /// The node's `instanceId` when the session was last attached to it.
    pub instance_id: Option<String>,
}

/// A node's answer to `GET /v1/sessions` right after (re)connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeListing {
    pub node: String,
    pub instance_id: String,
    pub sids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcilePlan {
    /// Placed on this node and absent from its list: a node loss for each (P16, P17).
    pub lost: Vec<String>,
    /// Relocating, still held by the same instance: placed there again, same init.
    pub reattach: Vec<String>,
    /// Held by the node but not a front session of this node: DELETE it there.
    pub delete: Vec<String>,
}

/// Sessions placed on other nodes are never judged by this node's list.
pub fn reconcile(listing: &NodeListing, front: &[FrontSession]) -> ReconcilePlan {
    let listed: HashSet<&str> = listing.sids.iter().map(String::as_str).collect();
    let mut plan = ReconcilePlan::default();
    let mut kept: HashSet<&str> = HashSet::new();
    for s in front.iter().filter(|s| s.node == listing.node) {
        let held = listed.contains(s.sid.as_str());
        match s.state {
            FrontState::Placed if held => {
                kept.insert(&s.sid);
            }
            FrontState::Placed => plan.lost.push(s.sid.clone()),
            FrontState::Reserved | FrontState::Buried => {
                kept.insert(&s.sid);
            }
            FrontState::Relocating => {
                if held && s.instance_id.as_deref() == Some(listing.instance_id.as_str()) {
                    kept.insert(&s.sid);
                    plan.reattach.push(s.sid.clone());
                }
            }
        }
    }
    plan.delete = listing
        .sids
        .iter()
        .filter(|sid| !kept.contains(sid.as_str()))
        .cloned()
        .collect();
    plan
}

/// A buried session as the GC reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tombstone {
    pub sid: String,
    pub last_beat_ms: i64,
    pub pinned: bool,
}

/// The tombstones the GC drops for good: past the revive window, then the oldest beyond `max`.
/// A dropped placed session is DELETEd on its node, nothing earlier (the node's own clock
/// tombstones it meanwhile).
pub fn tombstones_to_drop(
    tombstones: &[Tombstone],
    now_ms: i64,
    cfg: &LifetimeConfig,
    max: usize,
) -> Vec<String> {
    let (mut keep, mut gone): (Vec<&Tombstone>, Vec<String>) = (vec![], vec![]);
    for t in tombstones {
        if tombstone_revivable(t.last_beat_ms, now_ms, t.pinned, cfg) {
            keep.push(t);
        } else {
            gone.push(t.sid.clone());
        }
    }
    if keep.len() > max {
        keep.sort_by_key(|t| t.last_beat_ms);
        gone.extend(keep.iter().take(keep.len() - max).map(|t| t.sid.clone()));
    }
    gone
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(sid: &str, node: &str, state: FrontState, instance: Option<&str>) -> FrontSession {
        FrontSession {
            sid: sid.into(),
            node: node.into(),
            state,
            instance_id: instance.map(String::from),
        }
    }

    fn listing(node: &str, instance: &str, sids: &[&str]) -> NodeListing {
        NodeListing {
            node: node.into(),
            instance_id: instance.into(),
            sids: sids.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn a_placed_session_absent_from_the_list_is_lost_and_a_listed_one_is_kept() {
        let front = [
            s("a", "t1", FrontState::Placed, Some("i1")),
            s("b", "t1", FrontState::Placed, Some("i1")),
        ];
        let p = reconcile(&listing("t1", "i1", &["a"]), &front);
        assert_eq!(p.lost, ["b"]);
        assert!(p.reattach.is_empty() && p.delete.is_empty());
    }

    #[test]
    fn a_buried_session_is_kept_listed_or_not_and_never_deleted() {
        let front = [s("a", "t1", FrontState::Buried, Some("i1"))];
        let held = reconcile(&listing("t1", "i1", &["a"]), &front);
        assert_eq!(held, ReconcilePlan::default());
        let gone = reconcile(&listing("t1", "i1", &[]), &front);
        assert_eq!(gone, ReconcilePlan::default());
    }

    #[test]
    fn a_relocating_session_is_reattached_only_under_the_same_instance() {
        let front = [s("a", "t1", FrontState::Relocating, Some("i1"))];
        let same = reconcile(&listing("t1", "i1", &["a"]), &front);
        assert_eq!(same.reattach, ["a"]);
        assert!(same.delete.is_empty() && same.lost.is_empty());
        // Held by another instance: a stale copy, deleted so the re-placement cannot 409.
        let other = reconcile(&listing("t1", "i2", &["a"]), &front);
        assert!(other.reattach.is_empty());
        assert_eq!(other.delete, ["a"]);
        // Gone with the node: it stays relocating, nothing to do.
        let gone = reconcile(&listing("t1", "i2", &[]), &front);
        assert_eq!(gone, ReconcilePlan::default());
    }

    #[test]
    fn a_session_the_front_does_not_place_here_is_deleted() {
        let front = [
            s("a", "t1", FrontState::Placed, Some("i1")),
            s("moved", "t2", FrontState::Placed, Some("j1")),
        ];
        let p = reconcile(&listing("t1", "i1", &["a", "moved", "unknown"]), &front);
        assert_eq!(p.delete, ["moved", "unknown"]);
        assert!(p.lost.is_empty());
    }

    #[test]
    fn other_nodes_sessions_are_never_judged_by_this_list() {
        let front = [
            s("x", "t2", FrontState::Placed, Some("j1")),
            s("y", "t2", FrontState::Relocating, Some("j1")),
        ];
        assert_eq!(
            reconcile(&listing("t1", "i1", &[]), &front),
            ReconcilePlan::default()
        );
    }

    #[test]
    fn a_reservation_is_neither_lost_nor_deleted() {
        let front = [s("r", "t1", FrontState::Reserved, None)];
        assert_eq!(
            reconcile(&listing("t1", "i1", &[]), &front),
            ReconcilePlan::default()
        );
        assert_eq!(
            reconcile(&listing("t1", "i1", &["r"]), &front),
            ReconcilePlan::default()
        );
    }

    fn tomb(sid: &str, beat: i64, pinned: bool) -> Tombstone {
        Tombstone {
            sid: sid.into(),
            last_beat_ms: beat,
            pinned,
        }
    }

    #[test]
    fn tombstones_drop_past_the_revive_window_pinned_ones_later() {
        let cfg = LifetimeConfig::default();
        let c = cfg.resolved();
        let now = 10_000_000_000;
        let past = now - i64::from(c.session_revive_ttl_ms) - 1;
        let window = i64::from(c.pinned_session_ttl_ms) + i64::from(c.pinned_revive_ttl_ms);
        let t = [
            tomb("fresh", now - 1000, false),
            tomb("old", past, false),
            tomb("pinned", past, true),
            tomb("pinned-gone", now - window - 1, true),
            tomb("pinned-last", now - window, true),
        ];
        assert_eq!(
            tombstones_to_drop(&t, now, &cfg, 100),
            ["old", "pinned-gone"]
        );
    }

    #[test]
    fn the_oldest_go_first_past_the_cap() {
        let cfg = LifetimeConfig::default();
        let now = 1_000_000;
        let t = [
            tomb("c", now - 10, false),
            tomb("a", now - 30, false),
            tomb("b", now - 20, false),
        ];
        assert_eq!(tombstones_to_drop(&t, now, &cfg, 3), Vec::<String>::new());
        assert_eq!(tombstones_to_drop(&t, now, &cfg, 1), ["a", "b"]);
    }
}
