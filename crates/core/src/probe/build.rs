//! ffprobe JSON to `MediaInfo`: `detectMediaFileInfo` minus the process spawning.
use super::ffjson::{Frame, Main, Stream};
use super::lang::{is_image_based, language_from_title, subtitle_flags_from_title};
use super::statistics::has_statistics_tags;
use super::tags;
use crate::api::{
    AudioStreamInfo, Chapter, DvElType, HdrFormat, HdrMetadata, MediaInfo, SubtitleStreamInfo,
    VideoStreamInfo,
};
use crate::jsnum::{number, parse_float, round, to_fixed};
use serde_json::Value;
use std::collections::BTreeMap;

/// Seconds of packet timestamps sampled to measure the real frame rate.
pub const FPS_WINDOW_SECONDS: f64 = 60.0;
const MIN_MEASURABLE_SECONDS: f64 = 90.0;
const MIN_SAMPLE_FRAMES: usize = 100;
const FPS_DISAGREEMENT: f64 = 0.001;
const LATE_AUDIO_PARAMS_MARGIN_SECONDS: f64 = 1.0;
/// How far into the file a track's first packet is looked for.
pub const LATE_AUDIO_SEARCH_SECONDS: f64 = 120.0;
const STILL_IMAGE_CODECS: [&str; 5] = ["mjpeg", "png", "bmp", "gif", "webp"];

pub fn parse_main(json: &str) -> Result<Main, String> {
    serde_json::from_str(json).map_err(|e| e.to_string())
}

fn index(s: &Stream) -> u32 {
    s.index.unwrap_or(0.0) as u32
}

/// Programme video streams in container order: cover art never plays and a still beside a
/// moving track is a thumbnail.
pub fn programme_video(streams: &[Stream]) -> Vec<&Stream> {
    let video: Vec<&Stream> = streams
        .iter()
        .filter(|s| {
            s.codec_type.as_deref() == Some("video") && s.disposition.attached_pic != Some(1.0)
        })
        .collect();
    let moving: Vec<&Stream> = video
        .iter()
        .copied()
        .filter(|s| {
            !STILL_IMAGE_CODECS.contains(
                &s.codec_name
                    .clone()
                    .unwrap_or_default()
                    .to_lowercase()
                    .as_str(),
            )
        })
        .collect();
    if moving.is_empty() { video } else { moving }
}

/// Packet-measured frame-rate plan: the programme stream and the window start.
pub fn fps_plan(main: &Main) -> Option<(u32, u32)> {
    let duration = duration_seconds(main).filter(|d| *d != 0.0)?;
    if duration < MIN_MEASURABLE_SECONDS {
        return None;
    }
    let first = programme_video(&main.streams).into_iter().next()?;
    let from = (duration / 2.0 - FPS_WINDOW_SECONDS / 2.0).floor().max(0.0);
    Some((index(first), from as u32))
}

const DV_SAMPLE_POINTS: u32 = 4;

/// The stream whose first frame is probed.
pub fn first_frame_stream(main: &Main) -> Option<u32> {
    programme_video(&main.streams).first().map(|s| index(s))
}

/// Seconds of the frames that tell MEL from FEL: spread through the file of a profile 7 video
/// stream, since the first frames of a title can all be MEL.
pub fn dv_sample_seconds(main: &Main) -> Option<Vec<u32>> {
    let first = programme_video(&main.streams).into_iter().next()?;
    let p7 = first
        .side_data_list
        .iter()
        .any(|d| d.get("dv_profile").and_then(Value::as_f64) == Some(7.0));
    let duration = duration_seconds(main).filter(|d| *d > 0.0)?;
    p7.then(|| {
        (1..=DV_SAMPLE_POINTS)
            .map(|k| (duration * k as f64 / (DV_SAMPLE_POINTS + 1) as f64) as u32)
            .collect()
    })
}

pub fn audio_indices(main: &Main) -> Vec<u32> {
    main.streams
        .iter()
        .filter(|s| s.codec_type.as_deref() == Some("audio"))
        .map(index)
        .collect()
}

pub fn duration_seconds(main: &Main) -> Option<f64> {
    non_empty(&main.format.duration).and_then(number)
}

