//! Media probing, ffprobe/mkvmerge/cropdetect output to `MediaInfo` (`docs/spec/probe.md`).
//! The tools run behind [`Tools`]: processes in the engine, recorded output in the tests.
pub mod args;
mod build;
pub mod crop;
mod ffjson;
mod lang;
mod mkv;
pub mod moviehash;
mod statistics;
mod tags;
pub use tags::{leading_float, performer, r128_to_rg, split_multi};

pub(crate) use build::pix_fmt_depth;
pub use build::{apply_late_audio, build, first_frame_stream, measure_fps, parse_main};
pub use ffjson::Frame;
pub(crate) use lang::converts_to_ass;
pub use lang::iso639_1;
pub(crate) use mkv::is_matroska;
pub use moviehash::moviehash;

#[cfg(test)]
mod tests;

use crate::api::{CropInfo, HostCaps, MediaInfo};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

/// A failed tool run.
#[derive(Debug, Default, Clone)]
pub struct ToolError {
    /// Spawn error, timeout or `Command failed: ...`.
    pub message: String,
    pub stderr: String,
    pub stdout: String,
    /// The binary does not exist.
    pub missing: bool,
    /// The run itself failed (timeout, spawn, signal): says nothing about the file.
    pub transient: bool,
}

/// Runs the tools on one file; `args` are the full argument lists of [`args`].
pub trait Tools: Sync {
    /// Whole stdout and stderr of a successful ffprobe run.
    fn ffprobe(
        &self,
        args: Vec<String>,
        timeout_ms: u64,
    ) -> impl Future<Output = Result<(String, String), ToolError>> + Send;
    /// ffprobe line by line; the run ends as soon as `on_line` returns false.
    fn ffprobe_lines(
        &self,
        args: Vec<String>,
        timeout_ms: u64,
        on_line: &mut (dyn FnMut(&str) -> bool + Send),
    ) -> impl Future<Output = Result<(), ToolError>> + Send;
    /// Stdout of `mkvmerge -J`; an error keeps the stdout it printed.
    fn mkvmerge(&self, args: Vec<String>)
    -> impl Future<Output = Result<String, ToolError>> + Send;
    /// ffmpeg runs, up to the host's slot budget at a time; Ok is the stderr log.
    fn ffmpeg_samples(
        &self,
        args: Vec<Vec<String>>,
    ) -> impl Future<Output = Vec<Result<String, ToolError>>> + Send;
    fn file_size(&self) -> impl Future<Output = Option<u64>> + Send;
}

#[derive(Debug, Clone, Default)]
pub struct ProbeOpts {
    pub crop: bool,
    pub mkv_tags: bool,
    /// The host the crop samples decode on (`args::crop_hw_decode`); the default is CPU-only.
    pub host: HostCaps,
    pub render_node: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// False when ffprobe could not tell; `info` is then the error blob.
    pub ok: bool,
    pub info: MediaInfo,
    pub error: Option<String>,
    /// The failure is the read's, not the file's: a retry may succeed.
    pub transient: bool,
    /// Decoder of the crop samples: the `-hwaccel` name, or `sw`. `None` when no crop ran.
    pub crop_decode: Option<String>,
    /// The crop samples were meant for the GPU, which refused the first one.
    pub crop_hw_refused: bool,
}

fn failed(message: String, transient: bool) -> Outcome {
    Outcome {
        transient,
        ok: false,
        info: build::failure(&message),
        error: Some(message),
        crop_decode: None,
        crop_hw_refused: false,
    }
}

/// Frames read for the first-frame facts: the HDR10 metadata and the first timestamp.
const SAMPLED_FRAMES: usize = 1;

