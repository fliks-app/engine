//! Serving a segment, init or audio file: from the cache, an early run or a fresh run.

use super::{
    Fetch, HAND_OVER_POLL, HAND_OVER_WAIT, Job, JobKind, Runtime, SEGMENT_WAIT, Session,
    layout_path,
};
use crate::cache::remove_dir;
use crate::lock::Locked;
use fliks_engine_core::mp4::grid_segment_index;
use fliks_engine_core::session::{
    self as core_session, EARLY_PROBE_SEGMENTS, EARLY_WAIT_MS, ResolveInput, ResumeAction,
    SEEK_WAIT_THRESHOLD, SegmentName, SegmentSet, seconds_to_segment,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// Past a short track's sound, asking a segment is asking for the run started before it.
fn run_start(s: &Session, segment: u32) -> u32 {
    core_session::latest_run_start(&s.req.decide.info, &s.plan).map_or(segment, |l| segment.min(l))
}

impl Runtime {
    /// Waits up to `timeout` for a file of `job`, following the job that replaced it on the same
    /// rung (a CPU fallback).
    pub(super) async fn wait_file(
        &self,
        mut job: Arc<Job>,
        track: usize,
        name: SegmentName,
        timeout: Duration,
    ) -> (Arc<Job>, bool) {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let ok = match name {
                SegmentName::Init(_) => job.wait_init(track, left).await,
                SegmentName::Segment(n) => job.wait_segment(track, n, left).await,
            };
            // A killed job is being replaced under the key lock: wait it out to see the replacement.
            if !ok && job.killed() {
                let lock = self.lock_for(&job.key);
                let _ = tokio::time::timeout_at(deadline, lock.lock()).await;
            }
            match self.job(&job.key) {
                Some(next)
                    if !ok
                        && !Arc::ptr_eq(&next, &job)
                        && next.quality == job.quality
                        && !left.is_zero() =>
                {
                    job = next;
                    // A run never goes back, and one moved far before the segment is long to
                    // reach it: answer for the new one (a 503), so the retry can move it.
                    if matches!(name, SegmentName::Segment(n)
                        if n < job.start_segment || n - job.start_segment > SEEK_WAIT_THRESHOLD)
                    {
                        return (job, false);
                    }
                }
                _ => return (job, ok),
            }
        }
    }

    /// Waits, the key's lock free, until whoever waits for `e`'s first segment has it: readers far
    /// apart would otherwise take the run from each other for ever. A 503 past `deadline`.
    pub(super) async fn hand_over(&self, e: &Job, deadline: Instant) -> Result<(), Fetch> {
        self.resume_for_waiter(e).await;
        while e.first_awaited() {
            if Instant::now() >= deadline {
                return Err(Fetch::Retry(1));
            }
            tokio::time::sleep(HAND_OVER_POLL).await;
        }
        Ok(())
    }

    /// The job that serves `quality` for a request at `requested`, spawning or restarting one as
    /// the seek/switch matrix says. [ts:modules/streaming/transcoding/transcoding.service.ts:743-812]
    async fn ensure_job(
        self: &Arc<Self>,
        s: &Arc<Session>,
        quality: Option<&str>,
        track: usize,
        requested: u32,
    ) -> Result<Arc<Job>, Fetch> {
        let key = s.job_key();
        let lock = self.lock_for(&key);
        let deadline = Instant::now() + HAND_OVER_WAIT;
        loop {
            let g = self.lock_settled(&lock, &key).await;
            if !self.registered(&s.sid) {
                return Err(Fetch::Failed);
            }
            let mut requested = requested;
            let mut restarts = 0;
            let prev = self.job(&key);
            let hw = self.run_hw(prev.as_deref());
            // Audio (`None`) never picks the rung: the running one, read under the lock.
            let quality = match (quality, &prev) {
                (Some(q), _) => q.to_owned(),
                (None, Some(e)) if e.producing() => e.quality.clone(),
                (None, _) => s.m.locked().rung.clone().unwrap_or_else(|| {
                    let (w, h) = core_session::rung_source_size(s.req.decide.info.video.first());
                    core_session::top_rung(w, h, s.decision.use_hdr_ladder, &s.req.decide.caps)
                        .into()
                }),
            };
            if let Some(e) = prev {
                restarts = e.restarts + 1;
                let quality_match = e.quality == quality;
                // Another rung: start where this request is (an init already asks for the resume floor).
                if !quality_match {
                    if e.producing() {
                        e.kill().await;
                    }
                } else {
                    let run = e.existing_run(None);
                    // A run behind the request, or cut short, can leave video without its audio. Any
                    // other hole is one the track can't fill: a new run would not either.
                    let cut = run.killed || (!run.is_producing() && run.exit_code != Some(0));
                    let track = if cut || requested < run.start_segment {
                        track
                    } else {
                        0
                    };
                    let from = run.start_segment;
                    let input = ResolveInput {
                        run,
                        requested_segment: requested,
                        quality_match,
                        present: {
                            let m = e.m.locked();
                            m.sets.get(track).unwrap_or(&m.sets[0]).clone()
                        },
                    };
                    match core_session::resolve_existing(&input) {
                        ResumeAction::Serve | ResumeAction::Wait => {
                            self.resume_for_waiter(&e).await;
                            return Ok(e);
                        }
                        ResumeAction::Respawn(r) => {
                            if r.kill {
                                // The run a restart would start is the one already running.
                                if r.start_segment
                                    .is_some_and(|n| n > from && run_start(s, n) == from)
                                {
                                    self.resume_for_waiter(&e).await;
                                    return Ok(e);
                                }
                                if e.first_awaited() {
                                    drop(g);
                                    self.hand_over(&e, deadline).await?;
                                    continue;
                                }
                                e.kill().await;
                            }
                            if r.purge_cache {
                                let dir = e.dir.clone();
                                let _ = tokio::task::spawn_blocking(move || remove_dir(&dir)).await;
                            }
                            requested = r.start_segment.unwrap_or(requested);
                        }
                    }
                }
            }
            return self
                .spawn_job(s, &quality, requested, hw, restarts, JobKind::Main, None)
                .await
                .ok_or(Fetch::Failed);
        }
    }

    /// A request waits on a throttled run: wake it now, the next tick re-pauses it if still ahead.
    pub(super) async fn resume_for_waiter(&self, e: &Job) {
        if e.m.locked().paused {
            e.pause(self.pause_capability(), false).await;
        }
    }

    /// The session's remux run for a request at `requested` (`audio`: the 1-based rendition),
    /// reused while the assembler can reach it. [ts:modules/streaming/transcoding/transcoding.service.ts:1447-1470]
    async fn ensure_remux(
        self: &Arc<Self>,
        s: &Arc<Session>,
        requested: u32,
        audio: Option<usize>,
    ) -> Result<Arc<Job>, Fetch> {
        let key = s.key(JobKind::Remux);
        let requested = run_start(s, requested);
        let lock = self.lock_for(&key);
        let deadline = Instant::now() + HAND_OVER_WAIT;
        loop {
            let g = self.lock_settled(&lock, &key).await;
            if !self.registered(&s.sid) {
                return Err(Fetch::Failed);
            }
            let mut requested = requested;
            if let Some(e) = self.job(&key) {
                let input = ResolveInput {
                    run: e.existing_run(audio),
                    requested_segment: requested,
                    quality_match: true,
                    present: SegmentSet::default(),
                };
                match core_session::resolve_existing(&input) {
                    ResumeAction::Serve | ResumeAction::Wait => {
                        self.resume_for_waiter(&e).await;
                        return Ok(e);
                    }
                    ResumeAction::Respawn(r) => {
                        if r.kill {
                            if e.first_awaited() {
                                drop(g);
                                self.hand_over(&e, deadline).await?;
                                continue;
                            }
                            e.kill().await;
                        }
                        requested = r.start_segment.unwrap_or(requested);
                    }
                }
            }
            return self.spawn_remux(s, requested).await.ok_or(Fetch::Failed);
        }
    }

    /// The early companion of `quality`: reused while it runs or once it ended cleanly, else
    /// killed, cleaned and spawned again. [ts:modules/streaming/transcoding/transcoding.service.ts:965-1060]
    pub(super) async fn early_job(
        self: &Arc<Self>,
        s: &Arc<Session>,
        quality: &str,
    ) -> Option<Arc<Job>> {
        let key = s.key(JobKind::Early);
        let lock = self.lock_for(&key);
        let _g = self.lock_settled(&lock, &key).await;
        if !self.registered(&s.sid) {
            return None;
        }
        if let Some(e) = self.job(&key) {
            let clean = e.proc.exited().is_some_and(|x| x.code == Some(0));
            if e.quality == quality && (e.producing() || clean) {
                return Some(e);
            }
            self.unregister(&e);
            e.kill().await;
            let dir = e.dir.clone();
            let _ = tokio::task::spawn_blocking(move || remove_dir(&dir)).await;
        }
        self.spawn_job(s, quality, 0, self.start_hw(), 0, JobKind::Early, None)
            .await
    }

    /// A file of `quality`'s early companion, started when none runs; `None` to fall through to the main.
    async fn companion_file(
        self: &Arc<Self>,
        s: &Arc<Session>,
        quality: &str,
        track: usize,
        name: SegmentName,
    ) -> Option<Fetch> {
        let running = self
            .job(&s.key(JobKind::Early))
            .filter(|e| e.quality == quality);
        let early = match running {
            Some(e) => e,
            None => self.early_job(s, quality).await?,
        };
        if early.quality != quality {
            return None;
        }
        self.early_file(early, track, name).await
    }

    /// A 503 the player retries while the burn-in's extract is still being written.
    async fn burn_in_wait(self: &Arc<Self>, s: &Session) -> Option<Fetch> {
        match self.burn_in_ready(s, Some(SEGMENT_WAIT)).await {
            Ok(true) => None,
            Ok(false) => Some(Fetch::Retry(1)),
            Err(e) => {
                tracing::error!(sid = s.sid, "burn-in: {e}");
                Some(Fetch::Failed)
            }
        }
    }

    /// A file of the early companion within its short wait, `None` to fall through to the main.
    async fn early_file(&self, early: Arc<Job>, track: usize, name: SegmentName) -> Option<Fetch> {
        let t0 = Instant::now();
        let wait = Duration::from_millis(EARLY_WAIT_MS.into());
        let (job, landed) = self.wait_file(early, track, name, wait).await;
        if !landed {
            tracing::warn!(
                key = job.key,
                ?name,
                "early companion missed its wait, main instead"
            );
            return None;
        }
        let path = job.file_path(track, name);
        Some(finish(path, job, true, t0).await)
    }

    /// A video file of `quality` (`docs/spec/runtime.md` section 4).
    pub async fn video_file(
        self: &Arc<Self>,
        s: &Arc<Session>,
        quality: &str,
        name: SegmentName,
    ) -> Fetch {
        let key = s.job_key();
        let existing = self.job(&key);
        let same = existing.as_ref().filter(|j| j.quality == quality).cloned();
        let early = self
            .job(&s.key(JobKind::Early))
            .filter(|e| e.quality == quality);
        // The early companion's init is decode-compatible and lands first.
        // [ts:modules/streaming/streaming.controller.ts:2289-2345]
        if let (SegmentName::Init(_), Some(_), Some(e)) = (name, &same, &early)
            && let Some(f) = self.early_file(e.clone(), 0, name).await
        {
            return f;
        }
        if let (Some(j), SegmentName::Segment(n)) = (&same, name)
            && j.has(0, n)
        {
            return ready(j.file_path(0, name), Some(j.clone()), 0.0, true);
        }
        if same.is_none() {
            // An earlier run of this rung left the file: serve it without spawning. [new]
            let dir = self
                .cache
                .rung_dir(s.owner.as_deref(), s.media_file_id, &s.hash, quality);
            let ext = if s.plan.use_ts { "ts" } else { "m4s" };
            let path = layout_path(&dir, s.plan.multi_audio, 0, ext, name);
            if tokio::fs::metadata(&path).await.is_ok_and(|m| m.len() > 0) {
                return ready(path, existing, 0.0, true);
            }
        }
        if let Some(f) = self.burn_in_wait(s).await {
            return f;
        }
        // A resume's seg-0/seg-1 probe and an init go to the bounded early companion, never
        // relocating the main. [ts:modules/streaming/streaming.controller.ts:2409-2480]
        let floor = s.resume_floor(existing.as_deref());
        let probe = s.plan.probes_seg_zero
            && floor > EARLY_PROBE_SEGMENTS
            && match name {
                SegmentName::Init(_) => same.is_none(),
                SegmentName::Segment(n) => n < EARLY_PROBE_SEGMENTS,
            };
        if probe && let Some(f) = self.companion_file(s, quality, 0, name).await {
            return f;
        }
        let t0 = Instant::now();
        let job = match (name, same) {
            (SegmentName::Init(_), Some(j)) => j,
            (SegmentName::Init(_), None) => match self.ensure_job(s, Some(quality), 0, floor).await
            {
                Ok(j) => j,
                Err(f) => return f,
            },
            (SegmentName::Segment(n), _) => match self.ensure_job(s, Some(quality), 0, n).await {
                Ok(j) => j,
                Err(f) => return f,
            },
        };
        let (job, landed) = self.wait_file(job, 0, name, SEGMENT_WAIT).await;
        let path = job.file_path(0, name);
        finish(path, job, landed, t0).await
    }

    /// Audio rendition `track` (1-based var_stream_map index) of the session's job, whatever rung
    /// it runs; spawns the rung the client plays (the top one before any) when none runs. [ts:modules/streaming/streaming.controller.ts:1909-2120]
    pub async fn audio_file(
        self: &Arc<Self>,
        s: &Arc<Session>,
        track: usize,
        name: SegmentName,
    ) -> Fetch {
        let key = s.job_key();
        let existing = self.job(&key);
        let job = match existing
            .filter(|j| j.producing() || matches!(name, SegmentName::Segment(n) if j.has(track, n)))
        {
            Some(j) => j,
            None => {
                if let Some(f) = self.burn_in_wait(s).await {
                    return f;
                }
                let start = match name {
                    SegmentName::Init(_) => s.resume_floor(None),
                    SegmentName::Segment(n) => n,
                };
                match self.ensure_job(s, None, track, start).await {
                    Ok(j) => j,
                    Err(f) => return f,
                }
            }
        };
        if track >= job.tracks {
            return Fetch::NotFound;
        }
        // A resume's rendition init and first segments come from the early companion.
        // [ts:modules/streaming/streaming.controller.ts:2008-2060]
        let want_early = job.start_segment > 0
            && match name {
                SegmentName::Init(_) => true,
                SegmentName::Segment(n) => n < EARLY_PROBE_SEGMENTS,
            };
        if want_early && let Some(f) = self.companion_file(s, &job.quality, track, name).await {
            return f;
        }
        // As for video, a missing segment may move the run: players can ask for the audio first.
        let job = match name {
            SegmentName::Segment(n) if !job.has(track, n) => {
                match self.ensure_job(s, None, track, n).await {
                    Ok(j) => j,
                    Err(f) => return f,
                }
            }
            _ => job,
        };
        let t0 = Instant::now();
        let (job, landed) = self.wait_file(job, track, name, SEGMENT_WAIT).await;
        let path = job.file_path(track, name);
        finish(path, job, landed, t0).await
    }

    /// A file of the remux run: `track` 0 is the video, `i > 0` audio rendition `i`. A file
    /// any run of the session assembled is served as is (same samples, same timeline).
    /// [ts:modules/streaming/streaming.controller.ts:1940-1975,2345-2380,2482-2500]
    pub async fn remux_file(
        self: &Arc<Self>,
        s: &Arc<Session>,
        track: usize,
        name: SegmentName,
    ) -> Fetch {
        let dir = self.cache.rung_dir(
            s.owner.as_deref(),
            s.media_file_id,
            &s.cache_hash(JobKind::Remux),
            "remux",
        );
        let ext = if s.plan.use_ts { "ts" } else { "m4s" };
        let path = layout_path(&dir, track > 0, track, ext, name);
        let existing = self.job(&s.key(JobKind::Remux));
        if tokio::fs::metadata(&path).await.is_ok_and(|m| m.len() > 0) {
            return ready(path, existing, 0.0, true);
        }
        let start = match name {
            SegmentName::Init(_) => s.remux_floor(existing.as_deref()),
            SegmentName::Segment(n) => n,
        };
        let audio = (track > 0).then_some(track);
        let t0 = Instant::now();
        let job = match self.ensure_remux(s, start, audio).await {
            Ok(j) => j,
            Err(f) => return f,
        };
        if track >= job.tracks {
            return Fetch::NotFound;
        }
        let (job, landed) = self.wait_file(job, track, name, SEGMENT_WAIT).await;
        finish(path, job, landed, t0).await
    }

    /// Starts the remux run at the segment a `startAt` falls in, unless one runs.
    /// [ts:modules/streaming/streaming.controller.ts:2155-2180]
    pub fn prewarm_remux(self: &Arc<Self>, s: &Arc<Session>, start_at: f64) {
        self.note_prewarm(s, "remux");
        if self
            .job(&s.key(JobKind::Remux))
            .is_some_and(|j| j.producing())
        {
            return;
        }
        let start = match &s.plan.remux_grid {
            Some(g) => grid_segment_index(&g.boundaries, start_at, s.plan.timeline.origin) as u32,
            None => seconds_to_segment(start_at, s.plan.segment_duration, None),
        };
        let (rt, s) = (self.clone(), s.clone());
        tokio::spawn(async move {
            let _ = rt.ensure_remux(&s, start, None).await;
        });
    }
}

pub(super) fn ready(
    path: PathBuf,
    job: Option<Arc<Job>>,
    waited_ms: f64,
    cache_hit: bool,
) -> Fetch {
    Fetch::Ready {
        path,
        job,
        waited_ms,
        cache_hit,
    }
}

/// The 503/404 rule after the wait. [ts:modules/streaming/streaming.controller.ts:2506-2545]
pub(super) async fn finish(path: PathBuf, job: Arc<Job>, landed: bool, t0: Instant) -> Fetch {
    let size = tokio::fs::metadata(&path).await.ok().map(|m| m.len());
    let probe = core_session::SegmentProbe {
        landed,
        size,
        producing: job.producing(),
        intentionally_killed: job.killed(),
    };
    match core_session::segment_response(&probe) {
        core_session::SegmentResponse::Serve => {
            ready(path, Some(job), t0.elapsed().as_secs_f64() * 1000.0, false)
        }
        core_session::SegmentResponse::Unavailable { retry_after_s } => Fetch::Retry(retry_after_s),
        core_session::SegmentResponse::NotFound => Fetch::NotFound,
    }
}
