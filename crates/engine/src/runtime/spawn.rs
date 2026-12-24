//! Starting, watching and replacing the runs behind a session.

use super::job::{NO_MEDIA, OVERRAN};
use super::session::instance_dirs;
use super::{Job, JobKind, JobMut, Runtime, Session, WATCH_EVERY, can_encode, kill_all, now_ms};
use crate::cache::remove_dir;
use crate::lock::Locked;
use crate::proc::Ffmpeg;
use crate::remux::Remux;
use fliks_engine_core::api::{EngineEvent, HostCaps, HwAccel, JobState};
use fliks_engine_core::mp4::{remux_assembly_plan, remux_audio_grid, remux_run_start};
use fliks_engine_core::session::{
    self as core_session, JobWatch, JobWatchInput, SegmentName, SegmentSet, early_run_seconds,
    job_watch, parse_segment_name, segment_index_to_seconds,
};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

const ENCODER_FILE: &str = "encoder";

/// The argv as one log line, with the bearer of an `-headers` value hidden.
fn loggable(argv: &[String]) -> String {
    let mut after_headers = false;
    argv.iter()
        .map(|a| {
            let hide =
                std::mem::replace(&mut after_headers, a == "-headers") && a.contains("Bearer ");
            if hide {
                "Authorization: Bearer <redacted>"
            } else {
                a
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What a new job runs, before its process exists.
struct Run {
    pub(super) key: String,
    pub(super) kind: JobKind,
    pub(super) quality: String,
    pub(super) dir: PathBuf,
    pub(super) var_stream_map: bool,
    pub(super) tracks: usize,
    pub(super) ext: &'static str,
    pub(super) start: u32,
    /// (actual, requested)
    pub(super) hw: (HwAccel, HwAccel),
    pub(super) restarts: u32,
    pub(super) remux: Option<Remux>,
    pub(super) duration: f64,
    /// The part of an item this run plays.
    pub(super) item: Option<usize>,
    /// The GPU slot taken at placement; a software run takes its own at launch.
    pub(super) slot: Option<crate::slots::PlaybackSlot>,
}

impl Runtime {
    /// Kills the key's previous run, purges the rung from `start` and spawns a main or early run.
    /// [ts:modules/streaming/transcoding/transcoding.service.ts:790-860]
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn spawn_job(
        self: &Arc<Self>,
        s: &Arc<Session>,
        quality: &str,
        start: u32,
        (hw, requested_hw): (HwAccel, HwAccel),
        restarts: u32,
        kind: JobKind,
        avoid: Option<&str>,
    ) -> Option<Arc<Job>> {
        let key = s.key(kind);
        let start = core_session::latest_run_start(&s.req.decide.info, &s.plan)
            .map_or(start, |l| start.min(l));
        // Callers wait for the extract (`burn_in_ready`) outside the key lock.
        if let Some(ass) = self.burn_in_extract(&s.req)
            && !ass.exists()
        {
            tracing::error!(key, "burn-in: no {}", ass.display());
            return None;
        }
        if !self.registered(&s.sid) {
            return None;
        }
        if let Some(old) = self.job(&key)
            && old.producing()
        {
            old.kill().await;
        }
        let dir = self.cache.rung_dir(
            s.owner.as_deref(),
            s.media_file_id,
            &s.cache_hash(kind),
            quality,
        );
        let var_stream_map = s.plan.multi_audio;
        let tracks = if var_stream_map {
            s.req.decide.info.audio.len() + 1
        } else {
            1
        };
        let ext = if s.plan.use_ts { "ts" } else { "m4s" };
        let dir_s = dir.to_string_lossy().into_owned();
        let build = |hw, caps: &HostCaps, dev: &fliks_engine_core::hw::Device| {
            let args = core_session::vod_args(&core_session::RunInput {
                req: &s.req,
                decision: &s.decision,
                streaming: &s.streaming,
                plan: &s.plan,
                input_path: &s.path,
                output_dir: &dir_s,
                quality,
                start_segment: start,
                hw,
                early: kind == JobKind::Early,
                encode_threads: self.slots.encode_threads(),
            });
            fliks_engine_core::args::vod(&args, caps, dev).map(|a| s.with_source(a))
        };
        let mut placed = None;
        if hw != HwAccel::None {
            let sticky = s.m.locked().device.clone();
            let variant = &s.decision.video_variant;
            for d in self.gpu_candidates(sticky.as_deref(), avoid, |d| can_encode(d, variant)) {
                match build(
                    d.detected.hw_accel,
                    &d.detected.host_caps(),
                    &d.device(self.opencl_device()),
                ) {
                    Ok(a) => {
                        placed = Some((d, a));
                        break;
                    }
                    Err(e) => tracing::warn!(key, device = d.id, "argv: {e}"),
                }
            }
        }
        let (argv, hw, slot) = match placed {
            Some((d, a)) => {
                s.m.locked().device = Some(d.id.clone());
                (
                    a,
                    d.detected.hw_accel,
                    Some(self.slots.playback_on(Some(&d.id))),
                )
            }
            None => {
                if hw != HwAccel::None {
                    tracing::warn!(key, "no device can run it, CPU instead");
                }
                let caps = self.caps().unwrap_or_default();
                let dev = self.device(&caps);
                match build(HwAccel::None, &caps, &dev) {
                    Ok(a) => (a, HwAccel::None, None),
                    Err(e) => {
                        tracing::error!(key, "argv: {e}");
                        return None;
                    }
                }
            }
        };
        {
            let (dir, ext, encoder) = (dir.clone(), ext, format!("{hw:?}"));
            let _ = tokio::task::spawn_blocking(move || {
                claim_rung(&dir, &encoder);
                purge_from(&dir, var_stream_map, tracks, start, ext)
            })
            .await;
        }
        let run = Run {
            key,
            kind,
            quality: quality.into(),
            dir,
            var_stream_map,
            tracks,
            ext,
            start,
            hw: (hw, requested_hw),
            restarts,
            remux: None,
            duration: s.plan.duration,
            item: None,
            slot,
        };
        self.launch(s, run, &argv).await
    }

    /// Part `part`'s run of an item from its local segment `start`, on its own key and directory.
    /// Audio never runs on a GPU, so the hardware fields stay `none`.
    pub(super) async fn spawn_item_job(
        self: &Arc<Self>,
        s: &Arc<Session>,
        part: usize,
        start: u32,
        restarts: u32,
    ) -> Option<Arc<Job>> {
        let item = s.plan.item.as_ref()?;
        let (span, run) = (item.timeline.parts.get(part)?, item.parts.get(part)?);
        let key = s.item_key(part);
        if let Some(old) = self.job(&key)
            && old.producing()
        {
            old.kill().await;
        }
        let quality = format!("p{part}");
        let dir = self
            .cache
            .rung_dir(s.owner.as_deref(), s.media_file_id, &s.hash, &quality);
        let ext = if s.plan.use_ts { "ts" } else { "m4s" };
        {
            let dir = dir.clone();
            let _ =
                tokio::task::spawn_blocking(move || purge_from(&dir, false, 1, start, ext)).await;
        }
        let input = self.map_media_path(&run.path);
        let dir_s = dir.to_string_lossy().into_owned();
        let argv = fliks_engine_core::item::run_args(&fliks_engine_core::item::RunArgs {
            input_path: &input,
            output_dir: &dir_s,
            part_start_s: run.start_s,
            part_duration_s: span.duration_s,
            part_offset_s: span.offset_s,
            start_segment: start,
            stream_index: run.stream_index,
            plan: &s.decision.response.audio_plan,
            use_ts: s.plan.use_ts,
            libfdk_aac: self.caps().unwrap_or_default().libfdk_aac,
            pitch_semitones: item.pitch_semitones,
        });
        let run = Run {
            key,
            kind: JobKind::Main,
            quality,
            dir,
            var_stream_map: false,
            tracks: 1,
            ext,
            start,
            hw: (HwAccel::None, HwAccel::None),
            restarts,
            remux: None,
            duration: span.duration_s,
            item: Some(part),
            slot: None,
        };
        self.launch(s, run, &argv).await
    }

    /// A copy-video run from `start`: one file per GOP into its own directory, assembled onto
    /// the session's remux directory. [ts:modules/streaming/transcoding/transcoding.service.ts:1447-1580]
    pub(super) async fn spawn_remux(
        self: &Arc<Self>,
        s: &Arc<Session>,
        start: u32,
    ) -> Option<Arc<Job>> {
        if !self.registered(&s.sid) {
            return None;
        }
        let key = s.key(JobKind::Remux);
        let start = core_session::latest_run_start(&s.req.decide.info, &s.plan)
            .map_or(start, |l| start.min(l));
        if let Some(old) = self.job(&key)
            && old.producing()
        {
            old.kill().await;
        }
        let caps = self.caps().unwrap_or_default();
        let plan = &s.plan;
        let grid = plan.remux_grid.as_ref();
        let audio_grid = remux_audio_grid(
            Some(core_session::remux_audio_basis(&s.decision)),
            caps.libfdk_aac,
        );
        let origin = plan.timeline.origin;
        let seg = plan.segment_duration;
        let run = match remux_run_start(grid, start as usize, seg, origin, audio_grid) {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(key, "remux run: {e}");
                return None;
            }
        };
        let dir = self.cache.rung_dir(
            s.owner.as_deref(),
            s.media_file_id,
            &s.cache_hash(JobKind::Remux),
            "remux",
        );
        // Per run: a run still being reaped must not delete this one's GOPs.
        let gop_dir = dir.join(format!("gop-{}", crate::random_hex(4)));
        if let Err(e) = tokio::fs::create_dir_all(&gop_dir).await {
            tracing::error!(key, "mkdir {}: {e}", gop_dir.display());
            return None;
        }
        let gop_s = gop_dir.to_string_lossy().into_owned();
        let args = core_session::remux_args(
            &core_session::RunInput {
                req: &s.req,
                decision: &s.decision,
                streaming: &s.streaming,
                plan,
                input_path: &s.path,
                output_dir: &gop_s,
                quality: "remux",
                start_segment: start,
                hw: HwAccel::None,
                early: false,
                encode_threads: self.slots.encode_threads(),
            },
            &run,
        );
        let argv = match fliks_engine_core::args::remux(&args, &caps) {
            Ok(a) => s.with_source(a),
            Err(e) => {
                tracing::error!(key, "remux argv: {e}");
                return None;
            }
        };
        let renditions = if plan.multi_audio {
            s.req.decide.info.audio.len()
        } else {
            0
        };
        let mut asm_plan = remux_assembly_plan(
            grid,
            start as usize,
            &run,
            origin,
            Some(seg),
            Some(renditions as u32),
        );
        asm_plan.use_ts = plan.use_ts;
        asm_plan.dv81_level = s
            .decision
            .dv81
            .then(|| s.req.decide.info.video.first().and_then(|v| v.dv_level))
            .flatten();
        let run = Run {
            key,
            kind: JobKind::Remux,
            quality: "remux".into(),
            dir: dir.clone(),
            var_stream_map: false,
            tracks: renditions + 1,
            ext: if plan.use_ts { "ts" } else { "m4s" },
            start,
            hw: (HwAccel::None, HwAccel::None),
            restarts: 0,
            remux: Some(Remux::new(asm_plan, dir, gop_dir)),
            duration: plan.duration,
            item: None,
            slot: None,
        };
        self.launch(s, run, &argv).await
    }

    /// Whether the session is still held by the registry (live or within its revive window).
    pub(super) fn registered(&self, sid: &str) -> bool {
        let reg = self.reg.locked();
        reg.sessions.contains_key(sid) || reg.tombstones.contains_key(sid)
    }

    /// Spawns ffmpeg, registers the job and starts its watcher.
    async fn launch(
        self: &Arc<Self>,
        s: &Arc<Session>,
        r: Run,
        argv: &[String],
    ) -> Option<Arc<Job>> {
        let key = r.key;
        if self.peek(&s.sid).is_none() {
            tracing::debug!(key, "session gone, no run");
            return None;
        }
        // Between GC ticks a few rungs can fill the disk: free what is idle once, then refuse.
        if self.check_disk(&r.dir).await.is_err() {
            self.cache_gc().await;
            if let Err(e) = self.check_disk(&r.dir).await {
                tracing::error!(key, "{e}");
                return None;
            }
        }
        tracing::info!(key, quality = r.quality, start = r.start, hw = ?r.hw.0, "ffmpeg start");
        tracing::debug!(key, "ffmpeg {}", loggable(argv));
        // A stream copy takes no CPU worth a share of the encode threads.
        let slot = match r.slot {
            None if r.kind != JobKind::Remux => Some(self.slots.playback_on(None)),
            slot => slot,
        };
        let device = slot.as_ref().and_then(|s| s.device()).map(String::from);
        // A key change needs an ffmpeg with the `rubberband` filter, not always the main one.
        let pitched = r.item.is_some()
            && s.plan
                .item
                .as_ref()
                .is_some_and(|i| i.pitch_semitones != 0.0);
        let bin = if pitched {
            let tools = self.karaoke.tools(&self.ffmpeg).await;
            let Some(bin) = tools.pitch_ffmpeg.as_deref() else {
                tracing::error!(
                    key,
                    "pitch shift asked and no ffmpeg has the rubberband filter"
                );
                return None;
            };
            bin
        } else {
            &self.ffmpeg
        };
        let proc = match Ffmpeg::spawn(bin, argv).await {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(key, "spawn {bin}: {e}");
                return None;
            }
        };
        let job = Arc::new(Job {
            key: key.clone(),
            kind: r.kind,
            variant: s.variant(r.kind),
            hash: s.hash.clone(),
            media_file_id: s.media_file_id,
            owner: s.owner.clone(),
            quality: r.quality.clone(),
            dir: r.dir,
            var_stream_map: r.var_stream_map,
            tracks: r.tracks,
            ext: r.ext,
            start_segment: r.start,
            requested_hw: r.hw.1,
            hw: r.hw.0,
            segment_duration: s.plan.segment_duration,
            fps: s.plan.source_fps,
            duration: r.duration,
            item: r.item,
            restarts: r.restarts,
            device,
            natural_end_ms: (r.kind == JobKind::Early)
                .then(|| (early_run_seconds(s.plan.segment_duration) * 1000.0) as i64),
            proc,
            m: Mutex::new(JobMut {
                sets: vec![SegmentSet::default(); r.tracks],
                inits: vec![false; r.tracks],
                settled: false,
                paused: false,
                frontier_hint: None,
                lead: Default::default(),
                killed: false,
                pending: r.remux.is_some(),
                started_ms: now_ms(),
                last_progress_ms: now_ms(),
                seen_lines: 0,
                tmp_bytes: 0,
                cpu_ms: 0,
                reason: None,
            }),
            remux: r.remux,
            slot: Mutex::new(slot),
            changed: watch::channel(0).0,
            awaiting_first: Default::default(),
        });
        job.scan().await;
        let replaced = {
            let mut reg = self.reg.locked();
            // A request holding the session from before its release must not start a run.
            let live = reg.sessions.contains_key(&s.sid) || reg.tombstones.contains_key(&s.sid);
            live.then(|| reg.jobs.insert(key.clone(), job.clone()))
        };
        let Some(replaced) = replaced else {
            tracing::debug!(key, "session released meanwhile, run stopped");
            job.kill().await;
            let (remux, cache, s) = (job.remux.clone(), self.cache.clone(), s.clone());
            let _ = tokio::task::spawn_blocking(move || {
                if let Some(r) = remux {
                    r.asm.locked().finish(false);
                }
                // Until `release` is done a sibling run may still write there: it removes them.
                if s.m.locked().released {
                    instance_dirs(&cache, &s).iter().for_each(|d| remove_dir(d));
                }
            })
            .await;
            return None;
        };
        if let Some(old) = replaced.filter(|o| o.producing()) {
            tokio::spawn(kill_all(vec![old]));
        }
        self.events.emit(EngineEvent::JobStarted {
            job_key: key,
            media_file_id: s.media_file_id,
            quality: r.quality,
            start_segment: r.start,
            hw_accel: r.hw.0,
        });
        tokio::spawn(self.clone().watch(job.clone(), s.clone()));
        Some(job)
    }

    /// A run that produced no media (ffmpeg seeked past the end of the source) fails: its files
    /// are removed so nothing empty stays cached, and it is logged once. `file` is the empty one.
    pub async fn discard_no_media(
        &self,
        job: Option<&Arc<Job>>,
        file: &Path,
        start: u32,
        s: &Session,
    ) {
        let dir = match job {
            Some(j) => {
                if j.m.locked().reason.replace(NO_MEDIA) == Some(NO_MEDIA) {
                    return;
                }
                self.unregister(j);
                j.dir.clone()
            }
            None => file.parent().map(Path::to_path_buf).unwrap_or_default(),
        };
        tracing::warn!(
            path = %s.path,
            start_s = segment_index_to_seconds(start, s.plan.segment_duration, s.plan.source_fps),
            "ffmpeg produced no media, run discarded"
        );
        let _ = tokio::task::spawn_blocking(move || remove_dir(&dir)).await;
        if let Some(j) = job {
            j.scan().await;
        }
    }

    /// Drops `job` from the registry unless another run replaced it.
    pub(super) fn unregister(&self, job: &Arc<Job>) {
        let mut reg = self.reg.locked();
        if reg.jobs.get(&job.key).is_some_and(|j| Arc::ptr_eq(j, job)) {
            reg.jobs.remove(&job.key);
        }
    }

    /// Kills a hung run or one past its natural end; it ends failed and the next request restarts it.
    async fn watchdog(&self, job: &Arc<Job>) {
        let (now, lines) = (now_ms(), job.proc.stderr_lines());
        let cpu = job.proc.cpu_time_ms();
        let verdict = {
            let mut m = job.m.locked();
            if m.seen_lines != lines {
                m.seen_lines = lines;
                m.last_progress_ms = now;
            }
            let cpu_delta_ms = cpu.map_or(0, |c| c.saturating_sub(m.cpu_ms));
            m.cpu_ms = cpu.unwrap_or(m.cpu_ms);
            if cpu_delta_ms > 0 {
                m.last_progress_ms = now;
            }
            job_watch(
                &JobWatchInput {
                    now_ms: now,
                    started_ms: m.started_ms,
                    last_progress_ms: m.last_progress_ms,
                    paused: m.paused,
                    cpu_delta_ms,
                    natural_end_ms: job.natural_end_ms,
                },
                &self.lifetime(),
            )
        };
        let reason = match verdict {
            JobWatch::Ok => return,
            JobWatch::Stalled => "stalled",
            JobWatch::Overran => OVERRAN,
        };
        tracing::warn!(key = job.key, reason, "ffmpeg hung, killing it");
        job.m.locked().reason = Some(reason);
        job.proc.kill().await;
    }

    /// One assembler pass off the async threads; true when it gave up.
    async fn pump(job: &Job) -> bool {
        let Some(r) = job.remux.clone() else {
            return false;
        };
        tokio::task::spawn_blocking(move || {
            let mut a = r.asm.locked();
            a.pump();
            a.stopped()
        })
        .await
        .unwrap_or(true)
    }

    /// Follows the run's output until it exits, then falls back when its hardware failed. [ts:modules/streaming/transcoding/transcoding.service.ts:870-940]
    // A boxed `dyn Future`: the watcher respawns through `spawn_job`, which spawns a watcher.
    pub(super) fn watch(
        self: Arc<Self>,
        job: Arc<Job>,
        s: Arc<Session>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            loop {
                if Self::pump(&job).await && !job.killed() {
                    // Its output cannot be served: the next request starts over.
                    tracing::error!(key = job.key, "remux assembly gave up, stopping the run");
                    self.unregister(&job);
                    job.kill().await;
                }
                if job.scan().await {
                    job.changed.send_modify(|v| *v += 1);
                }
                if job.proc.exited().is_some() {
                    break;
                }
                self.watchdog(&job).await;
                if job.proc.exited().is_some() {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(WATCH_EVERY) => {}
                    _ = job.proc.wait() => {}
                }
            }
            let exit = job.proc.exited().unwrap();
            job.slot.locked().take();
            if let Some(r) = job.remux.clone() {
                let clean = exit.code == Some(0) && !job.killed();
                let _ = tokio::task::spawn_blocking(move || r.asm.locked().finish(clean)).await;
            }
            job.scan().await;
            job.m.locked().pending = false;
            // A replacement in the same rung purges at its start; another rung's leftover stays.
            if job.killed()
                && !self
                    .job(&job.key)
                    .is_some_and(|j| !Arc::ptr_eq(&j, &job) && j.dir == job.dir)
            {
                let (dir, vsm, tracks) = (job.dir.clone(), job.var_stream_map, job.tracks);
                let _ = tokio::task::spawn_blocking(move || purge_tmp(&dir, vsm, tracks)).await;
            }
            if exit.code == Some(0) && !job.killed() && job.produced_nothing().await {
                let init = job.file_path(0, SegmentName::Init(None));
                self.discard_no_media(Some(&job), &init, job.start_segment, &s)
                    .await;
            }
            let state = job.state();
            // A device is forgiven on a run that worked, not on one killed before its first segment.
            let worked = state == JobState::Done
                || (state == JobState::Killed && job.has(0, job.start_segment));
            if worked && let Some(d) = &job.device {
                self.slots.device_ok(d);
                s.m.locked().hw_retried = false;
            }
            if state == JobState::Failed {
                tracing::warn!(
                    key = job.key,
                    ?exit,
                    "ffmpeg failed:\n{}",
                    job.proc.stderr_tail().join("\n")
                );
            }
            self.events.emit(EngineEvent::JobEnded {
                job_key: job.key.clone(),
                state,
                exit_code: exit.code,
                reason: job.m.locked().reason.map(String::from),
            });
            // The replacement is registered before the waiters wake, so they move on to it.
            if state == JobState::Failed
                && !matches!(job.m.locked().reason, Some(NO_MEDIA | OVERRAN))
                && job.hw != HwAccel::None
            {
                self.clone().fall_back(&job, &s).await;
            }
            job.m.locked().settled = true;
            job.changed.send_modify(|v| *v += 1);
        })
    }

    /// A failed hardware run is retried once on another device, then on the CPU; the device that
    /// failed counts against its health.
    async fn fall_back(self: Arc<Self>, job: &Arc<Job>, s: &Arc<Session>) {
        let lock = self.lock_for(&job.key);
        let _g = lock.lock().await;
        if let Some(d) = &job.device {
            self.slots.device_failed(d);
        }
        let emit = |to| {
            self.events.emit(EngineEvent::HwFallback {
                job_key: job.key.clone(),
                session_id: Some(s.sid.clone()),
                from: job.hw,
                to,
                stderr_tail: job.proc.stderr_tail(),
            })
        };
        let current = self.job(&job.key);
        if !current.as_ref().is_some_and(|j| Arc::ptr_eq(j, job)) {
            // Another run took the key: the hardware still failed, the replacement stands.
            emit(current.map_or(HwAccel::None, |j| j.hw));
            return;
        }
        let variant = &s.decision.video_variant;
        let other = job.device.is_some()
            && !self
                .gpu_candidates(None, job.device.as_deref(), |d| can_encode(d, variant))
                .is_empty();
        let retry = other && !std::mem::replace(&mut s.m.locked().hw_retried, true);
        let to = if retry { job.hw } else { HwAccel::None };
        tracing::warn!(key = job.key, from = ?job.hw, ?to, "hardware run failed");
        emit(to);
        s.m.locked().init_gen += 1;
        if s.pinned() {
            s.guard_arm();
        }
        // The new encoder writes its own init: the failed run's segments cannot join it, so the
        // rung restarts at the first gap.
        let start = job.m.locked().sets[0]
            .first_missing(job.start_segment)
            .unwrap_or(job.start_segment);
        let dir = job.dir.clone();
        let _ = tokio::task::spawn_blocking(move || remove_dir(&dir)).await;
        let hw = (to, job.requested_hw);
        let avoid = job.device.as_deref().filter(|_| retry);
        self.spawn_job(
            s,
            &job.quality,
            start,
            hw,
            job.restarts + 1,
            job.kind,
            avoid,
        )
        .await;
    }
}

