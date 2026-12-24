//! A running ffmpeg or remux run and the files it has produced.

use super::{INIT_NON_EMPTY, JobKind, RENDITION_GRACE_MS, Session, now_ms};
use crate::lock::Locked;
use crate::proc::{Exit, Ffmpeg};
use crate::remux::Remux;
use crate::slots::PlaybackSlot;
use fliks_engine_core::api::{HwAccel, JobState, JobStats, SessionKind};
use fliks_engine_core::mp4::has_samples;
use fliks_engine_core::session::{
    ExistingRun, LeadHistory, PauseCapability, SegmentName, SegmentSet, SessionVariant,
    parse_segment_name, segment_index_to_seconds,
};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

/// How long the assembler of an exited run gets to finish before a request stops waiting for it.
const SETTLE_WAIT: Duration = Duration::from_secs(60);
const HAND_OVER_POLL: Duration = Duration::from_millis(50);

/// `JobEnded.reason` of a run that exited cleanly without writing its first segment's samples.
pub(super) const NO_MEDIA: &str = "no-media";
/// `JobEnded.reason` of an early companion the watchdog stopped at its natural end.
pub(super) const OVERRAN: &str = "overran";

pub(super) struct JobMut {
    pub(super) sets: Vec<SegmentSet>,
    pub(super) inits: Vec<bool>,
    /// The watcher listed the directories after the process exited: the sets are final.
    pub(super) settled: bool,
    pub(super) paused: bool,
    pub(super) frontier_hint: Option<u32>,
    pub(super) lead: LeadHistory,
    pub(super) killed: bool,
    /// A remux run's assembler still builds segments after the process exited.
    pub(super) pending: bool,
    /// Watchdog clocks; a resume restarts both.
    pub(super) started_ms: i64,
    pub(super) last_progress_ms: i64,
    pub(super) seen_lines: u64,
    pub(super) tmp_bytes: u64,
    pub(super) cpu_ms: u64,
    pub(super) reason: Option<&'static str>,
}

/// One ffmpeg run of a session key (`docs/spec/runtime.md` section 2).
pub struct Job {
    pub key: String,
    pub kind: JobKind,
    /// The cache variant of the session that started it.
    pub(super) variant: SessionVariant,
    pub hash: String,
    pub media_file_id: u32,
    pub owner: Option<String>,
    pub quality: String,
    pub dir: PathBuf,
    pub var_stream_map: bool,
    pub tracks: usize,
    pub ext: &'static str,
    pub start_segment: u32,
    pub requested_hw: HwAccel,
    pub hw: HwAccel,
    pub segment_duration: f64,
    pub fps: Option<f64>,
    pub duration: f64,
    /// The part of an item this run plays, to the end of the part.
    pub item: Option<usize>,
    pub restarts: u32,
    /// The hardware device the run holds a place on; `None` for software.
    pub device: Option<String>,
    /// Media time a run with a natural end produces (the early companion's `-to`), in ms.
    pub(super) natural_end_ms: Option<i64>,
    pub(super) proc: Ffmpeg,
    pub(super) remux: Option<Remux>,
    /// Held while the process lives; lent back while throttled.
    pub(super) slot: Mutex<Option<PlaybackSlot>>,
    pub(super) m: Mutex<JobMut>,
    pub(super) changed: watch::Sender<u64>,
    /// Requests waiting for the run's first segment.
    pub(super) awaiting_first: AtomicUsize,
}

/// One such request, counted until it is served or dropped.
struct Awaiting<'a>(&'a AtomicUsize);

impl Drop for Awaiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Job {
    /// Track `t`'s own directory: var_stream_map's `<t>/`, a remux run's audio `<t>/`.
    fn split(&self, t: usize) -> bool {
        self.var_stream_map || (self.kind == JobKind::Remux && t > 0)
    }

    pub fn track_dir(&self, t: usize) -> PathBuf {
        if self.split(t) {
            self.dir.join(t.to_string())
        } else {
            self.dir.clone()
        }
    }

    /// The init or segment file of track `t`.
    pub fn file_path(&self, t: usize, name: SegmentName) -> PathBuf {
        layout_path(&self.dir, self.split(t), t, self.ext, name)
    }

    /// The process lives or its output is still being assembled.
    pub fn producing(&self) -> bool {
        self.proc.exited().is_none() || self.m.locked().pending
    }

    /// The run ended without media and its files were removed.
    pub fn discarded(&self) -> bool {
        self.m.locked().reason == Some(NO_MEDIA)
    }

    pub fn killed(&self) -> bool {
        self.m.locked().killed
    }

    pub fn has(&self, t: usize, n: u32) -> bool {
        self.m.locked().sets.get(t).is_some_and(|s| s.contains(n))
    }

