//! The checks an output must pass against its source: probe facts, packet counts and SSIM.
use std::collections::BTreeMap;

use super::{audio_out, container_of, dynamic_hdr, norm, plan_of, source_container, subtitles_out};
use crate::api::{MediaInfo, OptimizeContainer, OptimizePlan, VideoStreamInfo};
use crate::decide::timeline::parse_source_fps;

/// Longest gap between two keyframes of an output the engine's HLS remux can still cut.
const MAX_KEYFRAME_GAP_SECONDS: f64 = 6.0;
const DURATION_TOLERANCE_SECONDS: f64 = 1.0;
const FALLBACK_FRAME_SECONDS: f64 = 0.05;

/// Video packets of a stream: count and payload bytes, from `ffprobe -show_entries packet=size
/// -of csv=p=0` lines.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PacketStats {
    pub count: u64,
    pub bytes: f64,
}

impl PacketStats {
    pub fn add_line(&mut self, line: &str) {
        if let Ok(n) = line.trim().trim_end_matches(',').parse::<f64>() {
            self.count += 1;
            self.bytes += n;
        }
    }

    /// A `pts_time,dts_time,size` line of [`window_packet_args`], counted when its pts falls in
    /// one of `windows`, `[from, to)` each. A line
    /// whose dts does not pass `last_dts` is a packet an earlier interval already listed.
    pub fn add_window_line(&mut self, line: &str, windows: &[(f64, f64)], last_dts: &mut f64) {
        let f: Vec<Option<f64>> = line.trim().split(',').map(|v| v.parse().ok()).collect();
        let [pts, dts, Some(n), ..] = f[..] else {
            return;
        };
        if let Some(d) = dts {
            if d <= *last_dts {
                return;
            }
            *last_dts = d;
        }
        if pts.is_some_and(|t| windows.iter().any(|(from, to)| (*from..*to).contains(&t))) {
            self.count += 1;
            self.bytes += n;
        }
    }

    pub fn add(&mut self, other: PacketStats) {
        self.count += other.count;
        self.bytes += other.bytes;
    }

    /// Mean packet size, 0 without packets.
    pub fn mean(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.bytes / self.count as f64
        }
    }
}

/// Packets of every stream of a file: the video's count and bytes, and each track's end.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FilePackets {
    streams: BTreeMap<u32, (PacketStats, Option<f64>)>,
    kinds: BTreeMap<u32, String>,
}

impl FilePackets {
    /// A `packet|stream_index=..|pts_time=..|duration_time=..|size=..` or `stream|index=..|
    /// codec_type=..` line of [`track_packet_args`].
    pub fn add_line(&mut self, line: &str) {
        let mut kind = "";
        let mut f: BTreeMap<&str, &str> = BTreeMap::new();
        for (i, part) in line.trim().split('|').enumerate() {
            match (i, part.split_once('=')) {
                (0, _) => kind = part,
                (_, Some((k, v))) => {
                    f.insert(k, v);
                }
                _ => {}
            }
        }
        let num = |k: &str| f.get(k).and_then(|v| v.parse::<f64>().ok());
        match kind {
            "packet" => {
                let (Some(i), Some(size)) = (num("stream_index"), num("size")) else {
                    return;
                };
                let (stats, end) = self.streams.entry(i as u32).or_default();
                stats.count += 1;
                stats.bytes += size;
                if let Some(pts) = num("pts_time") {
                    let e = pts + num("duration_time").unwrap_or(0.0);
                    *end = Some(end.map_or(e, |m: f64| m.max(e)));
                }
            }
            "stream" => {
                if let (Some(i), Some(t)) = (num("index"), f.get("codec_type")) {
                    self.kinds.insert(i as u32, (*t).to_string());
                }
            }
            _ => {}
        }
    }

    /// The first video stream's packets, like `-select_streams v:0`.
    pub fn video(&self) -> PacketStats {
        self.kinds
            .iter()
            .find(|(_, k)| *k == "video")
            .and_then(|(i, _)| self.streams.get(i))
            .map_or_else(PacketStats::default, |(s, _)| *s)
    }

    /// Where a stream's last packet ends, `None` without a timed packet.
    pub fn end(&self, index: u32) -> Option<f64> {
        self.streams.get(&index)?.1
    }
}