fn non_empty(v: &Option<String>) -> Option<&str> {
    v.as_deref().filter(|s| !s.is_empty())
}

/// Frame rate from the packet cadence of a mid-file window (`measureFrameRate`).
pub fn measure_fps(packets: &str) -> Option<f64> {
    let mut times: Vec<f64> = packets.split('\n').filter_map(parse_float).collect();
    if times.len() < MIN_SAMPLE_FRAMES {
        return None;
    }
    times.sort_by(f64::total_cmp);
    let span = times[times.len() - 1] - times[0];
    if span <= 0.0 {
        return None;
    }
    let fps = (times.len() - 1) as f64 / span;
    (1.0..=480.0).contains(&fps).then_some(fps)
}

pub(super) fn format_fps(fps: f64) -> String {
    let s = to_fixed(fps, 3);
    let s = s.trim_end_matches('0');
    s.strip_suffix('.').unwrap_or(s).to_string()
}

fn parse_frame_rate(rate: Option<&str>, avg: Option<&str>) -> Option<String> {
    let normalise = |r: Option<&str>| -> Option<String> {
        let r = r.filter(|r| !r.is_empty() && *r != "0/0")?;
        let mut parts = r.split('/');
        let num = parts.next().and_then(number).filter(|n| *n != 0.0);
        let den = parts.next().and_then(number).filter(|n| *n != 0.0);
        let (Some(num), Some(den)) = (num, den) else {
            return Some(r.to_string());
        };
        let fps = num / den;
        (fps > 0.0).then(|| format_fps(fps))
    };
    normalise(rate).or_else(|| normalise(avg))
}

fn reconcile_frame_rate(declared: Option<String>, measured: Option<f64>) -> Option<String> {
    let (Some(d), Some(m)) = (&declared, measured) else {
        return declared;
    };
    let Some(declared_fps) = number(d).filter(|f| *f > 0.0) else {
        return declared;
    };
    if (m - declared_fps).abs() / m <= FPS_DISAGREEMENT {
        return declared;
    }
    Some(format_fps(m))
}

/// An `h:mm:ss[.fff]` DURATION tag in seconds.
pub(super) fn clock_seconds(s: &str) -> Option<f64> {
    let mut parts = s.split(':');
    let (h, m, sec) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let (whole, frac) = sec
        .split_once('.')
        .map_or((sec, None), |(a, b)| (a, Some(b)));
    if !(digits(h) && m.len() == 2 && digits(m) && whole.len() == 2 && digits(whole))
        || frac.is_some_and(|f| !digits(f))
    {
        return None;
    }
    Some(number(h)? * 3600.0 + number(m)? * 60.0 + number(sec)?)
}

/// Where a stream ends: Matroska's `DURATION` tag (language-suffixed or not) is the end even for
/// a late track; other containers give a duration from the stream start.
fn stream_end_seconds(s: &Stream) -> Option<f64> {
    if let Some(c) = s.tags.get_localised("DURATION").and_then(clock_seconds) {
        return Some(c);
    }
    let duration = number(non_empty(&s.duration)?)?;
    let start = match non_empty(&s.start_time) {
        Some(v) => number(v)?,
        None => 0.0,
    };
    Some(start + duration)
}

fn start_seconds(s: &Stream) -> Option<f64> {
    non_empty(&s.start_time).and_then(number)
}

fn rotation(s: &Stream) -> f64 {
    let matrix = s
        .side_data_list
        .iter()
        .find_map(|d| d.get("rotation")?.as_f64());
    let raw = matrix.or_else(|| {
        Some(
            s.tags
                .get("rotate")
                .map_or(0.0, |t| number(t).unwrap_or(f64::NAN)),
        )
    });
    raw.filter(|r| r.is_finite()).unwrap_or(0.0)
}

fn derive_hdr(transfer: Option<&str>, primaries: Option<&str>) -> Option<HdrFormat> {
    let bt2020 = primaries == Some("bt2020");
    match transfer? {
        "smpte2084" if bt2020 => Some(HdrFormat::Hdr10),
        "arib-std-b67" if bt2020 => Some(HdrFormat::Hlg),
        _ => None,
    }
}

