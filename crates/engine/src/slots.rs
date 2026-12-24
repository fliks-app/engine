//! One ffmpeg slot budget for the whole engine: playback takes a slot at once, background runs
//! queue and are preempted while playback needs the machine. Spec: `docs/spec/jobs.md` section 3.
use crate::lock::Locked;
use fliks_engine_core::api::{JobPriority, PauseReason};
use fliks_engine_core::session::{PlayingRun, Saturation};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use tokio::sync::{oneshot, watch};

/// Memory counted for one run (a 4K software decode holds about 350 MB), and left to the host.
const RUN_MEMORY: u64 = 512 << 20;

/// `cores - 1`, bounded by the memory the engine may use; at least 1.
/// [ts:common/utils/ffmpeg-slots.ts:47-54]
pub fn auto_size() -> usize {
    size_for(cpu_quota(), crate::karaoke::memory::limit())
}

fn size_for(cores: usize, memory: Option<u64>) -> usize {
    let fit = memory.map_or(usize::MAX, |m| {
        (m.saturating_sub(RUN_MEMORY) / RUN_MEMORY) as usize
    });
    cores.saturating_sub(1).min(fit).max(1)
}

/// Cores this process may use. `available_parallelism` already applies affinity and cgroup quotas.
pub fn cpu_quota() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .max(1)
}

/// Consecutive hardware failures after which a device is skipped, for [`COOL_OFF`].
const MAX_FAILURES: u32 = 3;
const COOL_OFF: std::time::Duration = std::time::Duration::from_secs(60);

/// A device in its failure cool-off: skipped by placement and reported saturated.
fn in_cool_off((n, at): &(u32, std::time::Instant)) -> bool {
    *n >= MAX_FAILURES && at.elapsed() < COOL_OFF
}
/// The CPU as an optimization device.
pub const CPU_DEVICE: &str = "cpu";
const DEFAULT_CPU_WEIGHT: usize = 2;
const DEFAULT_GPU_RESERVE: usize = 1;
/// Below every `JobPriority`: an optimization that never ran yields to any other background work.
const OPTIMIZE_RANK: u8 = 3;
/// A started optimization ranks with `Low`.
const STARTED_RANK: u8 = 2;

/// Why a waiting entry does not start, written by `rebalance` for the job that owns the entry.
pub type Why = Arc<Mutex<Option<PauseReason>>>;

/// What an optimization keeps across its ffmpeg runs: its rank (raised to [`STARTED_RANK`] at the
/// first grant), its age (the first run's, so later runs keep their place) and its wait reason.
#[derive(Clone)]
pub struct OptJob {
    rank: Arc<AtomicU8>,
    age: Arc<AtomicU64>,
    pub why: Why,
}

impl Default for OptJob {
    fn default() -> Self {
        Self {
            rank: Arc::new(AtomicU8::new(OPTIMIZE_RANK)),
            age: Arc::new(AtomicU64::new(u64::MAX)),
            why: Why::default(),
        }
    }
}

/// The device an optimization run holds; `gpu` runs take no CPU budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lane {
    pub device: String,
}

impl Lane {
    pub fn new(device: impl Into<String>) -> Self {
        Self {
            device: device.into(),
        }
    }

    pub fn cpu() -> Self {
        Self::new(CPU_DEVICE)
    }

    pub fn gpu(&self) -> bool {
        self.device != CPU_DEVICE
    }
}

struct Entry {
    id: u64,
    /// Tie-break within a rank; the id, or an optimization's first run's.
    age: u64,
    why: Why,
    /// Lower first: priority, optimization last, read live (a raised job's). Ties by `id` (age).
    rank: Arc<AtomicU8>,
    /// Share of the CPU budget; `None` for an optimization, whose lane weight is read live.
    weight: Option<usize>,
    lane: Option<Lane>,
    /// Set for a synchronous host call or a job raised to `High`: the session hold skips it.
    exempt: Arc<AtomicBool>,
}

impl Entry {
    fn rank(&self) -> u8 {
        self.rank.load(Relaxed)
    }

    /// Whether a session hold applies: not `High` work, not an exempt entry.
    fn holdable(&self) -> bool {
        self.rank() > 0 && !self.exempt.load(Relaxed)
    }

    /// Bounded to `size`: a run never needs more than the whole budget.
    fn cost(&self, st: &State) -> usize {
        self.weight
            .unwrap_or_else(|| lane_weight(st, self.lane.as_ref()))
            .min(st.size.max(1))
    }

    fn gpu_device(&self) -> Option<&str> {
        self.lane
            .as_ref()
            .filter(|l| l.gpu())
            .map(|l| l.device.as_str())
    }
}

struct Waiter {
    e: Entry,
    grant: oneshot::Sender<watch::Receiver<Option<PauseReason>>>,
}

struct Holder {
    e: Entry,
    /// Why the run is preempted; `None` while it may run.
    tx: watch::Sender<Option<PauseReason>>,
}

struct State {
    size: usize,
    /// Software playback runs. These consume the CPU budget.
    playback: usize,
    /// Hardware playback reads by device. They do not consume the CPU budget; sprites still see them.
    gpu_reads: HashMap<String, usize>,
    /// Background holders in grant order.
    running: Vec<Holder>,
    /// Waiting by (rank, age).
    queue: Vec<Waiter>,
    next_id: u64,
    /// Weight of a software optimization (`workerSettings.cpuWeight`).
    cpu_weight: usize,
    /// Hardware reads on a device that pause its GPU optimization; 0 never pauses.
    gpu_reserve: usize,
    /// Per-device override of `gpu_reserve`.
    device_reserve: HashMap<String, usize>,
    /// Consecutive hardware failures per device and when the last one happened.
    failures: HashMap<String, (u32, std::time::Instant)>,
    /// Optimizations at once per device, outside the background job limit.
    device_limit: HashMap<String, usize>,
    /// Playback saturation of the CPU and the devices (`core::session::saturation`).
    saturation: Saturation,
    /// A live video session reads library files: Normal and Low background work and every
    /// optimization yield the whole machine, GPU lanes included. `High` work is exempt.
    held: bool,
    /// Optimizations restart rather than suspend: a hold costs them all progress.
    restart: bool,
    /// When the last hold ended.
    clear_since: Option<std::time::Instant>,
    /// How long a hold must have been clear before a restart-mode optimization may start.
    restart_cooldown: std::time::Duration,
}