    /// The rendition this run produces: `remux` or its rung.
    fn rendition(&self) -> &str {
        match self.kind {
            JobKind::Remux => "remux",
            _ => &self.quality,
        }
    }

    fn of(&self, s: &Session) -> bool {
        s.media_file_id == self.media_file_id && s.owner == self.owner && s.hash == self.hash
    }

    /// The session plays this run: same file and profile, and the rendition it requested last.
    pub(super) fn plays(&self, s: &Session) -> bool {
        if !self.of(s) {
            return false;
        }
        if self.item.is_some() {
            return true;
        }
        let m = s.m.locked();
        match self.kind {
            JobKind::Remux => m.kind == SessionKind::Remux,
            JobKind::Main | JobKind::Early => {
                m.kind == SessionKind::Transcode
                    && m.rung.as_ref().is_none_or(|r| *r == self.quality)
            }
        }
    }

    /// `plays`, or the rendition the session asked for after the one it plays: a prewarmed switch
    /// target, which the throttle must not pause before its first request.
    pub(super) fn awaited_by(&self, s: &Session) -> bool {
        self.plays(s)
            || (self.of(s) && self.item.is_none() && {
                let m = s.m.locked();
                let current = match m.kind {
                    SessionKind::Remux => Some("remux"),
                    _ => m.rung.as_deref(),
                };
                let at = |r: &str| m.asked.get(r).copied();
                at(self.rendition()) > current.and_then(at)
            })
    }

    /// `plays`, or the session asked for this rendition less than `RENDITION_GRACE_MS` ago.
    pub(super) fn serves(&self, s: &Session, now: i64) -> bool {
        self.plays(s)
            || (self.of(s)
                && s.m
                    .locked()
                    .asked
                    .get(self.rendition())
                    .is_some_and(|t| now - t < RENDITION_GRACE_MS))
    }

    /// SIGKILLs the run and waits for it: a polite stop makes the muxer close the segment it was
    /// writing under its final name, while `temp_file` keeps a killed one out of it.
    pub async fn kill(&self) -> Exit {
        self.m.locked().killed = true;
        let exit = self.proc.kill().await;
        self.slot.locked().take();
        exit
    }

    pub async fn pause(&self, cap: PauseCapability, pause: bool) -> bool {
        let sent = self.proc.pause(cap, pause).await;
        if sent {
            {
                let mut m = self.m.locked();
                m.paused = pause;
                if !pause {
                    m.started_ms = now_ms();
                    m.last_progress_ms = m.started_ms;
                }
            }
            if let Some(r) = &self.remux {
                r.view.pause(pause);
            }
            if let Some(s) = &*self.slot.locked() {
                s.set_idle(pause);
            }
        }
        sent
    }

    pub(super) fn state(&self) -> JobState {
        let m = self.m.locked();
        match self.proc.exited() {
            None if m.paused => JobState::Paused,
            None => JobState::Running,
            Some(_) if m.killed => JobState::Killed,
            Some(_) if m.reason == Some(NO_MEDIA) => JobState::Failed,
            Some(e) if e.code == Some(0) => JobState::Done,
            Some(_) => JobState::Failed,
        }
    }

    pub fn stats(&self) -> JobStats {
        let state = self.state();
        let m = self.m.locked();
        let latest = m.sets.first().and_then(SegmentSet::latest);
        let percent = match (latest, self.duration > 0.0) {
            (Some(l), true) => {
                let done = segment_index_to_seconds(l + 1, self.segment_duration, self.fps);
                (done / self.duration * 100.0).min(100.0)
            }
            _ => 0.0,
        };
        JobStats {
            state,
            quality: self.quality.clone(),
            requested_hw: self.requested_hw,
            actual_hw: self.hw,
            start_segment: self.start_segment,
            frontier_segment: latest,
            transcode_percent: percent,
            throttled: m.paused,
            restarts: self.restarts,
            exit_code: self.proc.exited().and_then(|e| e.code),
            stderr_tail: self.proc.stderr_tail(),
        }
    }