/// The language and whether it was deduced from the title.
fn resolve_language(s: &Stream) -> (String, bool) {
    match s.tags.get("language") {
        Some(l) if !l.is_empty() && l.to_lowercase() != "und" => (l.to_string(), false),
        _ => match language_from_title(s.tags.get("title")) {
            Some(l) => (l.to_string(), true),
            None => ("und".to_string(), false),
        },
    }
}

/// (forced, hearing impaired) and whether each comes from the title alone (flag not set).
fn subtitle_flags(s: &Stream) -> ((bool, bool), (bool, bool)) {
    let (forced, hi) = subtitle_flags_from_title(s.tags.get("title"));
    let (df, dh) = (
        s.disposition.forced == Some(1.0),
        s.disposition.hearing_impaired == Some(1.0) || s.disposition.captions == Some(1.0),
    );
    ((df || forced, dh || hi), (forced && !df, hi && !dh))
}

/// A set disposition, absent otherwise.
fn flag(d: Option<f64>) -> Option<bool> {
    (d == Some(1.0)).then_some(true)
}

/// `scaleMetaValue`: a rational or decimal scaled to its integer SEI unit.
fn scale_meta(raw: Option<&Value>, unit: f64) -> Option<f64> {
    match raw? {
        Value::Number(n) => Some(round(n.as_f64()? * unit)),
        Value::String(s) => {
            let (n, d) = s
                .split_once('/')
                .map_or((s.as_str(), None), |(n, d)| (n, Some(d)));
            let num = number(n)?;
            let den = match d {
                Some(d) => number(d)?,
                None => 1.0,
            };
            (den != 0.0).then(|| round(num / den * unit))
        }
        _ => None,
    }
}

fn side_data_of<'a>(list: &'a [Value], needle: &str) -> Option<&'a Value> {
    list.iter().find(|d| {
        d.get("side_data_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase()
            .contains(needle)
    })
}

/// `parseHdrStaticMetadata`: HDR10 mastering display and content light level of a frame.
pub fn hdr_static_metadata(side_data: &[Value]) -> Option<HdrMetadata> {
    let md = side_data_of(side_data, "mastering display")?;
    let cl = side_data_of(side_data, "content light");
    let g = |k: &str, unit: f64| scale_meta(md.get(k), unit);
    let (gx, gy, bx, by) = (
        g("green_x", 50000.0)?,
        g("green_y", 50000.0)?,
        g("blue_x", 50000.0)?,
        g("blue_y", 50000.0)?,
    );
    let (rx, ry, wx, wy) = (
        g("red_x", 50000.0)?,
        g("red_y", 50000.0)?,
        g("white_point_x", 50000.0)?,
        g("white_point_y", 50000.0)?,
    );
    let (max_l, min_l) = (g("max_luminance", 10000.0)?, g("min_luminance", 10000.0)?);
    let level = |k: &str| {
        cl.and_then(|c| c.get(k))
            .filter(|v| !v.is_null())
            .and_then(|v| match v {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => number(s),
                _ => None,
            })
            .map_or(0, |v| v as u32)
    };
    Some(HdrMetadata {
        mastering_display: format!(
            "G({gx},{gy})B({bx},{by})R({rx},{ry})WP({wx},{wy})L({max_l},{min_l})"
        ),
        max_cll: level("max_content"),
        max_fall: level("max_average"),
    })
}

/// `hasHdr10PlusSideData`.
pub fn has_hdr10_plus(side_data: &[Value]) -> bool {
    side_data.iter().any(|d| {
        d.get("side_data_type").and_then(Value::as_str)
            == Some("HDR Dynamic Metadata SMPTE2094-40 (HDR10+)")
    })
}

/// Enhancement layer of a profile 7 stream from the RPU's non-linear quantiser of each sampled
/// frame: all zero with a full-scale `vdr_in_max` is MEL, anything else FEL.
pub fn dv_el_type<'a>(frames: impl IntoIterator<Item = &'a [Value]>) -> Option<DvElType> {
    frames
        .into_iter()
        .filter_map(frame_el_type)
        .reduce(|a, b| if a == DvElType::Fel { a } else { b })
}