/// One pass over every packet of a file, for [`FilePackets::add_line`]; the stream kinds come
/// after the packets.
pub fn track_packet_args(file: &str) -> Vec<String> {
    crate::strs(&[
        "-v",
        "error",
        "-show_entries",
        "packet=stream_index,pts_time,duration_time,size:stream=index,codec_type",
        "-of",
        "compact",
        file,
    ])
}

pub fn packet_args(file: &str) -> Vec<String> {
    crate::strs(&[
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "packet=size",
        "-of",
        "csv=p=0",
        file,
    ])
}

/// The video packets around each of `windows` (`[from, to)`, absolute pts, in order), for
/// [`PacketStats::add_window_line`]: a copy of a window would start at the keyframe before `from`
/// and count a whole extra GOP.
pub fn window_packet_args(file: &str, windows: &[(f64, f64)]) -> Vec<String> {
    let interval = windows
        .iter()
        .map(|(from, to)| format!("{from:.3}%{to:.3}"))
        .collect::<Vec<_>>()
        .join(",");
    crate::strs(&[
        "-v",
        "error",
        crate::GENPTS[0],
        crate::GENPTS[1],
        "-select_streams",
        "v:0",
        "-read_intervals",
        &interval,
        "-show_entries",
        "packet=pts_time,dts_time,size",
        "-of",
        "csv=p=0",
        file,
    ])
}

/// A full software decode that stops at the first error: only for an output.
pub fn decode_args(file: &str, xerror: bool) -> Vec<String> {
    let mut a = crate::strs(&[
        "-hide_banner",
        "-v",
        "error",
        "-nostats",
        "-progress",
        "pipe:1",
    ]);
    if xerror {
        a.push("-xerror".into());
    }
    a.extend(crate::strs(&[
        "-i", file, "-map", "0:v:0", "-map", "0:a?", "-f", "null", "-",
    ]));
    a
}

/// Mean SSIM of one window of the source against the output, the source scaled to the output.
/// Frames pair by nearest time: Matroska rounds times to the millisecond, MP4 does not.
pub fn ssim_args(src: &str, out: &str, start: f64, len: f64, w: u32, h: u32) -> Vec<String> {
    let (s, l) = (format!("{start:.3}"), format!("{len:.3}"));
    let g = format!(
        "[0:v:0]scale={w}:{h}:flags=bicubic,format=yuv420p[a];[1:v:0]format=yuv420p[b];[a][b]ssim=ts_sync_mode=nearest"
    );
    crate::strs(&[
        "-hide_banner",
        "-nostats",
        "-ss",
        &s,
        "-t",
        &l,
        "-i",
        src,
        "-ss",
        &s,
        "-t",
        &l,
        "-i",
        out,
        "-an",
        "-sn",
        "-filter_complex",
        &g,
        "-f",
        "null",
        "-",
    ])
}

/// `All:0.97` of ffmpeg's final `SSIM Y:... All:...` line.
pub fn parse_ssim(lines: &[String]) -> Option<f64> {
    let l = lines
        .iter()
        .rev()
        .find(|l| l.contains("SSIM") && l.contains("All:"))?;
    let at = l.find("All:")? + 4;
    l[at..].split_whitespace().next()?.parse().ok()
}

/// What was measured on a file besides its probe.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Facts {
    pub packets: Option<PacketStats>,
    pub max_keyframe_gap: Option<f64>,
}

pub struct OutputCheck<'a> {
    pub src: &'a MediaInfo,
    pub out: &'a MediaInfo,
    pub plan: &'a OptimizePlan,
    pub src_facts: Facts,
    pub out_facts: Facts,
    /// The packets of the source and of the output: the ends of their audio and subtitle tracks.
    /// Without them the probe's stream ends stand in.
    pub tracks: Option<(&'a FilePackets, &'a FilePackets)>,
    /// The video was encoded (else copied).
    pub reencoded: bool,
}

/// What an output gets wrong: the track layout (the tracks muxed, whatever encoded the video)
/// and the video, which the encoder can change.
#[derive(Debug, Default, PartialEq)]
pub struct Verdict {
    pub layout: Vec<String>,
    pub encoder: Vec<String>,
}

impl Verdict {
    pub fn is_empty(&self) -> bool {
        self.layout.is_empty() && self.encoder.is_empty()
    }

