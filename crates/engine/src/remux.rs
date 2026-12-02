//! A remux run's served segments, assembled from its GOP files and growing audio files onto the
//! grid and the served timeline (`RemuxSegmentAssembler`); the decisions are `core::mp4`'s.
//! Spec: `docs/spec/runtime.md` section 9.
use crate::lock::Locked;
use fliks_engine_core::mp4::{
    AudioGroup, Mp4Error, OpenedRun, RemuxAssemblyPlan, check_gop, convert_fragment, dv81_init,
    gop_complete, gops_of, hevc_nal_length_size, open_audio, open_run, parse_frame,
    plan_boundary_seconds, read_box_header, retime_fragments, seg_name, tail_boxes,
    ts_gop_complete,
};
use fliks_engine_core::session::RemuxProgress;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Passes a segment may fail before the error is not a passing lock.
const SEGMENT_ATTEMPTS: u32 = 3;

struct Audio {
    /// 1-based served index: `<dir>/<index>/`, from ffmpeg's `a<index - 1>.mp4`.
    index: usize,
    file: PathBuf,
    dir: PathBuf,
    offset: u64,
    group: Option<AudioGroup>,
    failures: u32,
}

pub struct Assembler {
    plan: RemuxAssemblyPlan,
    dir: PathBuf,
    gop_dir: PathBuf,
    next: usize,
    run: Option<OpenedRun>,
    /// NAL length prefix of the video samples when a P7 source is converted to profile 8.1.
    dv81_nal_len: Option<usize>,
    audio: Vec<Audio>,
    failures: u32,
    stopped: bool,
    opened_at: Option<Instant>,
    open_start: usize,
    view: Arc<RemuxView>,
}

/// An assembler and the view other tasks read without waiting for a pump pass.
#[derive(Clone)]
pub struct Remux {
    pub asm: Arc<Mutex<Assembler>>,
    pub view: Arc<RemuxView>,
}

impl Remux {
    pub fn new(plan: RemuxAssemblyPlan, dir: PathBuf, gop_dir: PathBuf) -> Self {
        let asm = Assembler::new(plan, dir, gop_dir);
        Self {
            view: asm.view.clone(),
            asm: Arc::new(Mutex::new(asm)),
        }
    }
}

/// Progress of an assembler as of the end of its last pass, plus the throttle's pause clock.
pub struct RemuxView {
    plan: RemuxAssemblyPlan,
    st: Mutex<ViewState>,
}

#[derive(Default)]
struct ViewState {
    next: usize,
    /// The first GOP's landing segment (`run.next`), once the run opened.
    run_next: Option<usize>,
    open_start: usize,
    opened_at: Option<Instant>,
    /// Segments served so far of each audio rendition, `None` before its group opened.
    served: Vec<Option<usize>>,
    paused: Duration,
    paused_since: Option<Instant>,
}

impl RemuxView {
    /// Progress of the video (`None`) or of rendition `audio` (1-based).
    pub fn progress(&self, audio: Option<usize>) -> RemuxProgress {
        let st = self.st.locked();
        let frontier = st.run_next.and_then(|run_next| match audio {
            None => Some(st.next),
            Some(i) => st
                .served
                .get(i.wrapping_sub(1))
                .map(|g| g.unwrap_or(run_next)),
        });
        let paused = st.paused + st.paused_since.map_or(Duration::ZERO, |p| p.elapsed());
        let per_second = st.opened_at.and_then(|at| {
            let secs = at.elapsed().saturating_sub(paused).as_secs_f64();
            (secs > 0.0).then(|| (st.next - st.open_start) as f64 / secs)
        });
        RemuxProgress {
            start_segment: self.plan.start_segment as u32,
            frontier: frontier.map(|f| f as u32),
            segments_per_second: per_second,
        }
    }

    /// Content seconds of segment `i` (source time less the plan's start).
    pub fn segment_content_seconds(&self, i: usize) -> f64 {
        plan_boundary_seconds(&self.plan, i) - self.plan.start
    }

    /// `(run start, frontier)` in content seconds, `None` before the run landed.
    pub fn span(&self) -> (Option<f64>, Option<f64>) {
        let st = self.st.locked();
        match st.run_next {
            Some(_) => (
                Some(self.segment_content_seconds(st.open_start)),
                Some(self.segment_content_seconds(st.next)),
            ),
            None => (None, None),
        }
    }

    /// Freezes or resumes the throughput clock with the throttle's pause.
    pub fn pause(&self, pause: bool) {
        let mut st = self.st.locked();
        match (pause, st.paused_since) {
            (true, None) => st.paused_since = Some(Instant::now()),
            (false, Some(p)) => {
                st.paused += p.elapsed();
                st.paused_since = None;
            }
            _ => {}
        }
    }
}

fn exists(p: &Path) -> bool {
    p.exists()
}