fn frame_el_type(side_data: &[Value]) -> Option<DvElType> {
    let rpu = side_data.iter().find(|d| {
        d.get("side_data_type").and_then(Value::as_str) == Some("Dolby Vision Metadata")
    })?;
    let full_scale = 1i64.checked_shl(rpu.get("coef_log2_denom")?.as_u64()? as u32)?;
    let comps = rpu.get("components")?.as_array()?;
    if comps.is_empty() {
        return None;
    }
    let mut mel = true;
    for c in comps {
        let get = |k: &str| c.get(k)?.as_i64();
        mel &= get("nlq_offset")? == 0
            && get("vdr_in_max")? == full_scale
            && get("linear_deadzone_slope")? == 0
            && get("linear_deadzone_threshold")? == 0;
    }
    Some(if mel { DvElType::Mel } else { DvElType::Fel })
}

/// A frame timestamp in seconds, exact from its integer ticks and time base.
fn ticks_to_seconds(ticks: Option<f64>, time_base: Option<&str>) -> Option<f64> {
    let mut it = time_base.unwrap_or("").split('/');
    let num = it.next().and_then(number).unwrap_or(f64::NAN);
    let den = it.next().and_then(number).unwrap_or(f64::NAN);
    let ticks = ticks?;
    (num > 0.0 && den > 0.0).then(|| ticks * num / den)
}

/// Facts gathered by the extra tool runs.
#[derive(Default)]
pub struct Extras {
    pub measured_fps: Option<f64>,
    /// The first frame of the video stream.
    pub frames: Vec<Frame>,
    /// One frame at each of [`dv_sample_seconds`], for a profile 7 stream.
    pub dv_frames: Vec<Frame>,
    /// First packet time of each audio stream that showed one.
    pub audio_firsts: BTreeMap<u32, f64>,
    /// ffprobe read the container's duration off the bitrate.
    pub duration_estimated: bool,
}

/// An audio stream missing its parameters: they need a longer read of the file.
pub struct LateAudio {
    pub reach_seconds: f64,
}

pub struct Built {
    pub info: MediaInfo,
    pub late_audio: Option<LateAudio>,
}

fn u32_of(v: Option<f64>) -> Option<u32> {
    v.map(|v| v as u32)
}

/// The bit depth a pixel format names (`yuv420p10le`, `p010le`); `None` when it names none.
pub(crate) fn pix_fmt_depth(fmt: &str) -> Option<u32> {
    let f = fmt.trim_end_matches("le").trim_end_matches("be");
    if f.starts_with("nv") {
        return None;
    }
    let tail = f.rsplit(|c: char| !c.is_ascii_digit()).next()?;
    match tail {
        "010" => Some(10),
        "012" => Some(12),
        "016" => Some(16),
        "9" | "10" | "12" | "14" | "16" => tail.parse().ok(),
        _ => None,
    }
}