    pub fn messages(&self) -> Vec<String> {
        [&self.encoder[..], &self.layout[..]].concat()
    }
}

/// A track ending away from its source: the packets' ends, else the probe's (`None` for an end
/// that cannot be trusted).
fn ends(
    bad: &mut Vec<String>,
    kind: &str,
    tracks: Option<(&FilePackets, &FilePackets)>,
    src: (u32, Option<f64>),
    out: (u32, Option<f64>),
) {
    let (a, b) = match tracks {
        Some((s, o)) => (s.end(src.0), o.end(out.0)),
        None => (src.1, out.1),
    };
    match (a, b) {
        (Some(a), Some(b)) if (a - b).abs() > DURATION_TOLERANCE_SECONDS => {
            bad.push(format!(
                "{kind} {} ends at {b:.1}s, source at {a:.1}s",
                src.0
            ));
        }
        (Some(a), None) if tracks.is_some() => {
            bad.push(format!(
                "{kind} {} has no packets, source ends at {a:.1}s",
                src.0
            ));
        }
        _ => {}
    }
}

/// Everything the output gets wrong against the source and the plan; empty when it conforms.
pub fn verify_output(c: &OutputCheck) -> Verdict {
    let (src, out, plan) = (c.src, c.out, c.plan);
    let mut v = Verdict::default();
    let (Some(sv), Some(ov)) = (src.video.first(), out.video.first()) else {
        v.encoder.push("no video stream in the output".into());
        return v;
    };
    let frame = parse_source_fps(sv.avg_frame_rate.as_deref().or(sv.frame_rate.as_deref()))
        .map_or(FALLBACK_FRAME_SECONDS, |f| 1.0 / f);
    check_video(&mut v.encoder, c, sv, ov, frame);
    check_encoding(&mut v.encoder, c, sv, ov);
    check_audio(&mut v.layout, c, frame);
    check_subtitles(&mut v.layout, c);
    check_container(&mut v.layout, src, out, plan);
    v
}

fn check_video(
    bad: &mut Vec<String>,
    c: &OutputCheck,
    sv: &VideoStreamInfo,
    ov: &VideoStreamInfo,
    frame: f64,
) {
    match (c.src_facts.packets, c.out_facts.packets) {
        (Some(a), Some(b)) if a.count != b.count => bad.push(format!(
            "video packets: {} in the output, {} in the source",
            b.count, a.count
        )),
        (Some(_), None) => bad.push("video packets of the output not counted".into()),
        _ => {}
    }
    // Stream ends decide; the container duration (wrong in some files) only when the video has none.
    match (sv.end_seconds, ov.end_seconds) {
        (Some(a), Some(b)) => {
            if (a - b).abs() > DURATION_TOLERANCE_SECONDS {
                bad.push(format!("video ends at {b:.1}s, source at {a:.1}s"));
            }
        }
        _ => {
            if let (Some(a), Some(b)) = (c.src.duration_seconds, c.out.duration_seconds)
                && (a - b).abs() > DURATION_TOLERANCE_SECONDS
            {
                bad.push(format!("duration {b:.1}s, source {a:.1}s"));
            }
        }
    }
    if let (Some(a), Some(b)) = (sv.start_time_seconds, ov.start_time_seconds)
        && (a - b).abs() > frame
    {
        bad.push(format!("video starts at {b:.3}s, source at {a:.3}s"));
    }
}

/// movenc enables the first track of a type when none is default, and no disposition overrides it.
fn mp4_first_default(
    mut wants: Vec<Option<bool>>,
    container: OptimizeContainer,
) -> Vec<Option<bool>> {
    if container == OptimizeContainer::Mp4
        && !wants.contains(&Some(true))
        && let Some(w @ Some(false)) = wants.first_mut()
    {
        *w = Some(true);
    }
    wants
}