/// A restart-mode optimization starts only after the machine was free this long.
const RESTART_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(180);

pub struct Slots {
    st: Mutex<State>,
}

impl Slots {
    pub fn new(size: usize) -> Arc<Self> {
        Arc::new(Self {
            st: Mutex::new(State {
                size,
                playback: 0,
                gpu_reads: HashMap::new(),
                running: vec![],
                queue: vec![],
                next_id: 0,
                cpu_weight: DEFAULT_CPU_WEIGHT,
                gpu_reserve: DEFAULT_GPU_RESERVE,
                device_reserve: HashMap::new(),
                failures: HashMap::new(),
                device_limit: HashMap::new(),
                saturation: Saturation::default(),
                held: false,
                restart: false,
                clear_since: None,
                restart_cooldown: RESTART_COOLDOWN,
            }),
        })
    }

    /// `streaming.ffmpegSlots`: absent or 0 restores the derived size.
    pub fn set_size(&self, configured: Option<u32>) {
        let mut st = self.st.locked();
        st.size = configured
            .filter(|n| *n > 0)
            .map_or_else(auto_size, |n| n as usize);
        rebalance(&mut st);
    }

    pub fn size(&self) -> usize {
        self.st.locked().size
    }

    /// The weight of a software optimization run.
    pub fn cpu_weight(&self) -> usize {
        self.st.locked().cpu_weight
    }

    /// The host's optimization settings (hello, settings feed): the CPU weight of a software run and the
    /// hardware reads on a GPU that pause its background jobs.
    pub fn set_optimize(&self, cpu_weight: Option<u32>, gpu_reserve: Option<u32>) {
        let mut st = self.st.locked();
        st.cpu_weight = cpu_weight.map_or(DEFAULT_CPU_WEIGHT, |w| (w as usize).max(1));
        st.gpu_reserve = gpu_reserve.map_or(DEFAULT_GPU_RESERVE, |n| n as usize);
        rebalance(&mut st);
    }

    /// Hardware reads on `device` that pause its GPU optimization; `None` goes back to the
    /// global reserve, 0 never pauses.
    pub fn set_device_reserve(&self, device: &str, reserve: Option<u32>) {
        let mut st = self.st.locked();
        match reserve {
            Some(n) => st.device_reserve.insert(device.into(), n as usize),
            None => st.device_reserve.remove(device),
        };
        rebalance(&mut st);
    }

    /// Optimizations a device runs at once (default 1).
    pub fn set_device_limit(&self, device: &str, max_jobs: u32) {
        let mut st = self.st.locked();
        st.device_limit
            .insert(device.into(), max_jobs.max(1) as usize);
        rebalance(&mut st);
    }

    /// Whether a live video session holds the background work; `restart` is how optimizations
    /// yield (killed instead of suspended), which makes them wait out `restart_cooldown` after it.
    pub fn set_held(&self, held: bool, restart: bool) {
        let mut st = self.st.locked();
        if st.held && !held {
            st.clear_since = Some(std::time::Instant::now());
        } else if held {
            st.clear_since = None;
        }
        st.held = held;
        st.restart = restart;
        rebalance(&mut st);
    }

    #[cfg(test)]
    pub fn set_restart_cooldown(&self, d: std::time::Duration) {
        self.st.locked().restart_cooldown = d;
    }

    pub fn held(&self) -> bool {
        self.st.locked().held
    }

    /// Playback runs in use, software and hardware (a throttled run's excluded).
    pub fn playback_in_use(&self) -> usize {
        let st = self.st.locked();
        st.playback + st.gpu_reads.values().sum::<usize>()
    }

    /// Software playback runs, the ones on the CPU budget.
    pub fn software_playback(&self) -> usize {
        self.st.locked().playback
    }

    /// The CPU budget in use: software playback plus the weight of the background runs not paused.
    pub fn cpu_in_use(&self) -> usize {
        let st = self.st.locked();
        let background: usize = st
            .running
            .iter()
            .filter(|h| h.tx.borrow().is_none())
            .map(|h| h.e.cost(&st))
            .sum();
        st.playback + background
    }

    /// Optimizations running on `device`, paused ones excluded.
    pub fn optimize_runs(&self, device: &str) -> usize {
        let st = self.st.locked();
        st.running
            .iter()
            .filter(|h| h.e.gpu_device() == Some(device) && h.tx.borrow().is_none())
            .count()
    }

    /// Hardware playback reads on `device`.
    pub fn gpu_reads(&self, device: &str) -> usize {
        self.st.locked().gpu_reads.get(device).copied().unwrap_or(0)
    }

    /// `-threads` for a run about to start: the cores split with the software runs already going
    /// (floor of 2), so concurrent transcodes share the CPU instead of each taking all of it.
    pub fn encode_threads(&self) -> u32 {
        let quota = cpu_quota();
        (quota / (self.st.locked().playback + 1)).max(2.min(quota)) as u32
    }

    /// Threads of a software optimization: its weight's share of the cores, `weight x quota / size`.
    pub fn optimize_threads(&self) -> u32 {
        let st = self.st.locked();
        let weight = st.cpu_weight.min(st.size.max(1));
        (weight * cpu_quota() / st.size.max(1)).max(1) as u32
    }

    /// Background runs queued for a slot.
    pub fn waiting(&self) -> usize {
        self.st.locked().queue.len()
    }

    /// Never waits: playback runs first, past the size if need be.
    /// A playback run on `device` (`None` = software, on the CPU budget).
    pub fn playback_on(self: &Arc<Self>, device: Option<&str>) -> PlaybackSlot {
        let device = device.map(String::from);
        self.playback_delta(true, device.as_deref());
        PlaybackSlot {
            slots: self.clone(),
            idle: Mutex::new(false),
            device,
        }
    }