pub fn build(main: &Main, x: &Extras) -> Built {
    let duration = duration_seconds(main);
    let format_start = non_empty(&main.format.start_time).and_then(number);
    let programme = programme_video(&main.streams);
    let format_bit_rate = non_empty(&main.format.bit_rate)
        .and_then(number)
        .filter(|b| *b > 0.0);
    let first_index = programme.first().map(|s| index(s));

    let mut video: Vec<VideoStreamInfo> = programme
        .iter()
        .map(|s| {
            let dovi = s
                .side_data_list
                .iter()
                .find(|d| d.get("dv_profile").is_some_and(Value::is_number));
            let dv = |k: &str| dovi.and_then(|d| d.get(k)).and_then(Value::as_f64);
            let flag = |k: &str| dv(k) == Some(1.0);
            let rot = rotation(s);
            let (w, h) = if rot.abs() % 180.0 == 90.0 {
                (s.height, s.width)
            } else {
                (s.width, s.height)
            };
            let declared = parse_frame_rate(s.r_frame_rate.as_deref(), s.avg_frame_rate.as_deref());
            VideoStreamInfo {
                stream_index: index(s),
                codec: s.codec_name.clone().unwrap_or_else(|| "unknown".into()),
                // ffprobe prints a container without sample entries as `[0][0][0][0]`.
                codec_tag: s.codec_tag_string.clone().filter(|t| !t.contains('[')),
                profile: s.profile.clone(),
                level: s.level.map(|l| l as i32),
                width: u32_of(w),
                height: u32_of(h),
                rotation: Some(rot.round() as i32),
                mirrored: {
                    let m = s
                        .side_data_list
                        .iter()
                        .find_map(|d| d.get("displaymatrix")?.as_str())
                        .is_some_and(super::args::mirrored);
                    (m || rot.round() as i32 % 360 != 0).then_some(m)
                },
                display_aspect_ratio: s.display_aspect_ratio.clone(),
                pixel_format: s.pix_fmt.clone(),
                frame_rate: reconcile_frame_rate(
                    declared,
                    if Some(index(s)) == first_index {
                        x.measured_fps
                    } else {
                        None
                    },
                ),
                reorder_frames: u32_of(s.has_b_frames),
                avg_frame_rate: s.avg_frame_rate.clone(),
                start_time_seconds: start_seconds(s),
                end_seconds: stream_end_seconds(s),
                bit_rate: u32_of(non_empty(&s.bit_rate).and_then(number)),
                bit_depth: u32_of(non_empty(&s.bits_per_raw_sample).and_then(number))
                    .or_else(|| s.pix_fmt.as_deref().and_then(pix_fmt_depth)),
                color_space: s.color_space.clone(),
                color_transfer: s.color_transfer.clone(),
                color_primaries: s.color_primaries.clone(),
                color_range: s.color_range.clone(),
                hdr_format: derive_hdr(s.color_transfer.as_deref(), s.color_primaries.as_deref()),
                dv_profile: u32_of(dv("dv_profile")),
                dv_bl_signal_compat_id: u32_of(dv("dv_bl_signal_compatibility_id")),
                dv_level: u32_of(dv("dv_level")),
                dv_rpu_present: Some(flag("rpu_present_flag")),
                dv_bl_present: Some(flag("bl_present_flag")),
                dv_el_present: Some(flag("el_present_flag")),
                has_statistics_tags: has_statistics_tags(&s.tags).then_some(true),
                field_order: s
                    .field_order
                    .clone()
                    .filter(|f| matches!(f.as_str(), "tt" | "bb" | "tb" | "bt")),
                ..VideoStreamInfo::default()
            }
        })
        .collect();

    if let (Some(v), Some(s)) = (video.first_mut(), programme.first()) {
        let frame = x.frames.first();
        v.first_frame_seconds = frame.map(|f| {
            ticks_to_seconds(f.pts.or(f.best_effort_timestamp), s.time_base.as_deref())
                .unwrap_or(0.0)
        });
        let side = frame.map_or(&[][..], |f| f.side_data_list.as_slice());
        if v.hdr_format == Some(HdrFormat::Hdr10) {
            v.hdr_metadata = hdr_static_metadata(side);
        }
        v.hdr10_plus = Some(has_hdr10_plus(side));
        if v.dv_profile == Some(7) {
            v.dv_el_type = dv_el_type(
                x.frames
                    .iter()
                    .chain(&x.dv_frames)
                    .map(|f| f.side_data_list.as_slice()),
            );
        }
    }

    let mut audio: Vec<AudioStreamInfo> = main
        .streams
        .iter()
        .filter(|s| s.codec_type.as_deref() == Some("audio"))
        .map(|s| {
            let (language, from_title) = resolve_language(s);
            AudioStreamInfo {
                stream_index: index(s),
                codec: s.codec_name.clone().unwrap_or_else(|| "unknown".into()),
                language,
                language_from_title: from_title.then_some(true),
                has_statistics_tags: has_statistics_tags(&s.tags).then_some(true),
                title: s.tags.get("title").map(String::from),
                channels: u32_of(s.channels),
                channel_layout: s.channel_layout.clone(),
                sample_rate: u32_of(non_empty(&s.sample_rate).and_then(number)),
                bit_rate: u32_of(non_empty(&s.bit_rate).and_then(number)),
                profile: s.profile.clone(),
                is_default: Some(s.disposition.default == Some(1.0)),
                start_time_seconds: start_seconds(s),
                end_seconds: stream_end_seconds(s),
                commentary: flag(s.disposition.comment),
                audio_description: (s.disposition.visual_impaired == Some(1.0)
                    || s.disposition.descriptions == Some(1.0))
                .then_some(true),
                hearing_impaired: flag(s.disposition.hearing_impaired),
                original: flag(s.disposition.original),
                dub: flag(s.disposition.dub),
                clean_effects: flag(s.disposition.clean_effects),
                karaoke: flag(s.disposition.karaoke).or(flag(s.disposition.lyrics)),
                language_tag: None,
            }
        })
        .collect();

    // The header errs early only: a first packet past it is the real start.
    for a in &mut audio {
        if let Some(&first) = x.audio_firsts.get(&a.stream_index)
            && first > a.start_time_seconds.unwrap_or(f64::NEG_INFINITY)
        {
            a.start_time_seconds = Some(first);
        }
    }
    let blind: Vec<&AudioStreamInfo> = audio
        .iter()
        .filter(|a| a.channels.unwrap_or(0) == 0 || a.sample_rate.unwrap_or(0) == 0)
        .collect();
    let late_audio = (!blind.is_empty()).then(|| {
        let latest = blind
            .iter()
            .map(|a| a.start_time_seconds.unwrap_or(0.0))
            .fold(f64::NEG_INFINITY, f64::max);
        LateAudio {
            reach_seconds: (latest - format_start.unwrap_or(0.0)).max(0.0)
                + LATE_AUDIO_PARAMS_MARGIN_SECONDS,
        }
    });

    let subtitles: Vec<SubtitleStreamInfo> = main
        .streams
        .iter()
        .filter(|s| s.codec_type.as_deref() == Some("subtitle"))
        .map(|s| {
            let ((forced, hearing_impaired), (forced_title, hi_title)) = subtitle_flags(s);
            let (language, from_title) = resolve_language(s);
            SubtitleStreamInfo {
                stream_index: index(s),
                codec: s.codec_name.clone().unwrap_or_else(|| "unknown".into()),
                language,
                language_from_title: from_title.then_some(true),
                has_statistics_tags: has_statistics_tags(&s.tags).then_some(true),
                language_tag: None,
                title: s.tags.get("title").map(String::from),
                forced,
                hearing_impaired,
                is_default: Some(s.disposition.default == Some(1.0)),
                forced_from_title: forced_title.then_some(true),
                hearing_impaired_from_title: hi_title.then_some(true),
                is_image_based: is_image_based(s.codec_name.as_deref()),
                end_seconds: stream_end_seconds(s),
                commentary: flag(s.disposition.comment),
                descriptions: flag(s.disposition.descriptions),
                lyrics: flag(s.disposition.lyrics),
            }
        })
        .collect();

    let chapters: Vec<Chapter> = main
        .chapters
        .iter()
        .map(|c| {
            (
                non_empty(&c.start_time).map_or(Some(0.0), number),
                non_empty(&c.end_time).map_or(Some(0.0), number),
                c,
            )
        })
        .filter_map(|(start, end, c)| {
            let (start, end) = (start?, end?);
            (end > start).then(|| Chapter {
                start_seconds: start,
                end_seconds: end,
                title: c.tags.get("title").map(String::from),
            })
        })
        .collect();

    let no_streams = video.is_empty() && audio.is_empty();
    let audio_file = !no_streams && video.is_empty();
    let first_audio_tags = main
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("audio"))
        .map(|s| &s.tags);
    let info = MediaInfo {
        cover: (!no_streams).then(|| tags::cover(&main.streams)).flatten(),
        attachments: (!no_streams).then(|| {
            main.streams
                .iter()
                .filter(|s| s.codec_type.as_deref() == Some("attachment"))
                .count() as u32
        }),
        tags: audio_file
            .then(|| {
                let name = main.format.format_name.as_deref();
                tags::media_tags(&main.format.tags, name, first_audio_tags)
            })
            .flatten(),
        video: if no_streams { vec![] } else { video },
        audio,
        subtitles: if no_streams { vec![] } else { subtitles },
        format_bit_rate: u32_of(format_bit_rate),
        format_start_seconds: format_start,
        format_name: main.format.format_name.clone(),
        title: main
            .format
            .tags
            .get("title")
            .filter(|t| !t.trim().is_empty())
            .map(String::from),
        duration_seconds: duration,
        duration_estimated: duration.is_some() && x.duration_estimated,
        chapters: Some(chapters),
        error: no_streams.then(|| "No streams detected".to_string()),
        ..MediaInfo::default()
    };
    Built {
        info,
        late_audio: (!no_streams).then_some(late_audio).flatten(),
    }
}