fn check_audio(bad: &mut Vec<String>, c: &OutputCheck, frame: f64) {
    let (src, out, plan) = (c.src, c.out, c.plan);
    let want = audio_out(src, plan);
    if out.audio.len() != want.len() {
        bad.push(format!(
            "{} audio tracks, expected {}",
            out.audio.len(),
            want.len()
        ));
    }
    let defaults: Vec<Option<bool>> = want
        .iter()
        .map(|w| {
            let planned = plan_of(plan, w.src.stream_index);
            let src_default = w.src.is_default;
            match (w.encoded, planned.is_some_and(|p| p.keep_original)) {
                (true, true) => planned.and_then(|p| p.default).or(Some(false)),
                (false, true) => src_default,
                _ => planned.and_then(|p| p.default).or(src_default),
            }
        })
        .collect();
    let defaults = mp4_first_default(defaults, container_of(src, plan));
    for ((w, o), want_default) in want.iter().zip(&out.audio).zip(defaults) {
        let planned = plan_of(plan, w.src.stream_index);
        let lang = planned
            .and_then(|p| p.language.as_deref())
            .unwrap_or(&w.src.language);
        if o.language != lang {
            bad.push(format!("audio language {}, expected {lang}", o.language));
        }
        if let Some(d) = want_default
            && o.is_default.unwrap_or(false) != d
        {
            bad.push(format!("audio default {}, expected {d}", !d));
        }
        if !w.encoded {
            let title = match planned.and_then(|p| p.title.as_ref()) {
                Some(t) if !planned.is_some_and(|p| p.keep_original) => t.as_str(),
                _ => norm(&w.src.title),
            };
            if norm(&o.title) != title {
                bad.push(format!(
                    "audio title {:?}, expected {title:?}",
                    norm(&o.title)
                ));
            }
            if let (Some(a), Some(b)) = (w.src.start_time_seconds, o.start_time_seconds)
                && (a - b).abs() > frame
            {
                bad.push(format!("audio starts at {b:.3}s, source at {a:.3}s"));
            }
        }
        ends(
            bad,
            "audio",
            c.tracks,
            (
                w.src.stream_index,
                trusted_end(w.src.has_statistics_tags, w.src.end_seconds),
            ),
            (o.stream_index, o.end_seconds),
        );
        if o.channel_layout
            .as_deref()
            .is_none_or(|l| l.is_empty() || l == "unknown")
        {
            bad.push("audio channel layout unknown".into());
        }
    }
}

/// A source whose statistics tags are stale has an untrustworthy `DURATION`.
fn trusted_end(statistics: Option<bool>, end: Option<f64>) -> Option<f64> {
    end.filter(|_| statistics != Some(false))
}

fn check_subtitles(bad: &mut Vec<String>, c: &OutputCheck) {
    let (src, out, plan) = (c.src, c.out, c.plan);
    let subs = subtitles_out(src, plan);
    let extra = plan.extra_subtitles.len();
    if out.subtitles.len() != subs.len() + extra {
        bad.push(format!(
            "{} subtitle tracks, expected {}",
            out.subtitles.len(),
            subs.len() + extra
        ));
    }
    let defaults: Vec<Option<bool>> = subs
        .iter()
        .map(|w| {
            plan_of(plan, w.stream_index)
                .and_then(|p| p.default)
                .or(w.is_default)
        })
        .chain(plan.extra_subtitles.iter().map(|x| x.default))
        .collect();
    let defaults = mp4_first_default(defaults, container_of(src, plan));
    for ((w, o), default) in subs.iter().zip(&out.subtitles).zip(&defaults) {
        let planned = plan_of(plan, w.stream_index);
        let lang = planned
            .and_then(|p| p.language.as_deref())
            .unwrap_or(&w.language);
        let title = planned
            .and_then(|p| p.title.as_deref())
            .unwrap_or(norm(&w.title));
        ends(
            bad,
            "subtitle",
            c.tracks,
            (
                w.stream_index,
                trusted_end(w.has_statistics_tags, w.end_seconds),
            ),
            (o.stream_index, o.end_seconds),
        );
        if o.language != lang
            || norm(&o.title) != title
            || o.forced != w.forced
            || o.hearing_impaired != w.hearing_impaired
            || default.is_some_and(|d| o.is_default.unwrap_or(false) != d)
        {
            bad.push(format!("subtitle {} differs from the plan", w.stream_index));
        }
    }
    for ((x, o), default) in plan
        .extra_subtitles
        .iter()
        .zip(out.subtitles.iter().skip(subs.len()))
        .zip(&defaults[subs.len()..])
    {
        let lang = x.language.as_deref().unwrap_or(&o.language);
        if o.language != lang
            || norm(&o.title) != x.title.as_deref().unwrap_or("")
            || o.forced != x.forced.unwrap_or(false)
            || o.hearing_impaired != x.hearing_impaired.unwrap_or(false)
            || default.is_some_and(|d| o.is_default.unwrap_or(false) != d)
        {
            bad.push(format!("extra subtitle {} differs from the plan", x.path));
        }
    }
}

