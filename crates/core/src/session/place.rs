//! Where a playback session may run: the front's local devices and CPU, and the nodes' devices
//! and CPUs, in the order the policy tries them. Spec: `docs/spec/nodes.md` P5-P9.
use crate::api::{NodePolicy, NodeState, PathAccess};

/// A device (`device: Some`) or the CPU of one engine, as the placement reads its load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    pub device: Option<String>,
    pub saturated: bool,
    /// `playbackReads` of a device, `playbackRuns` of a CPU.
    pub load: u32,
    /// Sessions the front placed here since the node's last poll (0 for the front itself).
    pub pending: u32,
}

impl Slot {
    /// Unsaturated first, then the least loaded.
    fn rank(&self) -> (bool, u32) {
        (self.saturated, self.load + self.pending)
    }
}

/// The front's own candidates: its usable devices best first (`gpu_candidates` order) and its CPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalInput {
    pub devices: Vec<Slot>,
    pub cpu: Slot,
}

/// A node as the front's registry sees it, with its own counts (P7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInput {
    pub id: String,
    pub state: NodeState,
    pub path_access: PathAccess,
    pub max_sessions: Option<u32>,
    pub max_transcodes: Option<u32>,
    /// Placed live sessions, pinned, `relocating` and reservations included.
    pub sessions: u32,
    pub transcodes: u32,
    pub devices: Vec<Slot>,
    /// `None` until the node's first poll.
    pub cpu: Option<Slot>,
}

impl NodeInput {
    /// Room for one more transcode: the cap an admission checks once the candidate's own
    /// decision is known. A rung switch on a session already placed skips it (P7).
    pub fn has_transcode_room(&self) -> bool {
        self.max_transcodes.is_none_or(|m| self.transcodes < m)
    }

    fn has_session_room(&self) -> bool {
        self.max_sessions.is_none_or(|m| self.sessions < m)
    }
}

/// What the burn-in of the session reads (P9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BurnIn {
    None,
    /// An image track by `streamIndex`: overlaid from the input, any node reads it.
    Overlay,
    /// A text track or an external image file: read from a mapped path, `shared` nodes only.
    Paths,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaceRequest {
    pub policy: NodePolicy,
    /// The front has a `sourceUrl`: a `none` node can read the source from it.
    pub source_url: bool,
    pub burn_in: BurnIn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Site {
    Local,
    /// The node's id (`t<tokenId>`).
    Node(String),
}

/// One place to try: a device, or the CPU (`device: None`) of `at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub at: Site,
    pub device: Option<String>,
}

/// Under `only`, no node qualifies: the open is refused 503 `no_playback_node`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoPlaybackNode;

/// A node takes the session: `up`, under its session cap, able to read the source and the burn-in.
fn node_qualifies(n: &NodeInput, r: &PlaceRequest) -> bool {
    n.state == NodeState::Up
        && n.has_session_room()
        && (n.path_access == PathAccess::Shared || (r.source_url && r.burn_in != BurnIn::Paths))
}

fn placement(at: &Site, s: &Slot) -> Placement {
    Placement {
        at: at.clone(),
        device: s.device.clone(),
    }
}