/// Parameters of audio streams that ffprobe reported missing, from a longer read.
pub fn apply_late_audio(info: &mut MediaInfo, stdout: &str) {
    let Ok(found) = serde_json::from_str::<super::ffjson::AudioParams>(stdout) else {
        return;
    };
    for a in &mut info.audio {
        if a.channels.unwrap_or(0) != 0 && a.sample_rate.unwrap_or(0) != 0 {
            continue;
        }
        let Some(s) = found
            .streams
            .iter()
            .find(|s| s.index.map(|i| i as u32) == Some(a.stream_index))
        else {
            continue;
        };
        if let Some(c) = s.channels.filter(|c| *c != 0.0) {
            a.channels = Some(c as u32);
        }
        if let Some(l) = s.channel_layout.as_deref().filter(|l| !l.is_empty()) {
            a.channel_layout = Some(l.into());
        }
        if let Some(r) = non_empty(&s.sample_rate)
            .and_then(number)
            .filter(|r| *r > 0.0)
        {
            a.sample_rate = Some(r as u32);
        }
    }
}

/// The empty error blob the host stores when ffprobe could not read the file.
pub fn failure(message: &str) -> MediaInfo {
    MediaInfo {
        error: Some(message.to_string()),
        ..MediaInfo::default()
    }
}

