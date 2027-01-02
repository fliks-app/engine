//! What a running job uses: the context, its process pipelines and the run supervisor.

use super::{BgJob, CANCELLED, PROGRESS_EVERY, REQUEUED, TICK, Waiters};
use crate::lock::Locked;
use crate::proc::{Ffmpeg, Pipes, background};
use crate::runtime::{Runtime, now_ms};
use crate::slots::{BackgroundSlot, Lane};
use fliks_engine_core::api::{
    JobDevice, JobErrorClass, JobKind, LifetimeConfig, PauseMode, PauseReason,
};
use fliks_engine_core::jobs::optimize::{http_input, lost_input};
use fliks_engine_core::jobs::sprite::RUN_TIMEOUT_MS;
use fliks_engine_core::session::{JobWatch, JobWatchInput, job_watch};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Instant;
use tokio::sync::watch;

/// A source read over HTTP (a remote lease's `inputUrl`), not a file.
pub fn is_url(path: &str) -> bool {
    path.starts_with("http://") || path.starts_with("https://")
}

/// Time limit of a run reading `share` (0 to 1) of the file at `path`; none for a URL, whose link
/// speed is unknown: the stall watchdog stops a hung one.
pub async fn read_limit_ms(path: &str, share: f64) -> u64 {
    if is_url(path) {
        return u64::MAX;
    }
    let bytes = tokio::fs::metadata(path).await.map_or(0, |m| m.len());
    fliks_engine_core::jobs::read_limit_ms((bytes as f64 * share.clamp(0.0, 1.0)) as u64)
}

/// What a running job uses: its ffmpeg runs, progress, cancellation and the disk check.
#[derive(Clone)]
pub struct Ctx {
    pub rt: Arc<Runtime>,
    pub job: Arc<BgJob>,
}

impl Ctx {
    pub fn cancelled(&self) -> bool {
        *self.job.cancel.borrow()
    }

    /// `BgJobProgress`, at most once per `PROGRESS_EVERY`.
    pub fn progress(&self, pct: f64) {
        let due = {
            let mut m = self.job.m.locked();
            m.pct = pct;
            let due = m
                .last_progress
                .is_none_or(|t| t.elapsed() >= PROGRESS_EVERY);
            if due {
                m.last_progress = Some(Instant::now());
            }
            due
        };
        if due {
            self.rt.events.emit(self.job.progress_event());
        }
    }

    /// Sends a `BgJobProgress` when the job's state moved (running, paused for playback, back).
    pub fn announce_state(&self) {
        self.job.announce_state(&self.rt.events);
    }

    /// Records the device the next runs use; a change is sent at once.
    pub fn set_device(&self, device: JobDevice) {
        let changed = self.job.m.locked().device.replace(device) != Some(device);
        if changed {
            self.rt.events.emit(self.job.progress_event());
        }
    }

    /// Fails below `streaming.jobMinFreeBytes` free under `dir` (created first).
    pub async fn check_disk(&self, dir: &Path) -> Result<(), String> {
        self.rt.check_disk(dir).await
    }

    pub async fn check_disk_existing(&self, dir: &Path) -> Result<(), String> {
        self.rt.check_disk_existing(dir).await
    }

    pub fn media_path(&self) -> String {
        self.rt.map_media_path(&self.job.req.media.path)
    }

    /// An ffmpeg or ffprobe argv with the HTTP options of a remote source; a local one is unchanged.
    pub fn source_args(&self, argv: Vec<String>) -> Vec<String> {
        let path = self.media_path();
        if !is_url(&path) {
            return argv;
        }
        http_input(argv, &path, self.job.input_token.get().map(String::as_str))
    }

    /// Waits, as a waiting job, until `need` bytes of network memory fit in the engine's budget.
    pub async fn network_turn(&self, need: u64) -> Result<crate::karaoke::memory::Turn, String> {
        let mut cancel = self.job.cancel.subscribe();
        self.job.m.locked().waiting += 1;
        self.announce_state();
        let turn = tokio::select! {
            t = self.rt.karaoke.network.take(need) => t,
            _ = cancel.wait_for(|c| *c) => Err(CANCELLED.into()),
        };
        self.job.m.locked().waiting -= 1;
        self.announce_state();
        turn
    }