    /// Waits until `pred` holds, the run is over (false) or the timeout (false).
    async fn wait_for(&self, timeout: Duration, pred: impl Fn(&JobMut) -> bool) -> bool {
        let mut rx = self.changed.subscribe();
        let deadline = Instant::now() + timeout;
        loop {
            {
                let m = self.m.locked();
                if pred(&m) {
                    return true;
                }
                if m.settled {
                    return false;
                }
            }
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => {}
                _ => return false,
            }
        }
    }

    pub async fn wait_segment(&self, t: usize, n: u32, timeout: Duration) -> bool {
        let _awaiting = (n == self.start_segment).then(|| {
            self.awaiting_first.fetch_add(1, Ordering::Relaxed);
            Awaiting(&self.awaiting_first)
        });
        self.wait_for(timeout, |m| m.sets.get(t).is_some_and(|s| s.contains(n)))
            .await
    }

    /// Lets the run give its first segment to whoever waits for it before it is moved, or readers
    /// far apart take it from each other for ever.
    pub(super) async fn hand_over(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.awaiting_first.load(Ordering::Relaxed) > 0
            && self.producing()
            && Instant::now() < deadline
        {
            tokio::time::sleep(HAND_OVER_POLL).await;
        }
    }

    /// The init landed and has bytes (ffmpeg writes it without a temp file).
    pub async fn wait_init(&self, t: usize, timeout: Duration) -> bool {
        if !self
            .wait_for(timeout, |m| m.inits.get(t).copied().unwrap_or(false))
            .await
        {
            return false;
        }
        non_empty_within(&self.file_path(t, SegmentName::Init(None)), INIT_NON_EMPTY).await
    }

    /// One listing of the run's directories; true when something changed.
    pub(super) async fn scan(&self) -> bool {
        let (dirs, ext) = (
            (0..self.tracks).map(|t| self.track_dir(t)).collect(),
            self.ext,
        );
        // One blocking hop for the whole listing, not one per batch of entries.
        let Ok((sets, inits, tmp_bytes)) =
            tokio::task::spawn_blocking(move || list_tracks(dirs, ext)).await
        else {
            return false;
        };
        let mut m = self.m.locked();
        let changed = m.sets != sets || m.inits != inits;
        if changed || m.tmp_bytes != tmp_bytes {
            m.last_progress_ms = now_ms();
        }
        m.sets = sets;
        m.inits = inits;
        m.tmp_bytes = tmp_bytes;
        changed
    }

    /// `audio`: the 1-based rendition a remux request is for.
    pub(super) fn existing_run(&self, audio: Option<usize>) -> ExistingRun {
        let exit = self.proc.exited();
        ExistingRun {
            exit_code: exit.and_then(|e| e.code),
            signal: exit.is_some_and(|e| e.code.is_none()),
            killed: self.killed(),
            output_pending: self.m.locked().pending,
            start_segment: self.start_segment,
            remux: self.remux.is_some(),
            assembler: self.remux.as_ref().map(|r| r.view.progress(audio)),
        }
    }

    /// A finished main or early run whose first segment is missing or has no samples: ffmpeg
    /// seeked past the end of the source.
    pub(super) async fn produced_nothing(&self) -> bool {
        if self.remux.is_some() || self.ext != "m4s" {
            return false;
        }
        let path = self.file_path(0, SegmentName::Segment(self.start_segment));
        match tokio::fs::read(path).await {
            Ok(b) => !has_samples(&b),
            Err(_) => true,
        }
    }

    /// Waits until the watcher saw the run end and its output was assembled.
    pub(super) async fn settled(&self) {
        self.wait_for(SETTLE_WAIT, |_| false).await;
    }
}

/// Segments, init presence and in-flight bytes of each track directory of a run.
fn list_tracks(dirs: Vec<PathBuf>, ext: &str) -> (Vec<SegmentSet>, Vec<bool>, u64) {
    let (mut sets, mut inits, mut tmp_bytes) = (vec![], vec![], 0);
    for dir in dirs {
        let mut set = SegmentSet::default();
        let mut init = false;
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.contains(".tmp") {
                tmp_bytes += e.metadata().map_or(0, |m| m.len());
            }
            let ext_ok = name.ends_with(ext) || name.ends_with(".mp4");
            match parse_segment_name(&name) {
                Some(SegmentName::Segment(n)) if ext_ok => set.insert(n),
                Some(SegmentName::Init(_)) => init = true,
                _ => {}
            }
        }
        sets.push(set);
        inits.push(init);
    }
    (sets, inits, tmp_bytes)
}

pub async fn non_empty_within(p: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if tokio::fs::metadata(p).await.is_ok_and(|m| m.len() > 0) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A run's file under the rung directory `dir`. A split layout keeps each track in `<t>/` and
/// names its init `init_<t>.mp4`.
pub(super) fn layout_path(
    dir: &Path,
    split: bool,
    t: usize,
    ext: &str,
    name: SegmentName,
) -> PathBuf {
    let dir = if split {
        dir.join(t.to_string())
    } else {
        dir.to_path_buf()
    };
    match name {
        SegmentName::Init(_) if split => dir.join(format!("init_{t}.mp4")),
        SegmentName::Init(_) => dir.join("init.mp4"),
        SegmentName::Segment(n) => dir.join(format!("seg-{n:04}.{ext}")),
    }
}