/// Writes `out` through a temp file unless it is there already: a segment another run built
/// holds the same samples on the same timeline, and may have been served.
fn write_new(out: &Path, fill: impl FnOnce(&mut File) -> Result<(), String>) -> Result<(), String> {
    if exists(out) {
        return Ok(());
    }
    let tmp = out.with_extension(format!("tmp-{}", crate::random_hex(4)));
    let res = File::create(&tmp)
        .map_err(|e| e.to_string())
        .and_then(|mut f| fill(&mut f))
        .and_then(|()| std::fs::rename(&tmp, out).map_err(|e| e.to_string()));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// A top-level box of a fragment file: `(start, size, its bytes when a moof, a moof or an mdat)`.
type TopBox = (u64, u64, Option<Vec<u8>>, bool);

fn top_boxes(f: &mut File) -> Result<Vec<TopBox>, String> {
    let end = f.metadata().map_err(|e| e.to_string())?.len();
    let mut out = vec![];
    let mut start = 0u64;
    while start < end {
        let mut head = [0u8; 16];
        f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
        let n = f.read(&mut head).map_err(|e| e.to_string())?;
        let h = read_box_header(&head[..n], 0, start as usize, end as usize)
            .ok_or_else(|| format!("malformed box at byte {start} of {end}"))?;
        let moof = if &h.kind == b"moof" {
            let mut b = vec![0u8; h.size];
            f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
            f.read_exact(&mut b).map_err(|e| e.to_string())?;
            Some(b)
        } else {
            None
        };
        out.push((start, h.size as u64, moof, &h.kind == b"mdat"));
        start += h.size as u64;
    }
    Ok(out)
}

/// The fragment `moof` + the `mdat` at `mdat` (start, size) of `src`, video samples converted to
/// profile 8.1 and streamed out; another track's `mdat` is copied as is.
fn write_converted(
    src: &mut File,
    out: &mut impl Write,
    moof: &[u8],
    (start, size): (u64, u64),
    nal_len: usize,
    video_track: u32,
) -> Result<(), String> {
    let io = |e: std::io::Error| e.to_string();
    let mut head = [0u8; 8];
    src.seek(SeekFrom::Start(start)).map_err(io)?;
    src.read_exact(&mut head).map_err(io)?;
    let header_len = if head[..4] == [0, 0, 0, 1] { 16 } else { 8 };
    src.seek(SeekFrom::Start(start + header_len as u64))
        .map_err(io)?;
    let converted = convert_fragment(
        moof,
        header_len,
        size - header_len as u64,
        nal_len,
        video_track,
        |n| {
            let mut sample = vec![0u8; n];
            src.read_exact(&mut sample)
                .map_err(|e| Mp4Error::Msg(e.to_string()))?;
            Ok(sample)
        },
    )
    .map_err(|e| e.to_string())?;
    let Some(c) = converted else {
        out.write_all(moof).map_err(io)?;
        src.seek(SeekFrom::Start(start)).map_err(io)?;
        let n = std::io::copy(&mut (&mut *src).take(size), out).map_err(io)?;
        return if n < size {
            Err(format!("fragment file ends {} bytes early", size - n))
        } else {
            Ok(())
        };
    };
    out.write_all(&c.moof).map_err(io)?;
    out.write_all(&c.mdat_header).map_err(io)?;
    c.samples
        .iter()
        .try_for_each(|s| out.write_all(s))
        .map_err(io)
}

fn read_moofs(p: &Path) -> Result<Vec<u8>, String> {
    let mut f = File::open(p).map_err(|e| e.to_string())?;
    Ok(top_boxes(&mut f)?
        .into_iter()
        .filter_map(|b| b.2)
        .flatten()
        .collect())
}

impl Assembler {
    /// `dir` receives `init.mp4`, `seg-NNNN.m4s` and `<i>/`; `gop_dir` is this run's ffmpeg output.
    pub fn new(plan: RemuxAssemblyPlan, dir: PathBuf, gop_dir: PathBuf) -> Self {
        let audio = (1..=plan.audio_renditions as usize)
            .map(|index| Audio {
                index,
                file: gop_dir.join(format!("a{}.mp4", index - 1)),
                dir: dir.join(index.to_string()),
                offset: 0,
                group: None,
                failures: 0,
            })
            .collect();
        let view = Arc::new(RemuxView {
            plan: plan.clone(),
            st: Mutex::default(),
        });
        Self {
            next: plan.start_segment,
            plan,
            dir,
            gop_dir,
            run: None,
            dv81_nal_len: None,
            audio,
            failures: 0,
            stopped: false,
            opened_at: None,
            open_start: 0,
            view,
        }
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    fn gop_path(&self, gop: usize) -> PathBuf {
        let offset = self.run.as_ref().map_or(0, |r| r.gop_offset);
        let ext = if self.plan.use_ts { "ts" } else { "m4s" };
        self.gop_dir
            .join(format!("gop-{}.{ext}", gop as i64 - offset))
    }

    fn is_complete(&self, gop: usize) -> Result<bool, String> {
        let file = self.gop_path(gop);
        if !exists(&file) {
            return Ok(false);
        }
        let video = self.run.as_ref().and_then(|r| r.video);
        if self.plan.gop_dts.is_none() || self.plan.boundaries.is_none() || video.is_none() {
            return Ok(true);
        }
        gop_complete(&self.plan, video.as_ref(), gop, &read_moofs(&file)?)
            .map_err(|e| e.to_string())
    }

    /// One pass over what ffmpeg wrote; true when a segment landed. Gives up (`stopped`) after
    /// `SEGMENT_ATTEMPTS` failures in a row.
    pub fn pump(&mut self) -> bool {
        let landed = self.pass();
        self.publish();
        landed
    }

    fn pass(&mut self) -> bool {
        if self.stopped {
            return false;
        }
        let before = (self.next, self.audio_served());
        match self.pump_video() {
            Ok(true) => {
                for i in 0..self.audio.len() {
                    if self.stopped {
                        break;
                    }
                    self.pump_audio(i);
                }
            }
            Ok(false) => {}
            Err(e) => {
                self.failures += 1;
                if self.failures < SEGMENT_ATTEMPTS {
                    tracing::warn!(
                        segment = self.next,
                        "remux segment not assembled (attempt {}): {e}",
                        self.failures
                    );
                } else {
                    tracing::error!(segment = self.next, "remux assembly stopped: {e}");
                    self.stopped = true;
                }
            }
        }
        before != (self.next, self.audio_served())
    }

    fn audio_served(&self) -> Vec<Option<usize>> {
        self.audio
            .iter()
            .map(|a| a.group.as_ref().map(|g| g.served))
            .collect()
    }

    /// MPEG-TS: GOP files concatenate into a segment. A file exists once the muxer closed it, but a
    /// stop closes the last one early, so each is checked against the grid. False until the run's
    /// first GOP is out.
    fn pump_video_ts(&mut self) -> Result<bool, String> {
        if self.opened_at.is_none() {
            if !exists(&self.gop_path(self.plan.start_number)) {
                return Ok(false);
            }
            std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
            self.open_start = self.plan.start_segment;
            self.opened_at = Some(Instant::now());
        }
        while let Some(gops) = gops_of(&self.plan, self.next) {
            if !exists(&self.gop_path(*gops.last().unwrap_or(&self.next))) {
                break;
            }
            let mut files = Vec::with_capacity(gops.len());
            for g in &gops {
                let bytes = std::fs::read(self.gop_path(*g)).map_err(|e| e.to_string())?;
                if !ts_gop_complete(&self.plan, *g, &bytes).map_err(|e| e.to_string())? {
                    return Ok(true);
                }
                files.push(bytes);
            }
            write_new(&self.dir.join(seg_name(self.next, true)), |out| {
                files
                    .iter()
                    .try_for_each(|b| out.write_all(b).map_err(|e| e.to_string()))
            })?;
            for g in &gops {
                let _ = std::fs::remove_file(self.gop_path(*g));
            }
            self.next += 1;
            self.failures = 0;
        }
        Ok(true)
    }

    /// False until the run opened.
    fn pump_video(&mut self) -> Result<bool, String> {
        if self.plan.use_ts {
            return self.pump_video_ts();
        }
        if self.run.is_none() && !self.open()? {
            return Ok(false);
        }
        while let Some(gops) = gops_of(&self.plan, self.next) {
            if !self.is_complete(*gops.last().unwrap_or(&self.next))? {
                break;
            }
            self.assemble(self.next, &gops)?;
            self.next += 1;
            self.failures = 0;
        }
        Ok(true)
    }

    /// Once the run's first GOP is out: its init is complete and where it landed is known.
    fn open(&mut self) -> Result<bool, String> {
        let first = self
            .gop_dir
            .join(format!("gop-{}.m4s", self.plan.start_number));
        if !exists(&first) {
            return Ok(false);
        }
        let init = std::fs::read(self.gop_dir.join("init.mp4")).map_err(|e| e.to_string())?;
        let mut run =
            open_run(&self.plan, &init, &read_moofs(&first)?).map_err(|e| e.to_string())?;
        if let Some(level) = self.plan.dv81_level {
            self.dv81_nal_len = Some(hevc_nal_length_size(&run.init).ok_or("no hvcC in the init")?);
            run.init = dv81_init(&run.init, level).map_err(|e| e.to_string())?;
        }
        if run.next != self.plan.start_segment || run.gop_offset != 0 {
            tracing::warn!(
                planned = self.plan.start_segment,
                from = run.next,
                "remux run landed on another GOP"
            );
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        // Validate the first retimed, converted media before exposing its DV init. A failed
        // conversion must not leave a playable-looking init with no usable first fragment.
        if self.dv81_nal_len.is_some() {
            // The grid GOP of the file `first` read: `gop_path` maps it back to that file.
            let g = usize::try_from(self.plan.start_number as i64 + run.gop_offset)
                .map_err(|e| e.to_string())?;
            self.run = Some(run);
            let checked = self.append_gop(&mut std::io::sink(), g);
            run = self.run.take().ok_or("run not open")?;
            checked?;
        }
        write_new(&self.dir.join("init.mp4"), |f| {
            f.write_all(&run.init).map_err(|e| e.to_string())
        })?;
        self.next = run.next;
        self.open_start = run.next;
        self.opened_at = Some(Instant::now());
        self.run = Some(run);
        self.failures = 0;
        Ok(true)
    }

    fn assemble(&self, segment: usize, gops: &[usize]) -> Result<(), String> {
        write_new(&self.dir.join(seg_name(segment, false)), |out| {
            gops.iter().try_for_each(|g| self.append_gop(out, *g))
        })?;
        for g in gops {
            let _ = std::fs::remove_file(self.gop_path(*g));
        }
        Ok(())
    }

    /// GOP `g` onto `out`: fragment headers retimed, media data copied through.
    fn append_gop(&self, out: &mut impl Write, g: usize) -> Result<(), String> {
        let run = self.run.as_ref().ok_or("run not open")?;
        let mut src = File::open(self.gop_path(g)).map_err(|e| e.to_string())?;
        let mut checked = false;
        let mut pending: Option<Vec<u8>> = None;
        let video_id = run.video.as_ref().map_or(0, |v| v.id);
        for (start, size, moof, is_mdat) in top_boxes(&mut src)? {
            if let (Some(nal_len), true) = (self.dv81_nal_len, is_mdat) {
                let retimed = pending.take().ok_or("an mdat without its moof")?;
                write_converted(&mut src, out, &retimed, (start, size), nal_len, video_id)?;
                continue;
            }
            let Some(moof) = moof else {
                src.seek(SeekFrom::Start(start))
                    .map_err(|e| e.to_string())?;
                let n =
                    std::io::copy(&mut (&mut src).take(size), out).map_err(|e| e.to_string())?;
                if n < size {
                    return Err(format!("fragment file ends {} bytes early", size - n));
                }
                continue;
            };
            if !checked {
                checked = check_gop(&self.plan, run.video.as_ref(), run.gop_offset, g, &moof)
                    .map_err(|e| e.to_string())?;
            }
            let retimed = retime_fragments(&moof, &run.deltas).map_err(|e| e.to_string())?;
            if self.dv81_nal_len.is_some() {
                if pending.replace(retimed).is_some() {
                    return Err(format!("GOP {g} has a moof without its mdat"));
                }
            } else {
                out.write_all(&retimed).map_err(|e| e.to_string())?;
            }
        }
        if pending.is_some() {
            return Err(format!("GOP {g} ends on a moof without its mdat"));
        }
        if !checked {
            return Err(format!("GOP {g} has no video fragment"));
        }
        Ok(())
    }

    /// ffmpeg exited: a clean run also completes its last segment, whose last GOP is only then
    /// known whole. The GOP files go either way.
    pub fn finish(&mut self, clean: bool) {
        self.pump();
        if clean && !self.stopped {
            if let Err(e) = self.assemble_tail() {
                tracing::error!(segment = self.next, "last remux segment not assembled: {e}");
            }
            for i in 0..self.audio.len() {
                if let Err(e) = self.audio_tail(i) {
                    tracing::error!(rendition = i + 1, "audio rendition tail not assembled: {e}");
                }
            }
        }
        self.publish();
        let _ = std::fs::remove_dir_all(&self.gop_dir);
    }

    /// Makes this pass's progress readable without the assembler's lock.
    fn publish(&self) {
        let mut st = self.view.st.locked();
        st.next = self.next;
        st.run_next = match &self.run {
            Some(r) => Some(r.next),
            None => self.opened_at.map(|_| self.open_start),
        };
        st.open_start = self.open_start;
        st.opened_at = self.opened_at;
        st.served = self.audio_served();
    }

    fn assemble_tail(&mut self) -> Result<(), String> {
        let Some(gops) = gops_of(&self.plan, self.next).filter(|_| self.run.is_some()) else {
            return Ok(());
        };
        let mut written: Vec<usize> = gops
            .iter()
            .copied()
            .filter(|g| exists(&self.gop_path(*g)))
            .collect();
        // A clean exit proves nothing about the last GOP: a SIGTERM still writes the trailer.
        if let Some(last) = written.last()
            && !self.is_complete(*last)?
        {
            written.pop();
        }
        if written.is_empty() {
            return Ok(());
        }
        if written.len() < gops.len() {
            tracing::warn!(
                segment = self.next,
                "last remux segment: {} of {} planned GOPs were complete",
                written.len(),
                gops.len()
            );
        }
        self.assemble(self.next, &written)?;
        self.next += 1;
        Ok(())
    }

    fn pump_audio(&mut self, i: usize) {
        match self.audio_frames(i) {
            Ok(()) => self.audio[i].failures = 0,
            Err(e) => {
                let a = &mut self.audio[i];
                a.failures += 1;
                if a.failures < SEGMENT_ATTEMPTS {
                    tracing::warn!(
                        rendition = a.index,
                        "audio segment not assembled (attempt {}): {e}",
                        a.failures
                    );
                } else {
                    tracing::error!(rendition = a.index, "audio assembly stopped: {e}");
                    self.stopped = true;
                }
            }
        }
    }

    /// The rendition's track and delta from its growing file's init, once ffmpeg wrote one.
    fn open_audio(&mut self, i: usize) -> Result<bool, String> {
        let run = self.run.as_ref().ok_or("video run not resolved yet")?;
        let a = &self.audio[i];
        let Ok(buf) = std::fs::read(&a.file) else {
            return Ok(false);
        };
        let Some(moov) = tail_boxes(&buf, 0).into_iter().find(|b| &b.kind == b"moov") else {
            return Ok(false);
        };
        let (group, init) =
            open_audio(&buf[..moov.end()], a.index, run).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&a.dir).map_err(|e| e.to_string())?;
        write_new(&a.dir.join(format!("init_{}.mp4", a.index)), |f| {
            f.write_all(&init).map_err(|e| e.to_string())
        })?;
        let a = &mut self.audio[i];
        a.offset = moov.end() as u64;
        a.group = Some(group);
        Ok(true)
    }

    fn audio_frames(&mut self, i: usize) -> Result<(), String> {
        if self.audio[i].group.is_none() && !self.open_audio(i)? {
            return Ok(());
        }
        let a = &mut self.audio[i];
        let mut f = File::open(&a.file).map_err(|e| e.to_string())?;
        f.seek(SeekFrom::Start(a.offset))
            .map_err(|e| e.to_string())?;
        let mut buf = vec![];
        f.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        let boxes = tail_boxes(&buf, 0);
        let base = a.offset;
        let group = a.group.as_mut().ok_or("audio not open")?;
        for [moof, mdat] in boxes.as_chunks::<2>().0 {
            if &moof.kind != b"moof" || &mdat.kind != b"mdat" {
                break;
            }
            let frame = parse_frame(&buf[moof.start..moof.end()], &buf[mdat.start..mdat.end()])
                .map_err(|e| e.to_string())?;
            let Some(closed) = group.push(&self.plan, frame).map_err(|e| e.to_string())? else {
                break;
            };
            for (seg, bytes) in closed {
                write_new(&a.dir.join(seg_name(seg, false)), |f| {
                    f.write_all(&bytes).map_err(|e| e.to_string())
                })?;
            }
            a.offset = base + mdat.end() as u64;
        }
        Ok(())
    }

    fn audio_tail(&mut self, i: usize) -> Result<(), String> {
        if self.audio[i].group.is_none() {
            return Ok(());
        }
        self.audio_frames(i)?;
        let a = &mut self.audio[i];
        let Some(group) = a.group.as_mut() else {
            return Ok(());
        };
        if let Some((seg, bytes)) = group.flush().map_err(|e| e.to_string())? {
            write_new(&a.dir.join(seg_name(seg, false)), |f| {
                f.write_all(&bytes).map_err(|e| e.to_string())
            })?;
        }
        Ok(())
    }

    pub fn view(&self) -> &Arc<RemuxView> {
        &self.view
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fliks_engine_core::mp4::{boxes, find_box, make_box, read_tfdt, trun_samples};
    use std::process::Command;

    fn mb(kind: &[u8; 4], kids: &[&[u8]]) -> Vec<u8> {
        make_box(kind, kids).unwrap()
    }

    /// A slice and an enhancement layer NAL, 4-byte lengths.
    const SLICE_AND_EL: [u8; 15] = [0, 0, 0, 4, 0x26, 1, 0xaf, 0, 0, 0, 0, 3, 0x7e, 1, 9];

    /// An init of an HEVC track 1 (4-byte NAL lengths, 1000 Hz) and an audio track 2 (48 kHz).
    fn hevc_init() -> Vec<u8> {
        let trak = |id: u32, timescale: u32, handler: &[u8; 4], entry: &[u8]| {
            let mut tkhd = vec![0u8; 84];
            tkhd[12..16].copy_from_slice(&id.to_be_bytes());
            let mut mdhd = vec![0u8; 24];
            mdhd[12..16].copy_from_slice(&timescale.to_be_bytes());
            let mut hdlr = vec![0u8; 25];
            hdlr[8..12].copy_from_slice(handler);
            let stsd = mb(b"stsd", &[&[0, 0, 0, 0, 0, 0, 0, 1], entry]);
            let minf = mb(b"minf", &[&mb(b"stbl", &[&stsd])]);
            let mdia = mb(
                b"mdia",
                &[&mb(b"mdhd", &[&mdhd]), &mb(b"hdlr", &[&hdlr]), &minf],
            );
            mb(b"trak", &[&mb(b"tkhd", &[&tkhd]), &mdia])
        };
        let mut hvcc = vec![0u8; 23];
        hvcc[21] = 3;
        let hvc1 = mb(b"hvc1", &[&[0u8; 78], &mb(b"hvcC", &[&hvcc])]);
        let mut mvhd = vec![0u8; 100];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mb(
            b"moov",
            &[
                &mb(b"mvhd", &[&mvhd]),
                &trak(1, 1000, b"vide", &hvc1),
                &trak(2, 48_000, b"soun", &mb(b"mp4a", &[&[0u8; 28]])),
            ],
        )
    }

    /// A GOP file as ffmpeg muxes it: one moof of a video and an audio traf at `ms`, one mdat.
    fn gop_file(ms: i64, video: &[u8]) -> Vec<u8> {
        let audio = [0x21u8, 1, 2, 3];
        let build = |at: u32| {
            let traf = |id: u32, tfdt: i64, offset: u32, size: usize| {
                let mut trun = vec![0, 0, 2, 1];
                trun.extend(1u32.to_be_bytes());
                trun.extend(offset.to_be_bytes());
                trun.extend((size as u32).to_be_bytes());
                mb(
                    b"traf",
                    &[
                        &mb(b"tfhd", &[&[0, 2, 0, 0], &id.to_be_bytes()]),
                        &mb(b"tfdt", &[&[1, 0, 0, 0], &tfdt.to_be_bytes()]),
                        &mb(b"trun", &[&trun]),
                    ],
                )
            };
            let video_traf = traf(1, ms, at, video.len());
            let audio_traf = traf(2, ms * 48, at + video.len() as u32, audio.len());
            mb(
                b"moof",
                &[&mb(b"mfhd", &[&[0; 8]]), &video_traf, &audio_traf],
            )
        };
        let moof = build(build(0).len() as u32 + 8);
        [moof, mb(b"mdat", &[video, &audio])].concat()
    }

    /// A grid of keyframes each second; the run seeks to GOP 1 and ffmpeg writes the GOP it
    /// landed on as gop-1.m4s, the only GOP file there.
    fn dv_run(landed: i64, video: &[u8]) -> (Assembler, PathBuf) {
        let root = std::env::temp_dir().join(format!("remux-dv-open-{}", crate::random_hex(8)));
        let gops = root.join("gops");
        std::fs::create_dir_all(&gops).unwrap();
        std::fs::write(gops.join("init.mp4"), hevc_init()).unwrap();
        std::fs::write(gops.join("gop-1.m4s"), gop_file((landed - 1) * 1000, video)).unwrap();
        let grid = vec![0.0, 1.0, 2.0, 3.0];
        let plan = RemuxAssemblyPlan {
            start_segment: 1,
            start_number: 1,
            seek_seconds: 1.0,
            first_gop: Some(vec![0, 1, 2, 3, 4]),
            gop_pts: Some(grid.clone()),
            gop_dts: Some(grid),
            start: 0.0,
            first_decode: Some(0.0),
            boundaries: Some(vec![0.0, 1.0, 2.0, 3.0, 4.0]),
            segment_duration: 1.0,
            audio_renditions: 0,
            use_ts: false,
            dv81_level: Some(1),
        };
        (Assembler::new(plan, root.join("served"), gops), root)
    }

    #[test]
    fn a_dv_run_opens_on_the_gop_it_landed_on() {
        for landed in [0, 1, 2] {
            let (mut a, root) = dv_run(landed, &SLICE_AND_EL);
            assert_eq!(a.open(), Ok(true), "landed on GOP {landed}");
            assert_eq!(a.run.as_ref().unwrap().gop_offset, landed - 1);
            let init = std::fs::read(root.join("served/init.mp4")).unwrap();
            assert!(init.windows(4).any(|w| w == b"dvvC"));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn a_dv_run_whose_first_gop_does_not_convert_publishes_no_init() {
        // Well-formed boxes, but the video sample's NAL runs past it.
        let (mut a, root) = dv_run(1, &[0, 0, 0, 100, 0x26, 1, 0xaf, 0]);
        let e = a.open().unwrap_err();
        assert!(e.contains("truncated NAL"), "{e}");
        assert!(!root.join("served/init.mp4").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires FFmpeg with libx265 and AAC; set FFMPEG_PATH"]
    fn ffmpeg_multiplexed_initial_and_seeked_fragments_keep_audio_and_timestamps() {
        let ffmpeg = std::env::var("FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".into());
        let dir = std::env::temp_dir().join(format!("remux-dv81-{}", crate::random_hex(8)));
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let result = Command::new(&ffmpeg)
                .args(["-hide_banner", "-loglevel", "error", "-y"])
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        };
        run(&[
            "-f",
            "lavfi",
            "-i",
            "color=size=64x64:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "3",
            "-c:v",
            "libx265",
            "-x265-params",
            "pools=1:frame-threads=1:keyint=24:min-keyint=24:scenecut=0",
            "-c:a",
            "aac",
            "source.mkv",
        ]);
        for seek in ["0", "1"] {
            run(&[
                "-ss",
                seek,
                "-i",
                "source.mkv",
                "-map",
                "0:v:0",
                "-map",
                "0:a:0",
                "-c",
                "copy",
                "-movflags",
                "+empty_moov+default_base_moof+frag_keyframe",
                "fragment.mp4",
            ]);
            let mut src = File::open(dir.join("fragment.mp4")).unwrap();
            let mut out = File::create(dir.join("converted.mp4")).unwrap();
            let mut pending = None;
            let mut count = 0;
            for (start, size, moof, is_mdat) in top_boxes(&mut src).unwrap() {
                if let Some(moof) = moof {
                    pending =
                        Some(retime_fragments(&moof, &vec![(1, 24_000), (2, 48_000)]).unwrap());
                } else if is_mdat {
                    let moof = pending.take().unwrap();
                    let before = samples_by_track(&mut src, start, &moof);
                    let at = out.stream_position().unwrap();
                    write_converted(&mut src, &mut out, &moof, (start, size), 4, 1).unwrap();
                    out.flush().unwrap();
                    let mut converted = File::open(dir.join("converted.mp4")).unwrap();
                    converted.seek(SeekFrom::Start(at)).unwrap();
                    let mut bytes = vec![0; (out.stream_position().unwrap() - at) as usize];
                    converted.read_exact(&mut bytes).unwrap();
                    let m = boxes(&bytes, 0, bytes.len()).next().unwrap();
                    let rewritten = &bytes[..m.end()];
                    let after = samples_by_track(&mut converted, at + m.size as u64, rewritten);
                    assert_eq!(before, after, "seek={seek}, fragment={count}");
                    assert_eq!(before.len(), 2, "must exercise muxed audio/video");
                    count += 1;
                } else {
                    src.seek(SeekFrom::Start(start)).unwrap();
                    std::io::copy(&mut (&mut src).take(size), &mut out).unwrap();
                }
            }
            assert!(count > 0);
            drop(out);
            run(&[
                "-i",
                "converted.mp4",
                "-map",
                "0:v:0",
                "-map",
                "0:a:0",
                "-f",
                "null",
                "-",
            ]);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires a licensed P7 MEL source with audio and a keyframe between 1 s and 11 s, \
                FFMPEG_PATH and REMUX_MEL_SOURCE"]
    fn mel_source_through_assembler_initial_seek_and_publication() {
        use fliks_engine_core::mp4::{RemuxRunStart, remux_assembly_plan};
        let source = std::env::var("REMUX_MEL_SOURCE").expect("REMUX_MEL_SOURCE");
        let ffmpeg = std::env::var("FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".into());
        let root = std::env::var_os("REMUX_TEST_OUTPUT")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::temp_dir().join(format!("mel-remux-{}", crate::random_hex(8)))
            });
        // The seek lands on the last keyframe before 11 s, mid-stream, as a seeked session does.
        for start in [0, 11] {
            let dir = root.join(start.to_string());
            let gops = dir.join("gops");
            let served = dir.join("served");
            std::fs::create_dir_all(&gops).unwrap();
            let result = Command::new(&ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-ss",
                    &start.to_string(),
                    "-i",
                    &source,
                    "-map",
                    "0:v:0",
                    "-map",
                    "0:a:0",
                    "-c",
                    "copy",
                    "-movflags",
                    "+cmaf",
                    "-avoid_negative_ts",
                    "disabled",
                    "-hls_segment_options",
                    "movflags=+frag_discont:strict=unofficial",
                    "-f",
                    "hls",
                    "-hls_time",
                    "1",
                    "-hls_list_size",
                    "0",
                    "-start_number",
                    &start.to_string(),
                    "-hls_segment_type",
                    "fmp4",
                    "-hls_fmp4_init_filename",
                    "init.mp4",
                    "-hls_flags",
                    "independent_segments+temp_file",
                    "-hls_segment_filename",
                    "gop-%d.m4s",
                    "index.m3u8",
                ])
                .current_dir(&gops)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            let mut plan = remux_assembly_plan(
                None,
                start,
                &RemuxRunStart {
                    start_number: start,
                    seek_seconds: Some(start as f64),
                    audio_start_seconds: start as f64,
                },
                0.0,
                Some(1.0),
                Some(0),
            );
            plan.dv81_level = Some(1);
            let first = gops.join(format!("gop-{start}.m4s"));
            let original = std::fs::read(&first).unwrap();
            std::fs::write(&first, &original[..original.len() - 1]).unwrap();
            let mut bad = Assembler::new(plan.clone(), served.clone(), gops.clone());
            assert!(bad.open().is_err());
            assert!(
                !served.join("init.mp4").exists(),
                "invalid first media published an init"
            );
            std::fs::write(&first, original).unwrap();
            let mut assembler = Assembler::new(plan, served.clone(), gops.clone());
            assert!(assembler.open().unwrap());
            let deltas = assembler.run.as_ref().unwrap().deltas.clone();
            let mut inputs: Vec<_> = std::fs::read_dir(&gops)
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.extension().is_some_and(|e| e == "m4s"))
                .collect();
            inputs.sort();
            let expected: Vec<_> = inputs.iter().map(|p| fragment_tracks(p, &deltas)).collect();
            let first_video = expected[0].iter().find(|t| t.0 == 1).map(|t| t.1);
            assert_eq!(
                first_video.is_some_and(|t| t > 0),
                start > 0,
                "the seeked run must start on a later keyframe"
            );
            assembler.finish(true);
            let mut segments: Vec<_> = std::fs::read_dir(&served)
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.extension().is_some_and(|e| e == "m4s"))
                .collect();
            segments.sort();
            assert_eq!(segments.len(), inputs.len());
            let mut playable = std::fs::read(served.join("init.mp4")).unwrap();
            for (p, before) in segments.iter().zip(expected) {
                let after = fragment_tracks(p, &vec![]);
                assert_eq!(before.len(), after.len());
                for ((id, time, samples), (out_id, out_time, out_samples)) in
                    before.into_iter().zip(after)
                {
                    assert_eq!((id, time), (out_id, out_time));
                    if id == 1 {
                        assert_eq!(
                            samples.iter().map(|s| base_layer(s)).collect::<Vec<_>>(),
                            out_samples
                                .iter()
                                .map(|s| base_layer(s))
                                .collect::<Vec<_>>()
                        );
                    } else {
                        assert_eq!(samples, out_samples);
                    }
                }
                playable.extend(std::fs::read(p).unwrap());
            }
            std::fs::write(dir.join("playable.mp4"), playable).unwrap();
            let decoded = Command::new(&ffmpeg)
                .args(["-v", "error", "-xerror", "-i"])
                .arg(dir.join("playable.mp4"))
                .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"])
                .output()
                .unwrap();
            assert!(
                decoded.status.success(),
                "{}",
                String::from_utf8_lossy(&decoded.stderr)
            );
        }
        if std::env::var_os("REMUX_TEST_OUTPUT").is_none() {
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    fn fragment_tracks(
        path: &Path,
        deltas: &fliks_engine_core::mp4::IdMap<i128>,
    ) -> Vec<(u32, i128, Vec<Vec<u8>>)> {
        let mut src = File::open(path).unwrap();
        let mut pending = None;
        let mut tracks = Vec::new();
        for (start, _, moof, is_mdat) in top_boxes(&mut src).unwrap() {
            if let Some(moof) = moof {
                pending = Some(if deltas.is_empty() {
                    moof
                } else {
                    retime_fragments(&moof, deltas).unwrap()
                });
            } else if is_mdat {
                tracks.extend(samples_by_track(&mut src, start, &pending.take().unwrap()));
            }
        }
        tracks
    }

    fn base_layer(sample: &[u8]) -> Vec<u8> {
        let mut base = Vec::new();
        let mut at = 0;
        while at < sample.len() {
            let len = u32::from_be_bytes(sample[at..at + 4].try_into().unwrap()) as usize;
            let kind = (sample[at + 4] >> 1) & 63;
            if !matches!(kind, 62 | 63) {
                base.extend_from_slice(&sample[at..at + 4 + len]);
            }
            at += 4 + len;
        }
        base
    }

    fn samples_by_track(src: &mut File, mdat: u64, moof: &[u8]) -> Vec<(u32, i128, Vec<Vec<u8>>)> {
        let mut out = Vec::new();
        for traf in boxes(moof, 8, moof.len()).filter(|b| &b.kind == b"traf") {
            let tfhd = find_box(moof, traf.payload_start, traf.end(), b"tfhd").unwrap();
            let id = u32::from_be_bytes(
                moof[tfhd.payload_start + 4..tfhd.payload_start + 8]
                    .try_into()
                    .unwrap(),
            );
            let trun = find_box(moof, traf.payload_start, traf.end(), b"trun").unwrap();
            let offset = u32::from_be_bytes(
                moof[trun.payload_start + 8..trun.payload_start + 12]
                    .try_into()
                    .unwrap(),
            );
            src.seek(SeekFrom::Start(mdat - moof.len() as u64 + offset as u64))
                .unwrap();
            let mut payload = Vec::new();
            for sample in trun_samples(moof, &traf, 0).unwrap() {
                let mut bytes = vec![0; sample.size as usize];
                src.read_exact(&mut bytes).unwrap();
                payload.push(bytes);
            }
            out.push((id, read_tfdt(moof, &traf).unwrap().unwrap().value, payload));
        }
        out
    }
}