/// A rung holds one encoder's init and segments: another encoder empties it first.
pub(super) fn claim_rung(dir: &Path, encoder: &str) {
    let marker = dir.join(ENCODER_FILE);
    if std::fs::read_to_string(&marker).ok().as_deref() != Some(encoder) {
        remove_dir(dir);
    }
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(marker, encoder);
}

fn track_dirs(dir: &Path, var_stream_map: bool, tracks: usize) -> Vec<PathBuf> {
    if var_stream_map {
        (0..tracks).map(|t| dir.join(t.to_string())).collect()
    } else {
        vec![dir.to_path_buf()]
    }
}

/// Drops a previous run's segments at and after `start`: one timeline forward of the restart.
/// A `.tmp` goes at any number: a killed run leaves one wherever it stopped.
/// [ts:modules/streaming/transcoding/segment-utils.ts:127-170]
pub(super) fn purge_from(dir: &Path, var_stream_map: bool, tracks: usize, start: u32, ext: &str) {
    for d in track_dirs(dir, var_stream_map, tracks) {
        let _ = std::fs::create_dir_all(&d);
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let tmp = name.strip_suffix(".tmp");
            let base = tmp.unwrap_or(&name);
            if let Some(SegmentName::Segment(n)) = parse_segment_name(base)
                && base.ends_with(ext)
                && (tmp.is_some() || n >= start)
            {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// Removes the in-flight `.tmp` segments a killed run left behind.
pub(super) fn purge_tmp(dir: &Path, var_stream_map: bool, tracks: usize) {
    for d in track_dirs(dir, var_stream_map, tracks) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().ends_with(".tmp") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::loggable;

    #[test]
    fn the_log_line_hides_the_bearer_of_a_source_header_only() {
        let argv: Vec<String> = [
            "-reconnect",
            "1",
            "-headers",
            "Authorization: Bearer secret-token\r\n",
            "-i",
            "http://front/api/stream/1?sid=s",
            "-metadata",
            "title=Bearer of bad news",
        ]
        .map(String::from)
        .to_vec();
        let line = loggable(&argv);
        assert!(!line.contains("secret-token"), "{line}");
        assert!(line.contains("-headers Authorization: Bearer <redacted> -i http://front/"));
        assert!(
            line.contains("title=Bearer of bad news"),
            "other arguments stay: {line}"
        );
    }
}
