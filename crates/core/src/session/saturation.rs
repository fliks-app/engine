//! Whether an engine is too loaded to take another playback session: the signal every engine
//! computes from its own runs. Spec: `docs/spec/nodes.md` P6.
use super::throttle::Viewer;
use std::collections::HashMap;

/// A run younger than this is still starting: never behind.
pub const BEHIND_MIN_AGE_MS: i64 = 20_000;
/// A playing run is behind below this many segments of lead.
pub const BEHIND_LEAD_SEGMENTS: f64 = 2.0;
/// Lead records kept per run (one per tick, 5 s apart).
pub const LEAD_RECORDS: usize = 3;
/// A device or the CPU stays saturated this long after its last saturated tick.
pub const SATURATION_HOLD_MS: i64 = 30_000;

/// A run plays when a viewer that is neither pinned (a download) nor paused watches it.
pub fn run_plays(viewers: &[Viewer]) -> bool {
    viewers.iter().any(|v| !v.pinned && !v.paused)
}

/// The last [`LEAD_RECORDS`] leads of a playing run, in seconds.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LeadHistory(Vec<f64>);

impl LeadHistory {
    pub fn record(&mut self, lead: f64) {
        if self.0.len() == LEAD_RECORDS {
            self.0.remove(0);
        }
        self.0.push(lead);
    }

    /// The run stopped playing: its past leads say nothing about the next stretch.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// A playing run is behind when it is past its start-up, its latest lead is under two
    /// segments and has not grown over its records.
    pub fn behind(&self, age_ms: i64, segment_duration: f64) -> bool {
        let (Some(first), Some(last)) = (self.0.first(), self.0.last()) else {
            return false;
        };
        age_ms > BEHIND_MIN_AGE_MS
            && self.0.len() == LEAD_RECORDS
            && *last < BEHIND_LEAD_SEGMENTS * segment_duration
            && last <= first
    }
}

/// One playing run on the engine: the hardware device it holds, `None` for the CPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayingRun {
    pub device: Option<String>,
    pub behind: bool,
}

/// Saturation with its hold: the last tick each device and the CPU were seen saturated.
#[derive(Debug, Clone, Default)]
pub struct Saturation {
    cpu_at: Option<i64>,
    devices: HashMap<String, i64>,
}

impl Saturation {
    /// One tick. CPU: playing software runs reach the ffmpeg budget, or one is behind. Device:
    /// it cannot be used (`unusable`), or a playing run on it is behind.
    pub fn tick(
        &mut self,
        now_ms: i64,
        runs: &[PlayingRun],
        ffmpeg_slots: usize,
        unusable: &[String],
    ) {
        let software = || runs.iter().filter(|r| r.device.is_none());
        if software().count() >= ffmpeg_slots.max(1) || software().any(|r| r.behind) {
            self.cpu_at = Some(now_ms);
        }
        for r in runs.iter().filter(|r| r.behind) {
            if let Some(d) = &r.device {
                self.devices.insert(d.clone(), now_ms);
            }
        }
        for d in unusable {
            self.devices.insert(d.clone(), now_ms);
        }
        self.devices
            .retain(|_, at| now_ms - *at < SATURATION_HOLD_MS);
    }

    pub fn cpu(&self, now_ms: i64) -> bool {
        self.cpu_at
            .is_some_and(|at| now_ms - at < SATURATION_HOLD_MS)
    }

    pub fn device(&self, id: &str, now_ms: i64) -> bool {
        self.devices
            .get(id)
            .is_some_and(|at| now_ms - *at < SATURATION_HOLD_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer(pinned: bool, paused: bool) -> Viewer {
        Viewer {
            position: 0.0,
            last_requested_segment: None,
            pinned,
            paused,
        }
    }

    fn history(leads: &[f64]) -> LeadHistory {
        let mut h = LeadHistory::default();
        leads.iter().for_each(|l| h.record(*l));
        h
    }

    fn run(device: Option<&str>, behind: bool) -> PlayingRun {
        PlayingRun {
            device: device.map(String::from),
            behind,
        }
    }

    #[test]
    fn a_run_plays_for_an_unpinned_unpaused_viewer() {
        assert!(!run_plays(&[]));
        assert!(run_plays(&[viewer(false, false)]));
        assert!(!run_plays(&[viewer(true, false), viewer(false, true)]));
        assert!(run_plays(&[viewer(true, false), viewer(false, false)]));
    }

    #[test]
    fn history_keeps_the_last_three() {
        let h = history(&[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(h, history(&[2.0, 3.0, 4.0]));
    }

    #[test]
    fn behind_needs_age_records_a_low_lead_that_did_not_grow() {
        let seg = 6.0;
        let stuck = history(&[4.0, 4.0, 3.0]);
        assert!(stuck.behind(20_001, seg));
        assert!(!stuck.behind(20_000, seg));
        assert!(!history(&[4.0, 3.0]).behind(60_000, seg));
        assert!(!history(&[3.0, 4.0, 5.0]).behind(60_000, seg));
        // Not growing, but two segments ahead.
        assert!(!history(&[12.0, 12.0, 12.0]).behind(60_000, seg));
        assert!(history(&[12.0, 12.0, 11.9]).behind(60_000, seg));
        assert!(!LeadHistory::default().behind(60_000, seg));
        let mut h = stuck;
        h.clear();
        assert!(!h.behind(60_000, seg));
    }

    #[test]
    fn the_cpu_saturates_at_the_budget_or_on_a_behind_software_run() {
        let mut s = Saturation::default();
        s.tick(0, &[run(None, false), run(Some("gpu0"), false)], 2, &[]);
        assert!(!s.cpu(0));
        s.tick(5_000, &[run(None, false), run(None, false)], 2, &[]);
        assert!(s.cpu(5_000));
        let mut s = Saturation::default();
        s.tick(0, &[run(None, true)], 4, &[]);
        assert!(s.cpu(0));
        // A behind hardware run leaves the CPU alone.
        let mut s = Saturation::default();
        s.tick(0, &[run(Some("gpu0"), true)], 4, &[]);
        assert!(!s.cpu(0));
        // A zero budget still reads as one slot.
        let mut s = Saturation::default();
        s.tick(0, &[run(None, false)], 0, &[]);
        assert!(s.cpu(0));
    }

    #[test]
    fn a_device_saturates_when_unusable_or_a_run_on_it_is_behind() {
        let mut s = Saturation::default();
        s.tick(
            0,
            &[run(Some("gpu0"), true), run(Some("gpu1"), false)],
            4,
            &[],
        );
        assert!(s.device("gpu0", 0));
        assert!(!s.device("gpu1", 0));
        s.tick(5_000, &[], 4, &["gpu1".into()]);
        assert!(s.device("gpu1", 5_000));
    }

    #[test]
    fn saturation_holds_thirty_seconds() {
        let mut s = Saturation::default();
        s.tick(0, &[run(None, true), run(Some("gpu0"), true)], 4, &[]);
        s.tick(5_000, &[], 4, &[]);
        assert!(s.cpu(29_999) && s.device("gpu0", 29_999));
        assert!(!s.cpu(30_000) && !s.device("gpu0", 30_000));
        s.tick(40_000, &[], 4, &[]);
        assert!(s.devices.is_empty());
        // A later saturated tick restarts the hold.
        s.tick(50_000, &[run(None, true)], 4, &[]);
        assert!(s.cpu(79_999) && !s.cpu(80_000));
    }
}