fn check_container(bad: &mut Vec<String>, src: &MediaInfo, out: &MediaInfo, plan: &OptimizePlan) {
    if src.cover.is_some() && out.cover.is_none() {
        bad.push("cover missing".into());
    }
    if out.video.len() != 1 {
        bad.push(format!("{} video streams, expected 1", out.video.len()));
    }
    if container_of(src, plan) == OptimizeContainer::Mkv
        && source_container(src) == OptimizeContainer::Mkv
        && let Some(a) = src.attachments
        && a != out.attachments.unwrap_or(0)
    {
        bad.push(format!(
            "{} attachments, source {a}",
            out.attachments.unwrap_or(0)
        ));
    }
    if src.chapters.as_ref().map_or(0, Vec::len) != out.chapters.as_ref().map_or(0, Vec::len) {
        bad.push("chapters differ from the source".into());
    }
}

fn check_encoding(
    bad: &mut Vec<String>,
    c: &OutputCheck,
    sv: &VideoStreamInfo,
    ov: &VideoStreamInfo,
) {
    if c.reencoded {
        if let (Some(a), Some(b)) = (sv.bit_depth, ov.bit_depth)
            && b < a
        {
            bad.push(format!("video depth {b} bits, source {a} bits"));
        }
        if sv.hdr_format.is_some()
            && (ov.hdr_format != sv.hdr_format
                || ov.color_space != sv.color_space
                || ov.color_transfer != sv.color_transfer
                || ov.color_primaries != sv.color_primaries
                || ov.hdr_metadata != sv.hdr_metadata)
        {
            bad.push("HDR colour tags or mastering metadata differ from the source".into());
        }
        let dynamic = dynamic_hdr(sv);
        if let Some(d) = dynamic.and_then(|d| d.dovi)
            && (ov.dv_profile, ov.dv_bl_signal_compat_id, ov.dv_rpu_present)
                != (Some(8), Some(u32::from(d.compat)), Some(true))
        {
            bad.push("Dolby Vision was not carried over".into());
        }
        if dynamic.is_some_and(|d| d.hdr10_plus) && ov.hdr10_plus != Some(true) {
            bad.push("HDR10+ was not carried over".into());
        }
        if let Some(g) = c.out_facts.max_keyframe_gap
            && g > MAX_KEYFRAME_GAP_SECONDS
        {
            bad.push(format!(
                "keyframes {g:.1}s apart, at most {MAX_KEYFRAME_GAP_SECONDS}s"
            ));
        }
    } else if (ov.dv_profile, ov.dv_bl_signal_compat_id, ov.dv_rpu_present)
        != (sv.dv_profile, sv.dv_bl_signal_compat_id, sv.dv_rpu_present)
    {
        bad.push("Dolby Vision configuration differs from the source".into());
    }
    if container_of(c.src, c.plan) == OptimizeContainer::Mp4
        && ov.codec == "hevc"
        && c.plan.hvc1_tag
        && ov.codec_tag.as_deref() != Some("hvc1")
    {
        bad.push(format!(
            "MP4 sample entry {:?}, expected hvc1",
            ov.codec_tag
        ));
    }
}