    pub fn model_busy(&self) -> ModelBusy {
        self.job.model_busy.store(true, Relaxed);
        ModelBusy(self.job.clone())
    }

    /// Blocks a model thread while its run is paused for playback, until `stop` is set.
    pub fn wait_while_paused(&self, stop: &AtomicBool) {
        while self.job.held.load(Relaxed) && !stop.load(Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// An in-process file loop on the job's slot, paused as its ffmpeg runs are. `f` calls the
    /// given tick once per chunk; a cancel fails it.
    pub async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut dyn FnMut() -> std::io::Result<()>) -> std::io::Result<T> + Send + 'static,
    ) -> Result<std::io::Result<T>, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (ctx, stopped) = (self.clone(), stop.clone());
        let mut task = None;
        let slot = &mut task;
        let out = self
            .pipeline(u64::MAX, vec![], move |_| async move {
                slot.insert(tokio::task::spawn_blocking(move || {
                    f(&mut || {
                        ctx.pulse();
                        ctx.wait_while_paused(&stopped);
                        match stopped.load(Relaxed) {
                            true => Err(std::io::ErrorKind::Interrupted.into()),
                            false => Ok(()),
                        }
                    })
                }))
                .await
            })
            .await;
        match out {
            Ok(joined) => joined.map_err(|e| JobErrorClass::Engine.message(e)),
            Err(e) => {
                // The loop ends at its next tick: nothing writes once this returns.
                stop.store(true, Relaxed);
                if let Some(t) = task {
                    let _ = t.await;
                }
                Err(e)
            }
        }
    }

    /// Marks progress the watchdog cannot see (bytes read, lines parsed).
    pub fn pulse(&self) {
        self.job.activity.fetch_add(1, Relaxed);
    }

    /// Unpaused time one run may last: optimisations, checks and model runs take hours and only
    /// the stall watchdog stops them.
    pub fn run_timeout_ms(&self) -> u64 {
        run_timeout_ms(&self.job.req.kind)
    }

    /// One ffmpeg run on a background slot: paused while preempted, killed when hung, past
    /// `run_timeout_ms` of unpaused time, or on cancel.
    pub async fn ffmpeg(&self, argv: &[String]) -> Result<(), String> {
        let cmd = Cmd::new("ffmpeg", &self.rt.ffmpeg, argv, Pipes::default());
        self.pipeline(self.run_timeout_ms(), vec![cmd], |p| async move {
            let p = &p[0];
            match p.wait().await.code {
                Some(0) => Ok(()),
                _ => Err(p.failure("ffmpeg", 2)),
            }
        })
        .await?
    }

    /// Runs `cmds` as one unit on one background slot (none when urgent); `work` drives them,
    /// a watchdog verdict, the unpaused-time timeout or a cancel stops them all.
    pub async fn pipeline<T, F, Fut>(
        &self,
        timeout_ms: u64,
        cmds: Vec<Cmd>,
        work: F,
    ) -> Result<T, String>
    where
        F: FnOnce(Vec<Arc<Ffmpeg>>) -> Fut,
        Fut: Future<Output = T>,
    {
        let mut cancel = self.job.cancel.subscribe();
        let mut urgent = self.job.urgent.subscribe();
        let (_unpreempted, unpreempted) = watch::channel(None);
        // An urgent job waits for no slot: none of the waited kinds encodes, so it takes no CPU budget.
        self.job.m.locked().waiting += 1;
        self.announce_state();
        let (mut held, mut preempted) = tokio::select! {
            biased;
            _ = urgent.wait_for(|w| w.all > 0) => (None, unpreempted),
            s = self.slot() => {
                let p = s.preempted.clone();
                (Some(s), p)
            }
            _ = cancel.wait_for(|c| *c) => {
                self.job.m.locked().waiting -= 1;
                return Err(CANCELLED.into());
            }
        };
        self.job.m.locked().waiting -= 1;
        self.announce_state();
        self.job.last_active_ms.store(0, Relaxed);
        let boosted = held.is_none() && urgent.borrow().boost > 0;
        let mut procs = vec![];
        for c in &cmds {
            let (bin, args) = match boosted {
                true => (c.bin.clone(), c.argv.clone()),
                false => background(&c.bin, &c.argv),
            };
            let p = Ffmpeg::spawn_with(&bin, &args, c.pipes).await;
            procs.push(Arc::new(p.map_err(|e| format!("spawn {}: {e}", c.bin))?));
        }
        self.job.m.locked().runs += 1;
        self.announce_state();
        let paused = AtomicBool::new(false);
        let work = work(procs.clone());
        let verdict = {
            let watch = self.supervise(
                (&procs, boosted),
                (&mut held, &mut preempted),
                &mut urgent,
                &mut cancel,
                timeout_ms,
                &paused,
            );
            tokio::pin!(watch, work);
            tokio::select! {
                out = &mut work => Ok(out),
                reason = &mut watch => Err(reason),
            }
        };
        {
            let mut m = self.job.m.locked();
            m.runs -= 1;
            m.paused_runs -= u32::from(paused.load(Relaxed));
            if m.paused_runs == 0 {
                m.reason = None;
            }
        }
        self.announce_state();
        self.job.held.store(false, Relaxed);
        // Nothing outlives the unit: a finished one may leave a producer behind (a pipe's writer).
        for p in &procs {
            match verdict {
                Ok(_) => p.kill().await,
                Err(_) => p.stop().await,
            };
        }
        let reason = match verdict {
            Ok(_) if self.lost(&procs) => {
                self.job.source_lost.store(true, Relaxed);
                return Err(
                    JobErrorClass::Network.message("the source could not be read to its end")
                );
            }
            Ok(out) => return Ok(out),
            Err(r) => r,
        };
        Err(if reason == REQUEUED {
            JobErrorClass::Busy.message("stopped for playback, the job starts over")
        } else if reason == CANCELLED {
            reason.into()
        } else {
            format!("{} {reason}", cmds.first().map_or("read", |c| c.name))
        })
    }

    /// Whether a run of a leased analysis lost its remote source.
    fn lost(&self, procs: &[Arc<Ffmpeg>]) -> bool {
        super::is_analysis(&self.job.req.kind)
            && is_url(&self.media_path())
            && procs.iter().any(|p| lost_input(&p.stderr_tail()))
    }

    /// The background slot of the job: an optimization's device lane, else its priority's queue.
    async fn slot(&self) -> crate::slots::BackgroundSlot {
        let lane = self.lane();
        match lane {
            Some(lane) => self.rt.slots.optimize(lane, self.job.opt.clone()).await,
            None => {
                let rank = self.job.slot_rank.clone();
                self.rt
                    .slots
                    .background_ranked(rank, 1, Arc::default(), self.job.opt.why.clone())
                    .await
            }
        }
    }

    /// The optimization lane the job was leased on.
    pub fn lane(&self) -> Option<Lane> {
        self.job.lane.locked().clone()
    }

    /// Moves a leased job to another device lane; its next run takes a slot there.
    pub fn set_lane(&self, lane: Lane) {
        let mut l = self.job.lane.locked();
        if l.is_some() {
            *l = Some(lane);
        }
    }

    /// Unpaused milliseconds of the last pipeline run: what its work took, slot wait and pauses out.
    pub fn last_active_ms(&self) -> u64 {
        self.job.last_active_ms.load(Relaxed)
    }

    /// Applies the slot's pause verdict and returns why the runs must be stopped.
    async fn supervise(
        &self,
        (procs, mut boosted): (&[Arc<Ffmpeg>], bool),
        (held, preempted): (
            &mut Option<BackgroundSlot>,
            &mut watch::Receiver<Option<PauseReason>>,
        ),
        urgent: &mut watch::Receiver<Waiters>,
        cancel: &mut watch::Receiver<bool>,
        timeout_ms: u64,
        paused_out: &AtomicBool,
    ) -> &'static str {
        let cap = self.rt.pause_capability();
        // An in-process loop suspends anywhere: only processes restart.
        let restart = !procs.is_empty()
            && self.lane().is_some()
            && self.rt.optimize_pause() == PauseMode::Restart;
        let lifetime = &self.rt.current_config().lifetime;
        let (mut paused, mut active_ms, mut tick) = (false, 0u64, Instant::now());
        // The background slot a demoted job waits for; paused until it comes.
        let mut queued: Option<Pin<Box<dyn Future<Output = BackgroundSlot> + Send + '_>>> = None;
        let (mut lines, mut cpu, mut last_progress) = (0, 0, now_ms());
        loop {
            tokio::select! {
                _ = preempted.changed() => {}
                s = async {
                    match queued.as_mut() {
                        Some(f) => f.await,
                        None => std::future::pending().await,
                    }
                } => {
                    queued = None;
                    *preempted = s.preempted.clone();
                    *held = Some(s);
                }
                _ = urgent.changed() => {}
                _ = cancel.changed() => {}
                _ = tokio::time::sleep(TICK) => {}
            }
            if !paused {
                active_ms += tick.elapsed().as_millis() as u64;
                self.job.last_active_ms.store(active_ms, Relaxed);
            }
            tick = Instant::now();
            if *cancel.borrow() {
                return CANCELLED;
            }
            let waiters = *urgent.borrow();
            if (waiters.boost > 0) != boosted {
                boosted = !boosted;
                for p in procs {
                    if boosted {
                        // Refused to an unprivileged engine: the run goes on at its priority.
                        p.restore_priority();
                    } else {
                        p.lower_priority();
                    }
                }
            }
            // Nobody waits any more: a held background job again.
            if waiters.all == 0 && held.is_none() && queued.is_none() {
                queued = Some(Box::pin(self.slot()));
            }
            let verdict = match queued {
                Some(_) => Some(PauseReason::Session),
                None => *preempted.borrow(),
            };
            let want = verdict.is_some() && waiters.all == 0;
            if want && restart {
                return REQUEUED;
            }
            if want != paused {
                let mut sent = false;
                for p in procs {
                    sent |= p.pause(cap, want).await;
                }
                // A model thread outlives the decoder that fed it: it waits on `held` instead.
                if sent || !want || procs.is_empty() || self.job.model_busy.load(Relaxed) {
                    paused = want;
                    paused_out.store(paused, Relaxed);
                    self.job.held.store(paused, Relaxed);
                    let mut m = self.job.m.locked();
                    if paused {
                        m.paused_runs += 1;
                        m.reason = verdict;
                    } else {
                        m.paused_runs -= 1;
                        if m.paused_runs == 0 {
                            m.reason = None;
                        }
                        last_progress = now_ms();
                    }
                    drop(m);
                    self.announce_state();
                }
            } else if paused && self.job.m.locked().reason != verdict {
                self.job.m.locked().reason = verdict;
                self.announce_state();
            }
            let l = procs.iter().map(|p| p.stderr_lines()).sum::<u64>()
                + self.job.activity.load(Relaxed);
            let c = procs
                .iter()
                .filter_map(|p| p.cpu_time_ms())
                .reduce(|a, b| a + b);
            let cpu_delta_ms = c.map_or(0, |c| c.saturating_sub(cpu));
            cpu = c.unwrap_or(cpu);
            if l != lines || cpu_delta_ms > 0 {
                lines = l;
                last_progress = now_ms();
            }
            let watch = JobWatchInput {
                now_ms: now_ms(),
                started_ms: 0,
                last_progress_ms: last_progress,
                paused,
                cpu_delta_ms,
                natural_end_ms: None,
            };
            if stalled(&watch, self.job.model_busy.load(Relaxed), lifetime) {
                return "stalled";
            }
            if active_ms > timeout_ms {
                return "timed out";
            }
        }
    }
}