#[cfg(test)]
mod depth_tests {
    use super::pix_fmt_depth;

    #[test]
    fn the_pixel_format_names_the_bit_depth() {
        for (f, d) in [
            ("yuv420p10le", Some(10)),
            ("p010le", Some(10)),
            ("yuv420p12le", Some(12)),
            ("gbrp10le", Some(10)),
            ("yuv420p", None),
            ("nv12", None),
            ("rgb24", None),
        ] {
            assert_eq!(pix_fmt_depth(f), d, "{f}");
        }
    }

    #[test]
    fn a_language_suffixed_duration_tag_is_the_stream_end() {
        let stream = |tag: &str| -> super::Stream {
            serde_json::from_value(serde_json::json!({
                "duration": "7434.709", "start_time": "0.0", "tags": { tag: "02:01:54.167000000" }
            }))
            .unwrap()
        };
        for tag in ["DURATION", "DURATION-eng"] {
            let end = super::stream_end_seconds(&stream(tag)).unwrap();
            assert!((end - 7314.167).abs() < 1e-6, "{tag}: {end}");
        }
        assert_eq!(super::stream_end_seconds(&stream("OTHER")), Some(7434.709));
    }
}

#[cfg(test)]
mod el_type_tests {
    use super::dv_el_type;
    use crate::api::DvElType;
    use serde_json::json;

    fn rpu(offset: i64, slope: i64) -> Vec<serde_json::Value> {
        let c = json!({"nlq_offset": offset, "vdr_in_max": 8388608, "linear_deadzone_slope": slope, "linear_deadzone_threshold": 0});
        vec![
            json!({"side_data_type": "Dolby Vision Metadata", "coef_log2_denom": 23, "components": [c, c, c]}),
        ]
    }

    #[test]
    fn a_zeroed_quantiser_is_mel_and_any_residual_is_fel() {
        let one = |f: Vec<serde_json::Value>| dv_el_type([f.as_slice()]);
        assert_eq!(one(rpu(0, 0)), Some(DvElType::Mel));
        assert_eq!(one(rpu(5, 0)), Some(DvElType::Fel));
        assert_eq!(one(rpu(0, 3)), Some(DvElType::Fel));
        assert_eq!(one(vec![]), None);
    }

    #[test]
    fn one_fel_frame_among_sampled_frames_makes_the_stream_fel() {
        let (mel, fel) = (rpu(0, 0), rpu(5, 0));
        let of = |v: [&[serde_json::Value]; 3]| dv_el_type(v);
        assert_eq!(of([&mel, &fel, &mel]), Some(DvElType::Fel));
        assert_eq!(of([&mel, &[], &mel]), Some(DvElType::Mel));
    }
}