/// The complete elements of `frames` in an `-of json` frame dump read so far.
pub fn frames_of(json: &str) -> Vec<Frame> {
    let mut frames = vec![];
    let Some(key) = json.find("\"frames\"") else {
        return frames;
    };
    let mut from = key + 1;
    while let Some(open) = json[from..].find('{') {
        let start = from + open;
        let (mut depth, mut quoted, mut skip) = (0, false, false);
        let mut end = None;
        for (i, c) in json[start..].char_indices() {
            if skip {
                skip = false;
            } else if quoted {
                match c {
                    '\\' => skip = true,
                    '"' => quoted = false,
                    _ => {}
                }
            } else {
                match c {
                    '"' => quoted = true,
                    '{' | '[' => depth += 1,
                    '}' | ']' => {
                        depth -= 1;
                        if depth == 0 {
                            end = Some(start + i + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        let Some(end) = end else { break };
        match serde_json::from_str(&json[start..end]) {
            Ok(f) => frames.push(f),
            Err(_) => break,
        }
        from = end;
    }
    frames
}

#[derive(Default)]
struct FirstFrame {
    buf: String,
    frames: Vec<Frame>,
}

impl FirstFrame {
    /// False once the sampled frames are complete.
    fn push(&mut self, line: &str) -> bool {
        if line.is_empty() {
            return true;
        }
        self.buf.push_str(line);
        self.buf.push('\n');
        self.frames = frames_of(&self.buf);
        self.frames.len() < SAMPLED_FRAMES
    }
}

struct FirstPackets {
    wanted: BTreeSet<u32>,
    firsts: BTreeMap<u32, f64>,
    origin: Option<f64>,
}

impl FirstPackets {
    /// False once every wanted stream showed, or the read is `LATE_AUDIO_SEARCH_SECONDS` in.
    fn push(&mut self, line: &str) -> bool {
        if line.is_empty() {
            return true;
        }
        let mut cols = line.split(',');
        let (index, time) = (cols.next().unwrap_or(""), cols.next());
        let Some(pts) = time.and_then(crate::jsnum::parse_float) else {
            return true;
        };
        let origin = *self.origin.get_or_insert(pts);
        if let Some(stream) = crate::jsnum::number(index).map(|n| n as u32)
            && self.wanted.contains(&stream)
        {
            self.firsts.entry(stream).or_insert(pts);
        }
        self.firsts.len() < self.wanted.len() && pts - origin <= build::LATE_AUDIO_SEARCH_SECONDS
    }
}

fn message(e: &ToolError) -> String {
    let stderr = e.stderr.trim();
    if stderr.is_empty() {
        e.message.clone()
    } else {
        stderr.to_string()
    }
}

/// Whether a tool's stderr shows a read that may work later; a refused or missing file will not.
fn read_failed(stderr: &str) -> bool {
    let t = stderr.to_ascii_lowercase();
    [
        "input/output error",
        "stale file handle",
        "resource temporarily unavailable",
        "connection timed out",
        "host is down",
        "transport endpoint is not connected",
    ]
    .iter()
    .any(|p| t.contains(p))
}

/// `detectMediaFileInfo` (+ `detectCrop`): never throws; a tool that cannot tell is `ok: false`.
pub async fn probe<T: Tools>(t: &T, path: &str, opts: &ProbeOpts) -> Outcome {
    let (stdout, log) = match t.ffprobe(args::main(path), args::MAIN_TIMEOUT_MS).await {
        Ok(o) => o,
        Err(e) => return failed(message(&e), e.transient || read_failed(&e.stderr)),
    };
    let main = match parse_main(&stdout) {
        Ok(m) => m,
        Err(e) => return failed(e, false),
    };
    let mut x = build::Extras {
        duration_estimated: log.contains(args::DURATION_ESTIMATED_WARNING),
        ..build::Extras::default()
    };
    if let Some((stream, from)) = build::fps_plan(&main)
        && let Ok((out, _)) = t
            .ffprobe(args::fps(path, stream, from), args::FPS_TIMEOUT_MS)
            .await
    {
        x.measured_fps = measure_fps(&out);
    }
    if let Some(stream) = first_frame_stream(&main) {
        let mut ff = FirstFrame::default();
        let _ = t
            .ffprobe_lines(
                args::first_frame(path, stream),
                args::FIRST_FRAME_TIMEOUT_MS,
                &mut |l| ff.push(l),
            )
            .await;
        x.frames = ff.frames;
        if let Some(seconds) = build::dv_sample_seconds(&main)
            && let Ok((out, _)) = t
                .ffprobe(
                    args::dv_frames(path, stream, &seconds),
                    args::DV_FRAMES_TIMEOUT_MS,
                )
                .await
        {
            x.dv_frames = frames_of(&out);
        }
    }
    let wanted: BTreeSet<u32> = build::audio_indices(&main).into_iter().collect();
    if !wanted.is_empty() {
        let mut fp = FirstPackets {
            wanted,
            firsts: BTreeMap::new(),
            origin: None,
        };
        let _ = t
            .ffprobe_lines(
                args::audio_packets(path),
                args::AUDIO_PACKETS_TIMEOUT_MS,
                &mut |l| fp.push(l),
            )
            .await;
        x.audio_firsts = fp.firsts;
    }

    let built = build::build(&main, &x);
    let mut info = built.info;
    if mkv::is_matroska(main.format.format_name.as_deref()) {
        mark_missing_statistics(&mut info);
    }
    if let Some(late) = built.late_audio
        && let Some(size) = t.file_size().await
        && let Ok((out, _)) = t
            .ffprobe(
                args::late_audio(path, late.reach_seconds, size),
                args::LATE_AUDIO_TIMEOUT_MS,
            )
            .await
    {
        apply_late_audio(&mut info, &out);
    }
    if opts.mkv_tags && mkv::is_matroska(main.format.format_name.as_deref()) {
        match t.mkvmerge(args::mkvmerge(path)).await {
            Ok(out) => {
                mkv::apply(&mut info, &out);
            }
            // mkvmerge exits 1 on warnings but still prints the full JSON.
            Err(e) if !e.missing && !e.stdout.is_empty() => {
                mkv::apply(&mut info, &e.stdout);
            }
            Err(_) => {}
        }
    }
    let (mut crop_decode, mut crop_hw_refused) = (None, false);
    if opts.crop
        && let Some(v) = info.video.first()
    {
        let (duration, w, h) = (info.duration_seconds, v.width, v.height);
        let hw = args::crop_hw_decode(&opts.host, &opts.render_node, v);
        let (crop, stable, decode) = detect_crop(t, path, duration, w, h, hw.as_deref()).await;
        crop_hw_refused = hw.is_some() && decode == "sw";
        crop_decode = Some(decode);
        if let Some(v) = info.video.first_mut() {
            v.crop = crop;
            v.crop_stable = Some(stable);
        }
    }
    Outcome {
        transient: false,
        ok: true,
        error: None,
        info,
        crop_decode,
        crop_hw_refused,
    }
}

/// In Matroska the tags are always computed: a stream without a coherent set reports `false`.
fn mark_missing_statistics(info: &mut crate::api::MediaInfo) {
    let flags = info
        .video
        .iter_mut()
        .map(|s| &mut s.has_statistics_tags)
        .chain(info.audio.iter_mut().map(|s| &mut s.has_statistics_tags))
        .chain(
            info.subtitles
                .iter_mut()
                .map(|s| &mut s.has_statistics_tags),
        );
    for f in flags {
        f.get_or_insert(false);
    }
}

/// `detectCrop`: samples spread over the file, loosest box wins; the first decides GPU or
/// software decode for all (same nv12 pixels). Also returns whether the samples agree and the
/// decoder used.
async fn detect_crop<T: Tools>(
    t: &T,
    path: &str,
    duration: Option<f64>,
    width: Option<u32>,
    height: Option<u32>,
    hw: Option<&[String]>,
) -> (Option<CropInfo>, bool, String) {
    let ss = crop::timestamps(duration);
    let run = |hw: Option<&[String]>, ss: &[u32]| {
        t.ffmpeg_samples(ss.iter().map(|s| args::crop_sample(path, *s, hw)).collect())
    };
    let mut hw = hw;
    let mut first = run(hw, &ss[..1]).await.pop();
    if first.as_ref().is_none_or(Result::is_err) {
        // A refused first sample is retried once, in software.
        hw = None;
        first = run(None, &ss[..1]).await.pop();
    }
    let rest = run(hw, &ss[1..]).await;
    let samples: Vec<_> = first
        .into_iter()
        .chain(rest)
        .map(|r| r.ok().and_then(|log| crop::parse_sample(&log)))
        .collect();
    let name = hw.map_or("sw", |h| h.get(1).map_or("sw", String::as_str));
    (
        crop::aggregate(&samples, width, height),
        crop::stable(&samples),
        name.into(),
    )
}

#[cfg(test)]
mod transient_tests {
    use super::read_failed;

    #[test]
    fn a_failed_read_is_not_a_verdict_on_the_file() {
        assert!(read_failed("a.mkv: Input/output error"));
        assert!(read_failed("a.mkv: Stale file handle"));
        for lasting in [
            "Invalid data found when processing input",
            "Permission denied",
            "No such file or directory",
        ] {
            assert!(!read_failed(&format!("a.mkv: {lasting}")));
        }
    }
}

#[cfg(test)]
mod frames_tests {
    use super::frames_of;

    #[test]
    fn only_complete_frames_of_a_partial_dump_are_returned() {
        let dump =
            r#"{"frames": [{"pts": 1, "side_data_list": [{"a": "}"}]}, {"pts": 2}, {"pts": 3"#;
        let pts: Vec<_> = frames_of(dump).iter().map(|f| f.pts).collect();
        assert_eq!(pts.len(), 2);
        assert!(frames_of("{").is_empty());
    }
}