/// How long a computing model thread may go without a pulse: at nice 19 a network call can take
/// minutes on a busy host.
const MODEL_STALL_MS: i64 = 30 * 60 * 1000;

fn run_timeout_ms(kind: &JobKind) -> u64 {
    match kind {
        JobKind::Optimize { .. }
        | JobKind::Verify { .. }
        | JobKind::Separate { .. }
        | JobKind::Align { .. }
        | JobKind::Melody { .. }
        | JobKind::Transcribe { .. } => u64::MAX,
        _ => u64::from(RUN_TIMEOUT_MS),
    }
}

fn model_grace(busy: bool, since_progress_ms: i64) -> bool {
    busy && since_progress_ms <= MODEL_STALL_MS
}

/// The watchdog verdict of one tick: a computing model thread is exempt up to `MODEL_STALL_MS`.
fn stalled(watch: &JobWatchInput, busy: bool, lifetime: &LifetimeConfig) -> bool {
    let graced = JobWatchInput {
        paused: watch.paused || model_grace(busy, watch.now_ms - watch.last_progress_ms),
        ..*watch
    };
    job_watch(&graced, lifetime) != JobWatch::Ok
}

/// Marks a job's model thread as computing until dropped.
pub struct ModelBusy(Arc<BgJob>);

impl Drop for ModelBusy {
    fn drop(&mut self) {
        // A finished network call is progress: the clock restarts when the grace ends.
        self.0.activity.fetch_add(1, Relaxed);
        self.0.model_busy.store(false, Relaxed);
    }
}