    /// `devices` least loaded first: fewest reads, then no background job, then the order given.
    pub fn rank_gpus(&self, devices: &[String]) -> Vec<String> {
        let st = self.st.locked();
        let mut ranked = devices.to_vec();
        ranked.sort_by_key(|d| {
            (
                st.gpu_reads.get(d).copied().unwrap_or(0),
                on_device(&st, d) > 0,
            )
        });
        ranked
    }

    /// A hardware run on `device` failed.
    pub fn device_failed(&self, device: &str) {
        let mut st = self.st.locked();
        let f = st
            .failures
            .entry(device.into())
            .or_insert((0, std::time::Instant::now()));
        *f = (f.0 + 1, std::time::Instant::now());
    }

    /// A hardware run on `device` ran: its failures are forgiven.
    pub fn device_ok(&self, device: &str) {
        self.st.locked().failures.remove(device);
    }

    /// False while `device` has failed [`MAX_FAILURES`] times in a row and the cool-off lasts.
    pub fn device_usable(&self, device: &str) -> bool {
        self.st
            .locked()
            .failures
            .get(device)
            .is_none_or(|f| !in_cool_off(f))
    }

    /// One saturation tick over the engine's playing runs; a device in cool-off counts as saturated.
    pub fn note_saturation(&self, now_ms: i64, runs: &[PlayingRun]) {
        let mut st = self.st.locked();
        let unusable: Vec<String> = st
            .failures
            .iter()
            .filter(|(_, f)| in_cool_off(f))
            .map(|(d, _)| d.clone())
            .collect();
        let size = st.size;
        st.saturation.tick(now_ms, runs, size, &unusable);
    }

    /// Playback cannot take more on the CPU: the ffmpeg budget is used or a run falls behind.
    pub fn cpu_saturated(&self, now_ms: i64) -> bool {
        self.st.locked().saturation.cpu(now_ms)
    }

    pub fn device_saturated(&self, device: &str, now_ms: i64) -> bool {
        self.st.locked().saturation.device(device, now_ms)
    }

    /// Waits for a background slot of `weight` CPU shares: FIFO within a priority. Dropping the
    /// future leaves the queue.
    pub async fn background(
        self: &Arc<Self>,
        priority: JobPriority,
        weight: usize,
    ) -> BackgroundSlot {
        self.background_as(priority, weight, Arc::default()).await
    }

    /// `background` for a caller whose `exempt` flag, read live, lifts the session hold.
    pub async fn background_as(
        self: &Arc<Self>,
        priority: JobPriority,
        weight: usize,
        exempt: Arc<AtomicBool>,
    ) -> BackgroundSlot {
        let rank = Arc::new(AtomicU8::new(rank_of(priority)));
        self.background_ranked(rank, weight, exempt, Why::default())
            .await
    }

    /// `background_as` with a rank the caller may lower later (`Slots::set_rank` applies it); `why`
    /// tells the caller what the wait is for.
    pub async fn background_ranked(
        self: &Arc<Self>,
        rank: Arc<AtomicU8>,
        weight: usize,
        exempt: Arc<AtomicBool>,
        why: Why,
    ) -> BackgroundSlot {
        let (age, w) = (Arc::new(AtomicU64::new(u64::MAX)), Some(weight.max(1)));
        self.enter(rank, age, w, None, exempt, why).await
    }

    /// Changes a queued or running entry's shared rank under the lock and re-sorts.
    pub fn set_rank(&self, rank: &AtomicU8, to: u8) {
        let mut st = self.st.locked();
        rank.store(to, Relaxed);
        rebalance(&mut st);
    }

    /// An optimization run on `lane`. The job's first run queues below all other background work;
    /// once granted, its runs rank with `Low` and keep the first run's age. A CPU lane weighs the
    /// setting's `cpuWeight`, a GPU lane no CPU at all; both count against the device's own limit.
    pub async fn optimize(self: &Arc<Self>, lane: Lane, job: OptJob) -> BackgroundSlot {
        let OptJob { rank, age, why } = job;
        self.enter(rank, age, None, Some(lane), Arc::default(), why)
            .await
    }

    /// Why a new optimization on `lane` could not start now, by the same checks as `rebalance`;
    /// `None` when it could. A device in failure cool-off reports `cool_off`.
    pub fn pause_reason_for(&self, lane: &Lane) -> Option<PauseReason> {
        let st = self.st.locked();
        let e = Entry {
            id: 0,
            age: 0,
            why: Why::default(),
            rank: Arc::new(AtomicU8::new(OPTIMIZE_RANK)),
            weight: None,
            lane: Some(lane.clone()),
            exempt: Arc::default(),
        };
        let cool = lane.gpu() && st.failures.get(&lane.device).is_some_and(in_cool_off);
        wait_reason(&st, &e).or(cool.then_some(PauseReason::CoolOff))
    }

    async fn enter(
        self: &Arc<Self>,
        rank: Arc<AtomicU8>,
        age: Arc<AtomicU64>,
        weight: Option<usize>,
        lane: Option<Lane>,
        exempt: Arc<AtomicBool>,
        why: Why,
    ) -> BackgroundSlot {
        let (tx, rx) = oneshot::channel();
        let ticket = {
            let mut st = self.st.locked();
            let id = st.next_id;
            st.next_id += 1;
            let first = age.load(Relaxed);
            let first = if first == u64::MAX {
                age.store(id, Relaxed);
                id
            } else {
                first
            };
            st.queue.push(Waiter {
                e: Entry {
                    id,
                    age: first,
                    why,
                    rank,
                    weight,
                    lane,
                    exempt,
                },
                grant: tx,
            });
            rebalance(&mut st);
            Ticket {
                slots: self.clone(),
                id,
            }
        };
        // The ticket is released on drop whether or not the grant arrived.
        let preempted = rx
            .await
            .expect("a queued waiter is only dropped by its ticket");
        BackgroundSlot {
            _ticket: ticket,
            preempted,
        }
    }