#[cfg(test)]
pub(crate) fn verify_messages(c: &OutputCheck) -> Vec<String> {
    verify_output(c).messages()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::optimize::tests::{info, plan};

    #[test]
    fn window_lines_count_only_packets_in_range() {
        let mut s = PacketStats::default();
        let mut last = f64::NEG_INFINITY;
        // The keyframe ffprobe reads before the window and the packet at its end are not counted.
        for l in [
            "98.5,98.4,9000",
            "100.0,99.9,500",
            "101.2,100.0,300",
            "N/A,N/A,700",
            "100.9,100.8,200,",
            "N/A,101.5,50",
            "102.0,101.9,400",
            // The second interval's keyframe lists the packets of the first again.
            "101.0,100.9,300",
            "200.0,199.9,40",
        ] {
            s.add_window_line(l, &[(100.0, 102.0), (200.0, 202.0)], &mut last);
        }
        assert_eq!((s.count, s.bytes), (4, 1040.0));
        let argv = window_packet_args("f.mkv", &[(100.0, 102.0), (200.0, 202.0)]);
        assert!(argv.contains(&"100.000%102.000,200.000%202.000".into()));
    }

    #[test]
    fn stream_ends_decide_not_the_container_duration() {
        let mut src = info();
        src.duration_seconds = Some(100.0);
        src.video[0].end_seconds = Some(90.0);
        src.audio[0].end_seconds = Some(90.0);
        src.audio[1].end_seconds = Some(90.0);
        src.subtitles[0].end_seconds = Some(85.0);
        let facts = Facts::default();
        let run = |src: &MediaInfo, out: &MediaInfo| {
            verify_messages(&OutputCheck {
                src,
                out,
                plan: &plan(),
                src_facts: facts,
                out_facts: facts,
                tracks: None,
                reencoded: false,
            })
        };
        for a in &mut src.audio {
            a.channel_layout = Some("stereo".into());
        }
        let mut out = src.clone();
        // The remux fixed the container duration: no failure.
        out.duration_seconds = Some(90.0);
        assert_eq!(run(&src, &out), Vec::<String>::new());
        out.audio[1].end_seconds = Some(60.0);
        assert!(run(&src, &out).iter().any(|b| b.contains("audio 2 ends")));
        out.audio[1].end_seconds = Some(90.0);
        out.subtitles[0].end_seconds = Some(10.0);
        assert!(
            run(&src, &out)
                .iter()
                .any(|b| b.contains("subtitle 3 ends"))
        );
        // Stale statistics tags of the source: its ends are not trusted.
        src.subtitles[0].has_statistics_tags = Some(false);
        assert!(
            !run(&src, &out)
                .iter()
                .any(|b| b.contains("subtitle 3 ends"))
        );
    }

    #[test]
    fn a_conforming_output_passes_and_a_short_one_fails() {
        let src = info();
        let p = plan();
        let facts = Facts {
            packets: Some(PacketStats {
                count: 10,
                bytes: 100.0,
            }),
            max_keyframe_gap: Some(5.0),
        };
        let check = |out: &MediaInfo, f: Facts| {
            verify_messages(&OutputCheck {
                src: &src,
                out,
                plan: &p,
                src_facts: facts,
                out_facts: f,
                tracks: None,
                reencoded: true,
            })
        };
        assert_eq!(check(&src, facts), Vec::<String>::new());
        let mut short = src.clone();
        short.duration_seconds = Some(60.0);
        assert!(check(&short, facts)[0].contains("duration"));
        let fewer = Facts {
            packets: Some(PacketStats {
                count: 9,
                bytes: 1.0,
            }),
            ..facts
        };
        assert!(check(&src, fewer)[0].contains("packets"));
        let sparse = Facts {
            max_keyframe_gap: Some(9.0),
            ..facts
        };
        assert!(check(&src, sparse)[0].contains("keyframes"));
    }

    #[test]
    fn a_lost_cover_or_a_second_video_track_fails() {
        let mut src = info();
        src.cover = Some(crate::api::CoverArt {
            stream_index: 3,
            codec: "mjpeg".into(),
            width: None,
            height: None,
        });
        let facts = Facts::default();
        let run = |src: &MediaInfo, out: &MediaInfo| {
            verify_messages(&OutputCheck {
                src,
                out,
                plan: &plan(),
                src_facts: facts,
                out_facts: facts,
                tracks: None,
                reencoded: false,
            })
        };
        let mut out = src.clone();
        assert_eq!(run(&src, &out), Vec::<String>::new());
        out.cover = None;
        assert_eq!(run(&src, &out), ["cover missing"]);
        out.cover = src.cover.clone();
        out.video.push(out.video[0].clone());
        assert_eq!(run(&src, &out), ["2 video streams, expected 1"]);
    }

    #[test]
    fn a_depth_cut_in_the_output_fails() {
        let mut src = info();
        src.video[0].bit_depth = Some(10);
        let out = info();
        let facts = Facts {
            packets: None,
            max_keyframe_gap: None,
        };
        let bad = verify_messages(&OutputCheck {
            src: &src,
            out: &out,
            plan: &plan(),
            src_facts: facts,
            out_facts: facts,
            tracks: None,
            reencoded: true,
        });
        assert!(bad.iter().any(|b| b.contains("depth")), "{bad:?}");
    }

    #[test]
    fn the_final_ssim_line_gives_the_mean() {
        let l = |s: &str| vec![s.to_string()];
        assert_eq!(
            parse_ssim(&l(
                "[Parsed_ssim_0 @ 0x1] SSIM Y:0.9 U:0.9 V:0.9 All:0.912345 (10.5)"
            )),
            Some(0.912345)
        );
    }

    fn packets_of(lines: &[&str]) -> FilePackets {
        let mut p = FilePackets::default();
        for l in lines {
            p.add_line(l);
        }
        p
    }

    #[test]
    fn packet_lines_give_the_video_and_each_track_end() {
        let p = packets_of(&[
            "packet|stream_index=1|pts_time=-0.023|duration_time=N/A|size=10|",
            "packet|stream_index=0|pts_time=0.0|duration_time=0.1|size=100|",
            "packet|stream_index=1|pts_time=7314.0|duration_time=0.167|size=20|",
            "packet|stream_index=2|pts_time=N/A|duration_time=N/A|size=5|",
            "stream|index=0|codec_type=video",
            "stream|index=1|codec_type=subtitle",
        ]);
        assert_eq!(
            p.video(),
            PacketStats {
                count: 1,
                bytes: 100.0
            }
        );
        assert!((p.end(1).unwrap() - 7314.167).abs() < 1e-9);
        assert_eq!((p.end(2), p.end(9)), (None, None));
    }

    #[test]
    fn track_ends_come_from_packets_not_from_stale_tags() {
        let mut src = info();
        for a in &mut src.audio {
            a.channel_layout = Some("stereo".into());
        }
        // A tag end of 7314 s against a 7434 s stream, in both files: not a truncation.
        src.subtitles[0].end_seconds = Some(7314.2);
        let mut out = src.clone();
        out.subtitles[0].end_seconds = Some(7434.7);
        let ended = |idx: u32, end: f64| {
            let mut l = vec![format!(
                "packet|stream_index={idx}|pts_time={end}|duration_time=0|size=1|"
            )];
            for a in &src.audio {
                l.push(format!(
                    "packet|stream_index={}|pts_time=10|duration_time=1|size=1|",
                    a.stream_index
                ));
            }
            packets_of(&l.iter().map(String::as_str).collect::<Vec<_>>())
        };
        let sub = src.subtitles[0].stream_index;
        let run = |s: &FilePackets, o: &FilePackets| {
            verify_messages(&OutputCheck {
                src: &src,
                out: &out,
                plan: &plan(),
                src_facts: Facts::default(),
                out_facts: Facts::default(),
                tracks: Some((s, o)),
                reencoded: false,
            })
            .into_iter()
            .filter(|b| b.contains("subtitle"))
            .collect::<Vec<_>>()
        };
        assert_eq!(
            run(&ended(sub, 7300.0), &ended(sub, 7300.5)),
            Vec::<String>::new()
        );
        let cut = run(&ended(sub, 7300.0), &ended(sub, 3000.0));
        assert!(cut[0].contains("ends at 3000.0s"), "{cut:?}");
        let empty = run(&ended(sub, 7300.0), &packets_of(&[]));
        assert!(empty[0].contains("no packets"), "{empty:?}");
    }

    #[test]
    fn layout_and_encoder_failures_are_told_apart() {
        let src = info();
        let facts = Facts {
            packets: None,
            max_keyframe_gap: Some(9.0),
        };
        let run = |out: &MediaInfo| {
            verify_output(&OutputCheck {
                src: &src,
                out,
                plan: &plan(),
                src_facts: Facts::default(),
                out_facts: facts,
                tracks: None,
                reencoded: true,
            })
        };
        let v = run(&src);
        assert!(v.layout.is_empty() && v.encoder.len() == 1, "{v:?}");
        let mut out = src.clone();
        out.subtitles[0].forced = !out.subtitles[0].forced;
        let v = run(&out);
        assert!(v.layout[0].contains("differs from the plan"), "{v:?}");
        assert!(v.encoder[0].contains("keyframes"), "{v:?}");
        assert_eq!(v.messages().len(), 2);
    }
}