/// The places to try, in order. The caller keeps the first device whose decision encodes in
/// hardware (checking `has_transcode_room` on a node), else the first CPU: the policy's
/// software fallback. The CPUs come after the devices, except under `prefer` and `only` where
/// the nodes' CPUs precede the front.
pub fn place(
    r: &PlaceRequest,
    local: &LocalInput,
    nodes: &[NodeInput],
) -> Result<Vec<Placement>, NoPlaybackNode> {
    let qualifying: Vec<&NodeInput> = nodes.iter().filter(|n| node_qualifies(n, r)).collect();
    let ranked = |pick: &dyn Fn(&NodeInput) -> Vec<&Slot>| {
        let mut v: Vec<(Placement, &Slot)> = qualifying
            .iter()
            .flat_map(|n| {
                let at = Site::Node(n.id.clone());
                pick(n).into_iter().map(move |s| (placement(&at, s), s))
            })
            .collect();
        v.sort_by_key(|(_, s)| s.rank());
        v
    };
    let node_devices = ranked(&|n| n.devices.iter().collect());
    let node_cpus = ranked(&|n| n.cpu.iter().collect());
    let local_devices = || {
        local
            .devices
            .iter()
            .map(|s| (placement(&Site::Local, s), s))
    };
    let front_cpu = (placement(&Site::Local, &local.cpu), &local.cpu);
    let out: Vec<(Placement, &Slot)> = match r.policy {
        NodePolicy::Local => local_devices()
            .chain(node_devices)
            .chain([front_cpu])
            .collect(),
        NodePolicy::Spill => {
            let mut v = vec![];
            for saturated in [false, true] {
                v.extend(local_devices().filter(|(_, s)| s.saturated == saturated));
                v.extend(
                    node_devices
                        .iter()
                        .filter(|(_, s)| s.saturated == saturated)
                        .cloned(),
                );
            }
            // The front stays first while it keeps up, the nodes by load once it does not.
            let mut cpus: Vec<_> = [front_cpu].into_iter().chain(node_cpus).collect();
            cpus.sort_by_key(|(p, s)| (s.saturated, p.at != Site::Local, s.load + s.pending));
            v.extend(cpus);
            v
        }
        NodePolicy::Prefer => node_devices
            .into_iter()
            .chain(node_cpus)
            .chain(local_devices())
            .chain([front_cpu])
            .collect(),
        NodePolicy::Only => node_devices.into_iter().chain(node_cpus).collect(),
    };
    if out.is_empty() {
        return Err(NoPlaybackNode);
    }
    Ok(out.into_iter().map(|(p, _)| p).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(device: Option<&str>, saturated: bool, load: u32) -> Slot {
        Slot {
            device: device.map(String::from),
            saturated,
            load,
            pending: 0,
        }
    }

    fn local() -> LocalInput {
        LocalInput {
            devices: vec![slot(Some("l0"), false, 0), slot(Some("l1"), true, 3)],
            cpu: slot(None, false, 0),
        }
    }

    fn node(id: &str, devices: Vec<Slot>, cpu: Slot) -> NodeInput {
        NodeInput {
            id: id.into(),
            state: NodeState::Up,
            path_access: PathAccess::Shared,
            max_sessions: None,
            max_transcodes: None,
            sessions: 0,
            transcodes: 0,
            devices,
            cpu: Some(cpu),
        }
    }

    fn nodes() -> Vec<NodeInput> {
        vec![
            node("ta", vec![slot(Some("a0"), true, 1)], slot(None, false, 2)),
            node(
                "tb",
                vec![slot(Some("b0"), false, 4), slot(Some("b1"), false, 1)],
                slot(None, false, 0),
            ),
        ]
    }

    fn req(policy: NodePolicy) -> PlaceRequest {
        PlaceRequest {
            policy,
            source_url: false,
            burn_in: BurnIn::None,
        }
    }

    /// `l0` local device, `tb/b1` node device, `ta` CPU of node ta, `.` the front's CPU.
    fn names(r: Result<Vec<Placement>, NoPlaybackNode>) -> Vec<String> {
        r.unwrap()
            .into_iter()
            .map(|p| match (p.at, p.device) {
                (Site::Local, None) => ".".into(),
                (Site::Local, Some(d)) => d,
                (Site::Node(n), None) => n,
                (Site::Node(n), Some(d)) => format!("{n}/{d}"),
            })
            .collect()
    }

    fn run(policy: NodePolicy, nodes: &[NodeInput]) -> Vec<String> {
        names(place(&req(policy), &local(), nodes))
    }

    #[test]
    fn local_tries_local_devices_then_node_devices_then_the_front_cpu() {
        assert_eq!(
            run(NodePolicy::Local, &nodes()),
            ["l0", "l1", "tb/b1", "tb/b0", "ta/a0", "."]
        );
    }

    #[test]
    fn spill_goes_by_saturation_then_site_and_spills_software_when_the_front_is_full() {
        assert_eq!(
            run(NodePolicy::Spill, &nodes()),
            ["l0", "tb/b1", "tb/b0", "l1", "ta/a0", ".", "tb", "ta"]
        );
        let mut l = local();
        l.cpu.saturated = true;
        assert_eq!(
            names(place(&req(NodePolicy::Spill), &l, &nodes())),
            ["l0", "tb/b1", "tb/b0", "l1", "ta/a0", "tb", "ta", "."]
        );
    }

    #[test]
    fn prefer_puts_every_node_before_the_front() {
        assert_eq!(
            run(NodePolicy::Prefer, &nodes()),
            ["tb/b1", "tb/b0", "ta/a0", "tb", "ta", "l0", "l1", "."]
        );
        assert_eq!(run(NodePolicy::Prefer, &[]), ["l0", "l1", "."]);
    }

    #[test]
    fn only_never_names_the_front_and_refuses_when_no_node_qualifies() {
        assert_eq!(
            run(NodePolicy::Only, &nodes()),
            ["tb/b1", "tb/b0", "ta/a0", "tb", "ta"]
        );
        assert_eq!(
            place(&req(NodePolicy::Only), &local(), &[]),
            Err(NoPlaybackNode)
        );
    }

    #[test]
    fn a_node_that_is_not_up_or_is_full_is_filtered_out() {
        for state in [
            NodeState::Connecting,
            NodeState::Updating,
            NodeState::Down,
            NodeState::Unauthorized,
            NodeState::Incompatible,
            NodeState::Misconfigured,
        ] {
            let mut n = nodes();
            n[1].state = state;
            assert_eq!(run(NodePolicy::Only, &n), ["ta/a0", "ta"], "{state:?}");
        }
        let mut n = nodes();
        n[1].max_sessions = Some(3);
        n[1].sessions = 3;
        assert_eq!(run(NodePolicy::Only, &n), ["ta/a0", "ta"]);
        n[1].sessions = 2;
        assert_eq!(run(NodePolicy::Only, &n).len(), 5);
        n[0].max_sessions = Some(1);
        n[0].sessions = 1;
        n[1].max_sessions = Some(1);
        n[1].sessions = 1;
        assert_eq!(
            place(&req(NodePolicy::Only), &local(), &n),
            Err(NoPlaybackNode)
        );
        assert_eq!(run(NodePolicy::Local, &n), ["l0", "l1", "."]);
    }

    #[test]
    fn a_none_node_needs_a_source_url_and_a_burn_in_it_can_read() {
        let mut n = nodes();
        n[1].path_access = PathAccess::None;
        let with = |source_url, burn_in| {
            names(place(
                &PlaceRequest {
                    policy: NodePolicy::Only,
                    source_url,
                    burn_in,
                },
                &local(),
                &n,
            ))
        };
        assert_eq!(with(false, BurnIn::None), ["ta/a0", "ta"]);
        assert_eq!(with(true, BurnIn::None).len(), 5);
        assert_eq!(with(true, BurnIn::Overlay).len(), 5);
        assert_eq!(with(true, BurnIn::Paths), ["ta/a0", "ta"]);
        // A `shared` node reads any burn-in without the source URL.
        assert_eq!(with(false, BurnIn::Paths), ["ta/a0", "ta"]);
    }

    #[test]
    fn sessions_placed_since_the_last_poll_count_in_the_ranking() {
        let mut n = nodes();
        n[1].devices[1].pending = 4;
        assert_eq!(
            run(NodePolicy::Only, &n),
            ["tb/b0", "tb/b1", "ta/a0", "tb", "ta"]
        );
        n[1].devices[1].pending = 2;
        assert_eq!(run(NodePolicy::Only, &n)[..2], ["tb/b1", "tb/b0"]);
    }

    #[test]
    fn a_node_without_a_cpu_reading_offers_devices_only() {
        let mut n = nodes();
        n[0].cpu = None;
        assert_eq!(run(NodePolicy::Only, &n), ["tb/b1", "tb/b0", "ta/a0", "tb"]);
    }

    #[test]
    fn the_transcode_cap_is_the_callers_check_on_the_candidates_decision() {
        let mut n = node("ta", vec![], slot(None, false, 0));
        assert!(n.has_transcode_room());
        n.max_transcodes = Some(2);
        n.transcodes = 1;
        assert!(n.has_transcode_room());
        n.transcodes = 2;
        assert!(!n.has_transcode_room());
        // A node at its transcode cap still takes a session (a remux).
        n.max_sessions = Some(5);
        assert_eq!(names(place(&req(NodePolicy::Only), &local(), &[n])), ["ta"]);
    }
}