    fn release(&self, id: u64) {
        let mut st = self.st.locked();
        st.queue.retain(|w| w.e.id != id);
        st.running.retain(|h| h.e.id != id);
        rebalance(&mut st);
    }

    fn playback_delta(&self, up: bool, device: Option<&str>) {
        let mut st = self.st.locked();
        match device {
            None => {
                st.playback = if up {
                    st.playback + 1
                } else {
                    st.playback.saturating_sub(1)
                };
            }
            Some(d) => {
                let n = st.gpu_reads.entry(d.into()).or_default();
                *n = if up { *n + 1 } else { n.saturating_sub(1) };
            }
        }
        rebalance(&mut st);
    }
}

pub(crate) fn rank_of(priority: JobPriority) -> u8 {
    match priority {
        JobPriority::High => 0,
        JobPriority::Normal => 1,
        JobPriority::Low => 2,
    }
}

/// Why the hold keeps `e` from starting; an optimization that restarts also waits out the
/// cooldown after a hold.
fn gate_reason(st: &State, e: &Entry) -> Option<PauseReason> {
    if !e.holdable() {
        return None;
    }
    if st.held {
        return Some(PauseReason::Session);
    }
    let cooling = st
        .clear_since
        .is_some_and(|t| t.elapsed() < st.restart_cooldown);
    (st.restart && e.lane.is_some() && cooling).then_some(PauseReason::Cooldown)
}

/// Why a GPU lane of `device` yields: the hold, else its playback reserve.
fn gpu_reason(st: &State, device: &str) -> Option<PauseReason> {
    if st.held {
        return Some(PauseReason::Session);
    }
    let reserve = st
        .device_reserve
        .get(device)
        .copied()
        .unwrap_or(st.gpu_reserve);
    (reserve > 0 && st.gpu_reads.get(device).copied().unwrap_or(0) >= reserve)
        .then_some(PauseReason::GpuPlayback)
}

fn on_device(st: &State, device: &str) -> usize {
    st.running
        .iter()
        .filter(|h| h.e.lane.as_ref().is_some_and(|l| l.device == device))
        .count()
}

/// CPU weight of an entry: a GPU lane takes none.
fn lane_weight(st: &State, lane: Option<&Lane>) -> usize {
    if lane.is_some_and(Lane::gpu) {
        0
    } else {
        st.cpu_weight
    }
}

/// Why the CPU budget `size - playback` has no room for `e`. A non-optimization run competes with
/// its peers and with the optimizations ranked at or above it, so it never evicts a started one.
fn fits_reason(st: &State, e: &Entry) -> Option<PauseReason> {
    let cost = e.cost(st);
    if cost == 0 {
        return None;
    }
    let allowed = st.size.saturating_sub(st.playback);
    let used: usize = st
        .running
        .iter()
        .filter(|h| e.lane.is_some() || h.e.lane.is_none() || h.e.rank() <= e.rank())
        // Work the hold pauses leaves its room to the exempt `High` waiters.
        .filter(|h| !(st.held && !e.holdable() && h.e.holdable()))
        .map(|h| h.e.cost(st))
        .sum();
    if used + cost <= allowed {
        None
    } else if cost > allowed {
        Some(PauseReason::CpuPlayback)
    } else {
        Some(PauseReason::Background)
    }
}

/// Why the waiter may not start on its own device's terms; CPU weight is checked apart.
fn device_reason(st: &State, e: &Entry) -> Option<PauseReason> {
    let lane = e.lane.as_ref()?;
    if let Some(r) = lane.gpu().then(|| gpu_reason(st, &lane.device)).flatten() {
        return Some(r);
    }
    let limit = st.device_limit.get(&lane.device).copied().unwrap_or(1);
    (on_device(st, &lane.device) >= limit).then_some(PauseReason::DeviceLimit)
}

/// The first cause, in `PauseReason` order, that keeps the waiter from starting.
fn wait_reason(st: &State, e: &Entry) -> Option<PauseReason> {
    [gate_reason(st, e), device_reason(st, e), fits_reason(st, e)]
        .into_iter()
        .flatten()
        .min()
}

/// Grants waiters while the CPU budget `size - playback` and the devices allow, then tells the
/// holders that must yield why: by (priority, age), the weights summed against the budget, and
/// the GPU runs of a device whose playback reserve is reached.
fn rebalance(st: &mut State) {
    let allowed = st.size.saturating_sub(st.playback);
    let mut cpu_blocked = false;
    st.queue
        .sort_by_cached_key(|w| (w.e.rank(), w.e.age, w.e.id));
    let mut kept = Vec::with_capacity(st.queue.len());
    for w in std::mem::take(&mut st.queue) {
        let cost = w.e.cost(st);
        let gate = gate_reason(st, &w.e);
        let fit = if gate.is_none() {
            fits_reason(st, &w.e)
        } else {
            None
        };
        let why = [gate, device_reason(st, &w.e), fit]
            .into_iter()
            .flatten()
            .min()
            .or((cost > 0 && cpu_blocked).then_some(PauseReason::Background));
        if gate.is_none() {
            cpu_blocked |= cost > 0 && fit.is_some();
        }
        if why.is_some() {
            *w.e.why.locked() = why;
            kept.push(w);
            continue;
        }
        let (tx, rx) = watch::channel(None);
        if w.grant.send(rx).is_ok() {
            *w.e.why.locked() = None;
            if w.e.lane.is_some() {
                w.e.rank.store(STARTED_RANK, Relaxed);
            }
            st.running.push(Holder { e: w.e, tx });
        }
    }
    st.queue = kept;
    let mut order: Vec<usize> = (0..st.running.len()).collect();
    order.sort_by_cached_key(|i| {
        let e = &st.running[*i].e;
        (e.rank(), e.age, e.id)
    });
    let mut used = 0;
    for i in order {
        let h = &st.running[i];
        let cost = h.e.cost(st);
        let held = st.held && h.e.holdable();
        let room = if held { 0 } else { allowed };
        let cpu_ok = cost == 0 || used + cost <= room;
        if cpu_ok {
            used += cost;
        }
        let why = if !cpu_ok {
            Some(if held {
                PauseReason::Session
            } else if cost > allowed {
                PauseReason::CpuPlayback
            } else {
                PauseReason::Background
            })
        } else {
            h.e.gpu_device().and_then(|d| gpu_reason(st, d))
        };
        h.tx.send_if_modified(|p| std::mem::replace(p, why) != why);
    }
}