/// One process of a `Ctx::pipeline`; `name` labels its failures.
pub struct Cmd {
    pub name: &'static str,
    pub bin: String,
    pub argv: Vec<String>,
    pub pipes: Pipes,
}

impl Cmd {
    pub fn new(name: &'static str, bin: &str, argv: &[String], pipes: Pipes) -> Self {
        Self {
            name,
            bin: bin.into(),
            argv: argv.to_vec(),
            pipes,
        }
    }
}

/// The last `n` lines of a run that explain its failure, on one line.
pub fn tail(p: &Ffmpeg, n: usize) -> String {
    fliks_engine_core::jobs::optimize::failure_excerpt(&p.stderr_tail(), n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(since_progress_ms: i64) -> JobWatchInput {
        JobWatchInput {
            now_ms: 10_000_000,
            started_ms: 0,
            last_progress_ms: 10_000_000 - since_progress_ms,
            paused: false,
            cpu_delta_ms: 0,
            natural_end_ms: None,
        }
    }

    #[test]
    fn a_busy_model_thread_survives_until_the_grace_ends() {
        let cfg = LifetimeConfig::default();
        assert!(!stalled(&input(5 * 60 * 1000), true, &cfg));
        assert!(stalled(&input(MODEL_STALL_MS + 1), true, &cfg));
        assert!(stalled(&input(5 * 60 * 1000), false, &cfg));
    }

    #[test]
    fn releasing_the_busy_guard_counts_as_progress() {
        let job = super::super::queue(
            &mut super::super::Queue::default(),
            serde_json::from_value(serde_json::json!({
                "kind": { "type": "Verify", "payload": { "info": { "video": [], "audio": [], "subtitles": [] } } },
                "media": { "mediaFileId": 1, "path": "/m/a.mkv" }
            }))
            .unwrap(),
            "d".into(),
            None,
        );
        job.model_busy.store(true, Relaxed);
        let before = job.activity.load(Relaxed);
        drop(ModelBusy(job.clone()));
        assert!(job.activity.load(Relaxed) > before);
        assert!(!job.model_busy.load(Relaxed));
    }

    #[test]
    fn a_busy_model_thread_is_graced_for_thirty_minutes() {
        assert!(model_grace(true, 29 * 60 * 1000));
        assert!(!model_grace(true, MODEL_STALL_MS + 1));
        assert!(!model_grace(false, 0));
    }

    #[test]
    fn transcribe_has_no_run_timeout() {
        let kind: JobKind = serde_json::from_value(serde_json::json!({
            "type": "Transcribe",
            "info": { "video": [], "audio": [], "subtitles": [] },
            "audioIndex": 1
        }))
        .unwrap();
        assert_eq!(run_timeout_ms(&kind), u64::MAX);
    }
}