struct Ticket {
    slots: Arc<Slots>,
    id: u64,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.slots.release(self.id);
    }
}

pub struct BackgroundSlot {
    _ticket: Ticket,
    /// Why playback or other work needs this slot, while it does: pause the run.
    pub preempted: watch::Receiver<Option<PauseReason>>,
}

pub struct PlaybackSlot {
    slots: Arc<Slots>,
    idle: Mutex<bool>,
    /// The GPU this run holds; `None` for a software run.
    device: Option<String>,
}

impl PlaybackSlot {
    pub fn device(&self) -> Option<&str> {
        self.device.as_deref()
    }

    /// A paused (throttled) playback run lends its slot back to background work.
    pub fn set_idle(&self, idle: bool) {
        let mut i = self.idle.locked();
        if *i != idle {
            *i = idle;
            self.slots.playback_delta(!idle, self.device.as_deref());
        }
    }
}

impl Drop for PlaybackSlot {
    fn drop(&mut self) {
        if !*self.idle.locked() {
            self.slots.playback_delta(false, self.device.as_deref());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_derived_size_follows_cores_and_memory() {
        let gib = |n: f64| Some((n * (1u64 << 30) as f64) as u64);
        assert_eq!(size_for(4, None), 3);
        assert_eq!(size_for(1, gib(64.0)), 1);
        assert_eq!(size_for(4, gib(0.25)), 1);
        assert_eq!(size_for(4, gib(0.97)), 1, "half of a 2 GB box");
        assert_eq!(size_for(4, gib(1.9)), 2);
        assert_eq!(size_for(4, gib(3.9)), 3);
        assert_eq!(size_for(16, gib(8.0)), 15);
    }

    async fn granted(
        f: &mut (impl Future<Output = BackgroundSlot> + Unpin),
    ) -> Option<BackgroundSlot> {
        tokio::time::timeout(Duration::from_millis(20), f)
            .await
            .ok()
    }

    #[test]
    fn encode_threads_split_the_cores_between_software_runs() {
        let s = Slots::new(1);
        let quota = cpu_quota();
        assert_eq!(s.encode_threads() as usize, quota);
        let held: Vec<_> = (0..quota * 2).map(|_| s.playback_on(None)).collect();
        assert_eq!(s.encode_threads() as usize, 2.min(quota));
        let _gpu = s.playback_on(Some("gpu0"));
        drop(held);
        assert_eq!(s.encode_threads() as usize, quota);
    }

    #[tokio::test]
    async fn background_queues_fifo_within_priority() {
        let s = Slots::new(1);
        let a = s.background(JobPriority::Normal, 1).await;
        let mut low = Box::pin(s.background(JobPriority::Low, 1));
        let mut n1 = Box::pin(s.background(JobPriority::Normal, 1));
        let n2 = Box::pin(s.background(JobPriority::Normal, 1));
        let mut high = Box::pin(s.background(JobPriority::High, 1));
        assert!(granted(&mut low).await.is_none() && granted(&mut high).await.is_none());
        drop(a);
        let h = granted(&mut high).await.expect("high first");
        assert!(granted(&mut n1).await.is_none());
        drop(h);
        let x = granted(&mut n1).await.expect("then the older normal");
        drop(n2); // a waiter that gave up is skipped
        drop(x);
        assert!(granted(&mut low).await.is_some());
    }

    #[tokio::test]
    async fn playback_preempts_and_resumes_the_newest_first() {
        let s = Slots::new(2);
        let old = s.background(JobPriority::Normal, 1).await;
        let new = s.background(JobPriority::Normal, 1).await;
        let mut queued = Box::pin(s.background(JobPriority::High, 1));
        let p = s.playback_on(None);
        assert_eq!(
            (
                old.preempted.borrow().is_some(),
                new.preempted.borrow().is_some()
            ),
            (false, true)
        );
        let p2 = s.playback_on(None);
        assert!(old.preempted.borrow().is_some() && new.preempted.borrow().is_some());
        // A throttled run lends its slot back.
        p2.set_idle(true);
        assert!(old.preempted.borrow().is_none() && new.preempted.borrow().is_some());
        drop(p);
        assert!(new.preempted.borrow().is_none());
        assert!(granted(&mut queued).await.is_none(), "budget still full");
        drop(p2);
        drop(old);
        assert!(granted(&mut queued).await.is_some());
    }

    #[tokio::test]
    async fn playback_never_waits_and_a_shrink_preempts() {
        let s = Slots::new(1);
        let b = s.background(JobPriority::Normal, 1).await;
        let (p1, p2) = (s.playback_on(None), s.playback_on(None));
        assert_eq!(s.playback_in_use(), 2);
        assert!(b.preempted.borrow().is_some());
        drop((p1, p2));
        assert!(b.preempted.borrow().is_none());
        s.set_size(Some(3));
        let c = s.background(JobPriority::Normal, 1).await;
        s.set_size(Some(1));
        assert!(b.preempted.borrow().is_none() && c.preempted.borrow().is_some());
        s.set_size(None);
        assert_eq!(s.size(), auto_size());
    }

    #[tokio::test]
    async fn hardware_playback_leaves_the_cpu_budget() {
        let s = Slots::new(1);
        let job = s.background(JobPriority::Normal, 1).await;
        let hw1 = s.playback_on(Some("gpu0"));
        let hw2 = s.playback_on(Some("gpu0"));
        assert_eq!(s.playback_in_use(), 2);
        assert!(
            job.preempted.borrow().is_none(),
            "two hardware transcodes, one job"
        );
        let cpu = s.playback_on(None);
        assert!(job.preempted.borrow().is_some());
        cpu.set_idle(true);
        assert!(job.preempted.borrow().is_none());
        drop(cpu);
        drop((hw1, hw2));
        assert_eq!(s.playback_in_use(), 0);
    }

    fn cpu_lane() -> Lane {
        Lane::cpu()
    }

    fn gpu_lane() -> Lane {
        Lane::new("gpu0")
    }

    #[tokio::test]
    async fn a_weighted_run_counts_its_weight_and_is_bounded_to_the_size() {
        let s = Slots::new(2);
        s.set_optimize(Some(5), None);
        // Weight 5 is bounded to the size: it still runs alone on 2 slots.
        let opt = s.optimize(cpu_lane(), OptJob::default()).await;
        let mut sprite = Box::pin(s.background(JobPriority::Normal, 1));
        assert!(opt.preempted.borrow().is_none());
        // The sprite starts at once and the optimization yields to it.
        let sprite = granted(&mut sprite).await.expect("sprite starts");
        assert!(opt.preempted.borrow().is_some() && sprite.preempted.borrow().is_none());
        drop(sprite);
        assert!(opt.preempted.borrow().is_none());
        s.set_size(Some(1));
        assert!(
            opt.preempted.borrow().is_none(),
            "a smaller size does not block it"
        );
        let p = s.playback_on(None);
        assert!(opt.preempted.borrow().is_some());
        drop(p);
    }

    #[tokio::test]
    async fn a_new_cpu_weight_applies_to_a_running_optimization() {
        let s = Slots::new(3);
        let opt = s.optimize(cpu_lane(), OptJob::default()).await;
        let _a = s.background(JobPriority::Normal, 1).await;
        let _b = s.background(JobPriority::Normal, 1).await;
        assert!(opt.preempted.borrow().is_some(), "2 + 1 + 1 exceeds 3");
        s.set_optimize(Some(1), None);
        assert!(opt.preempted.borrow().is_none(), "1 + 1 + 1 fits");
    }

    #[tokio::test]
    async fn a_read_only_playback_queues_and_pauses_the_background_work() {
        let s = Slots::new(4);
        s.set_optimize(Some(1), None);
        let running = s.background(JobPriority::Normal, 1).await;
        let opt = s.optimize(cpu_lane(), OptJob::default()).await;
        let gpu = s.optimize(gpu_lane(), OptJob::default()).await;
        s.set_held(true, false);
        assert!(running.preempted.borrow().is_some() && opt.preempted.borrow().is_some());
        assert!(
            gpu.preempted.borrow().is_some(),
            "a GPU run reads the disk too"
        );
        let mut queued = Box::pin(s.background(JobPriority::Normal, 1));
        assert!(granted(&mut queued).await.is_none(), "queued while held");
        s.set_held(false, false);
        assert!(
            running.preempted.borrow().is_none()
                && opt.preempted.borrow().is_none()
                && gpu.preempted.borrow().is_none()
        );
        assert!(granted(&mut queued).await.is_some());
    }

    #[tokio::test]
    async fn high_priority_work_is_exempt_from_the_hold() {
        let s = Slots::new(2);
        s.set_held(true, false);
        let high = s.background(JobPriority::High, 1).await;
        assert!(high.preempted.borrow().is_none());
        let mut normal = Box::pin(s.background(JobPriority::Normal, 1));
        assert!(granted(&mut normal).await.is_none());
        let running = {
            s.set_held(false, false);
            granted(&mut normal).await.expect("granted once released")
        };
        s.set_held(true, false);
        assert!(running.preempted.borrow().is_some() && high.preempted.borrow().is_none());
    }

    #[tokio::test]
    async fn an_exempt_entry_runs_through_the_hold_and_a_raised_one_is_released() {
        let s = Slots::new(2);
        s.set_held(true, false);
        let probe = s
            .background_as(JobPriority::Normal, 1, Arc::new(AtomicBool::new(true)))
            .await;
        assert!(
            probe.preempted.borrow().is_none(),
            "a probe sample is never held"
        );
        let flag = Arc::new(AtomicBool::new(false));
        let mut raised = Box::pin(s.background_as(JobPriority::Normal, 1, flag.clone()));
        assert!(granted(&mut raised).await.is_none(), "held until raised");
        flag.store(true, Relaxed);
        s.set_held(true, false);
        assert!(granted(&mut raised).await.is_some());
    }

    #[tokio::test]
    async fn a_raised_waiter_is_granted_before_a_later_entry_of_its_new_rank() {
        let s = Slots::new(1);
        let first = s.background(JobPriority::Normal, 1).await;
        let rank = Arc::new(AtomicU8::new(rank_of(JobPriority::Low)));
        let mut b = Box::pin(s.background_ranked(rank.clone(), 1, Arc::default(), Why::default()));
        assert!(granted(&mut b).await.is_none());
        s.set_rank(&rank, rank_of(JobPriority::High));
        let mut c = Box::pin(s.background(JobPriority::High, 1));
        assert!(granted(&mut c).await.is_none());
        drop(first);
        assert!(
            granted(&mut b).await.is_some(),
            "B was raised before C came"
        );
    }

    #[tokio::test]
    async fn a_restart_mode_optimization_waits_out_a_cooldown_after_the_hold() {
        let s = Slots::new(4);
        s.set_restart_cooldown(Duration::from_millis(150));
        s.set_held(true, true);
        s.set_held(false, true);
        assert!(!s.pause_reason_for(&cpu_lane()).is_none());
        let mut opt = Box::pin(s.optimize(cpu_lane(), OptJob::default()));
        assert!(granted(&mut opt).await.is_none(), "still cooling down");
        let plain = s.background(JobPriority::Normal, 1).await;
        assert!(
            plain.preempted.borrow().is_none(),
            "other work is not delayed"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(s.pause_reason_for(&cpu_lane()).is_none());
        s.set_held(false, true);
        assert!(granted(&mut opt).await.is_some());
        // Suspend mode starts at once.
        let t = Slots::new(4);
        t.set_held(true, false);
        t.set_held(false, false);
        assert!(t.pause_reason_for(&cpu_lane()).is_none());
    }

    #[tokio::test]
    async fn playback_runs_are_never_blocked_by_the_hold() {
        let s = Slots::new(1);
        s.set_held(true, false);
        let (a, b) = (s.playback_on(None), s.playback_on(Some("gpu0")));
        assert_eq!(s.playback_in_use(), 2);
        drop((a, b));
    }

    #[tokio::test]
    async fn the_lowest_priority_pauses_first_whatever_its_age() {
        let s = Slots::new(2);
        let low = s.background(JobPriority::Low, 1).await;
        let high = s.background(JobPriority::High, 1).await;
        let p = s.playback_on(None);
        assert_eq!(
            (
                low.preempted.borrow().is_some(),
                high.preempted.borrow().is_some()
            ),
            (true, false),
            "the older low-priority run yields to the newer high one"
        );
        drop(p);
    }

    #[tokio::test]
    async fn optimization_has_its_own_device_limit_and_no_mark_on_the_job_limit() {
        let s = Slots::new(8);
        s.set_device_limit(CPU_DEVICE, 2);
        s.set_optimize(Some(1), None);
        let a = s.optimize(cpu_lane(), OptJob::default()).await;
        let b = s.optimize(cpu_lane(), OptJob::default()).await;
        let mut c = Box::pin(s.optimize(cpu_lane(), OptJob::default()));
        assert!(granted(&mut c).await.is_none(), "the device holds two");
        drop(a);
        assert!(granted(&mut c).await.is_some());
        drop(b);
    }

    #[tokio::test]
    async fn the_gpu_reserve_pauses_a_device_not_the_cpu() {
        let s = Slots::new(2);
        let gpu = s.optimize(gpu_lane(), OptJob::default()).await;
        let cpu = s.optimize(cpu_lane(), OptJob::default()).await;
        assert!(gpu.preempted.borrow().is_none() && cpu.preempted.borrow().is_none());
        assert_eq!((s.optimize_runs("gpu0"), s.cpu_in_use()), (1, 2));
        let read = s.playback_on(Some("gpu0"));
        assert!(gpu.preempted.borrow().is_some() && cpu.preempted.borrow().is_none());
        assert_eq!(s.optimize_runs("gpu0"), 0, "a paused run is not counted");
        let mut again = Box::pin(s.optimize(gpu_lane(), OptJob::default()));
        assert!(granted(&mut again).await.is_none());
        s.set_optimize(None, Some(2));
        assert!(
            gpu.preempted.borrow().is_none(),
            "one read is below a reserve of 2"
        );
        s.set_optimize(None, Some(0));
        drop(read);
        assert!(gpu.preempted.borrow().is_none());
    }

    #[tokio::test]
    async fn gpus_rank_by_reads_then_by_background_job() {
        let s = Slots::new(8);
        let devs: Vec<String> = vec!["gpu0".into(), "gpu1".into()];
        let _job = s.optimize(gpu_lane(), OptJob::default()).await;
        assert_eq!(
            s.rank_gpus(&devs),
            ["gpu1", "gpu0"],
            "gpu0 runs a background job"
        );
        let _a = s.playback_on(Some("gpu1"));
        assert_eq!(
            s.rank_gpus(&devs),
            ["gpu0", "gpu1"],
            "reads weigh more than the job"
        );
        assert!(s.rank_gpus(&[]).is_empty());
    }

    #[tokio::test]
    async fn the_reserve_of_a_device_overrides_the_global_one() {
        let s = Slots::new(8);
        s.set_optimize(None, Some(1));
        s.set_device_reserve("gpu0", Some(0));
        let _read = s.playback_on(Some("gpu0"));
        assert!(
            s.pause_reason_for(&gpu_lane()).is_none(),
            "a reserve of 0 never pauses"
        );
        s.set_device_reserve("gpu0", None);
        assert!(
            !s.pause_reason_for(&gpu_lane()).is_none(),
            "the global reserve applies again"
        );
    }

    #[test]
    fn a_behind_run_or_a_cooling_device_saturates_its_device_only() {
        let s = Slots::new(4);
        let run = |device: &str, behind| PlayingRun {
            device: Some(device.into()),
            behind,
        };
        s.note_saturation(1_000, &[run("gpu0", true), run("gpu1", false)]);
        assert!(s.device_saturated("gpu0", 1_000));
        assert!(!s.device_saturated("gpu1", 1_000));
        assert!(!s.cpu_saturated(1_000));
        for _ in 0..3 {
            s.device_failed("gpu1");
        }
        s.note_saturation(2_000, &[]);
        assert!(!s.device_usable("gpu1"));
        assert!(s.device_saturated("gpu1", 2_000));
        // The hold outlives the signal by 30 s, then the device reads free.
        assert!(!s.device_saturated("gpu0", 31_001));
    }

    #[test]
    fn a_device_failing_three_times_is_skipped_until_it_runs_again() {
        let s = Slots::new(8);
        for _ in 0..2 {
            s.device_failed("gpu1");
        }
        assert!(s.device_usable("gpu1"));
        s.device_failed("gpu1");
        assert!(!s.device_usable("gpu1"));
        assert!(s.device_usable("gpu0"));
        s.device_ok("gpu1");
        assert!(s.device_usable("gpu1"));
    }

    #[tokio::test]
    async fn a_lane_has_room_only_while_its_device_and_budget_allow() {
        let s = Slots::new(4);
        s.set_optimize(Some(2), Some(1));
        assert!(
            s.pause_reason_for(&cpu_lane()).is_none() && s.pause_reason_for(&gpu_lane()).is_none()
        );
        let _p1 = s.playback_on(None);
        let _p2 = s.playback_on(None);
        let _p3 = s.playback_on(None);
        assert!(
            !s.pause_reason_for(&cpu_lane()).is_none(),
            "playback leaves 1 share"
        );
        assert!(
            s.pause_reason_for(&gpu_lane()).is_none(),
            "a GPU run takes no CPU"
        );
        let _read = s.playback_on(Some("gpu0"));
        assert!(
            !s.pause_reason_for(&gpu_lane()).is_none(),
            "the GPU reserve is reached"
        );
    }

    #[test]
    fn optimize_threads_follow_the_weight() {
        let s = Slots::new(cpu_quota().max(2));
        s.set_optimize(Some(1), None);
        let one = s.optimize_threads();
        s.set_optimize(Some(2), None);
        assert!(s.optimize_threads() >= one);
        assert!(s.optimize_threads() as usize <= cpu_quota());
    }

    #[tokio::test]
    async fn the_hold_is_a_session_reason_on_every_lane() {
        let s = Slots::new(4);
        s.set_optimize(Some(1), None);
        let cpu = s.optimize(cpu_lane(), OptJob::default()).await;
        let gpu = s.optimize(gpu_lane(), OptJob::default()).await;
        s.set_held(true, false);
        assert_eq!(*cpu.preempted.borrow(), Some(PauseReason::Session));
        assert_eq!(*gpu.preempted.borrow(), Some(PauseReason::Session));
        assert_eq!(s.pause_reason_for(&cpu_lane()), Some(PauseReason::Session));
        let job = OptJob::default();
        let mut waiting = Box::pin(s.optimize(cpu_lane(), job.clone()));
        assert!(granted(&mut waiting).await.is_none());
        assert_eq!(*job.why.locked(), Some(PauseReason::Session));
    }

    #[tokio::test]
    async fn a_restart_cooldown_is_its_own_reason() {
        let s = Slots::new(4);
        s.set_restart_cooldown(Duration::from_secs(60));
        s.set_held(true, true);
        s.set_held(false, true);
        assert_eq!(s.pause_reason_for(&cpu_lane()), Some(PauseReason::Cooldown));
    }

    #[tokio::test]
    async fn the_gpu_reserve_is_gpu_playback_for_a_holder_and_a_new_run() {
        let s = Slots::new(4);
        let gpu = s.optimize(gpu_lane(), OptJob::default()).await;
        let _read = s.playback_on(Some("gpu0"));
        assert_eq!(*gpu.preempted.borrow(), Some(PauseReason::GpuPlayback));
        let reason = s.pause_reason_for(&gpu_lane());
        assert_eq!(reason, Some(PauseReason::GpuPlayback));
    }

    #[tokio::test]
    async fn playback_and_other_work_are_told_apart_in_the_cpu_budget() {
        let s = Slots::new(4);
        s.set_optimize(Some(2), None);
        let opt = s.optimize(cpu_lane(), OptJob::default()).await;
        let _other = s.background(JobPriority::High, 2).await;
        assert_eq!(*opt.preempted.borrow(), None, "2 + 2 fits in 4");
        let _p = s.playback_on(None);
        assert_eq!(*opt.preempted.borrow(), Some(PauseReason::Background));
        let _p2 = s.playback_on(None);
        let _p3 = s.playback_on(None);
        assert_eq!(*opt.preempted.borrow(), Some(PauseReason::CpuPlayback));
        let want = s.pause_reason_for(&cpu_lane());
        assert_eq!(want, Some(PauseReason::CpuPlayback), "weight 2 over 1 left");
    }

    #[tokio::test]
    async fn a_full_device_is_a_device_limit_reason() {
        let s = Slots::new(8);
        s.set_optimize(Some(1), None);
        let _a = s.optimize(cpu_lane(), OptJob::default()).await;
        assert_eq!(
            s.pause_reason_for(&cpu_lane()),
            Some(PauseReason::DeviceLimit)
        );
        let job = OptJob::default();
        let mut b = Box::pin(s.optimize(cpu_lane(), job.clone()));
        assert!(granted(&mut b).await.is_none());
        assert_eq!(*job.why.locked(), Some(PauseReason::DeviceLimit));
    }

    #[test]
    fn a_device_in_cool_off_reports_it_after_every_other_cause() {
        let s = Slots::new(4);
        for _ in 0..MAX_FAILURES {
            s.device_failed("gpu0");
        }
        assert_eq!(s.pause_reason_for(&gpu_lane()), Some(PauseReason::CoolOff));
        assert_eq!(s.pause_reason_for(&Lane::new("gpu1")), None);
    }

    #[tokio::test]
    async fn a_started_optimization_keeps_its_slot_against_newer_low_work() {
        let s = Slots::new(2);
        s.set_optimize(Some(2), None);
        let started = OptJob::default();
        let first = s.optimize(cpu_lane(), started.clone()).await;
        let mut low = Box::pin(s.background(JobPriority::Low, 1));
        assert!(granted(&mut low).await.is_none(), "does not evict it");
        assert_eq!(*first.preempted.borrow(), None);
        let mut normal = Box::pin(s.background(JobPriority::Normal, 1));
        let normal = granted(&mut normal).await.expect("Normal outranks it");
        assert_eq!(*first.preempted.borrow(), Some(PauseReason::Background));
        drop(normal);
        // The job's next run keeps the first run's age: it goes ahead of a newer Low waiter.
        drop(first);
        let again = granted(&mut low).await.expect("freed slot");
        drop(again);
        let mut run2 = Box::pin(s.optimize(cpu_lane(), started));
        let mut newest = Box::pin(s.background(JobPriority::Low, 1));
        let run2 = granted(&mut run2).await.expect("the job's age wins");
        assert!(granted(&mut newest).await.is_none());
        drop(run2);
        // A job that never ran queues behind Low work.
        let mut fresh = Box::pin(s.optimize(cpu_lane(), OptJob::default()));
        assert!(granted(&mut fresh).await.is_none());
    }
}
