//! The `RecordingRemux` job: a live recording's parts copied into one `.mkv`. Spec:
//! `docs/spec/jobs.md` section 12.
use super::merge::{absolute, plain};
use crate::api::RemuxPart;
use crate::strs;

pub const MAX_PARTS: usize = 10_000;

pub fn validate(parts: &[RemuxPart], output: &str) -> Result<(), String> {
    if parts.is_empty() || parts.len() > MAX_PARTS {
        return Err(format!("RecordingRemux needs 1 to {MAX_PARTS} parts"));
    }
    if !plain(output) || !absolute(output) || !output.to_ascii_lowercase().ends_with(".mkv") {
        return Err(
            "RecordingRemux output must be an absolute .mkv path without control characters".into(),
        );
    }
    for (i, p) in parts.iter().enumerate() {
        let n = i + 1;
        if !plain(&p.path) || !absolute(&p.path) {
            return Err(format!(
                "RecordingRemux part {n} path must be absolute, without control characters"
            ));
        }
        if !(p.duration_seconds.is_finite() && p.duration_seconds > 0.0) {
            return Err(format!("RecordingRemux part {n} has no duration"));
        }
    }
    Ok(())
}

pub fn total_seconds(parts: &[RemuxPart]) -> f64 {
    parts.iter().map(|p| p.duration_seconds).sum()
}

/// The concat demuxer's list: each part's duration places the next one, so a jump back in the
/// parts' timestamps does not fold them over each other.
pub fn concat_list(parts: &[RemuxPart], paths: &[String]) -> String {
    let list = |(p, path): (&RemuxPart, &String)| {
        let quoted = super::merge::concat_list(std::slice::from_ref(path));
        format!("{quoted}duration {:.6}\n", p.duration_seconds)
    };
    parts.iter().zip(paths).map(list).collect()
}

/// How much shorter than its parts the output may be.
const SHORT_BY: f64 = 3.0;

/// Refuses an output that lost the end of its parts: ffmpeg exits 0 when a part fails to read.
pub fn check_duration(measured: &str, total: f64) -> Result<f64, String> {
    match measured.trim().parse::<f64>() {
        Ok(d) if d >= total - SHORT_BY => Ok(d),
        _ => Err(format!(
            "the mkv lasts {} s of the {total:.0} s of its parts",
            measured.trim()
        )),
    }
}

/// ffprobe's arguments for `check_duration`.
pub fn duration_args(path: &str) -> Vec<String> {
    let mut a = strs(&[
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "csv=p=0",
    ]);
    a.push(path.into());
    a
}

/// The `index,codec_name,codec_type` rows of `stream_args`, each once; MPEG-TS lists its
/// program's rows twice.
pub fn layout(ffprobe: &str) -> Vec<&str> {
    let mut rows: Vec<&str> = ffprobe
        .lines()
        .map(|l| l.trim().trim_end_matches(','))
        .filter(|l| !l.is_empty())
        .collect();
    rows.sort_unstable();
    rows.dedup();
    rows
}

/// ffprobe's arguments for `layout` and `kept_streams`.
pub fn stream_args(path: &str) -> Vec<String> {
    let mut a = strs(&[
        "-v",
        "error",
        "-show_entries",
        "stream=index,codec_name,codec_type",
        "-of",
        "csv=p=0",
    ]);
    a.push(path.into());
    a
}

/// The indices of the video, audio and subtitle streams Matroska holds (no teletext).
pub fn kept_streams(ffprobe: &str) -> Vec<u32> {
    let mut kept: Vec<u32> = ffprobe
        .lines()
        .filter_map(|l| {
            let mut f = l.trim().split(',');
            let index = f.next()?.parse().ok()?;
            let (codec, kind) = (f.next()?, f.next()?);
            let held = matches!(kind, "video" | "audio" | "subtitle") && codec != "dvb_teletext";
            held.then_some(index)
        })
        .collect();
    kept.sort_unstable();
    kept.dedup();
    kept
}

/// One stream copy of the `list` into `output`, progress on stdout.
pub fn args(list: &str, streams: &[u32], output: &str) -> Vec<String> {
    let mut a = strs(&[
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostats",
        "-progress",
        "pipe:1",
        "-y",
    ]);
    a.extend(strs(&crate::GENPTS));
    a.extend(strs(&["-f", "concat", "-safe", "0", "-i", list]));
    for i in streams {
        a.extend(["-map".into(), format!("0:{i}")]);
    }
    a.extend(strs(&["-c", "copy", "-f", "matroska"]));
    a.push(output.into());
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(path: &str, seconds: f64) -> RemuxPart {
        RemuxPart {
            path: path.into(),
            duration_seconds: seconds,
        }
    }

    #[test]
    fn the_list_places_each_part_after_the_one_before() {
        let parts = [part("/r/part-001.ts", 12.5), part("/r/it's.ts", 3.0)];
        let paths = parts.clone().map(|p| p.path);
        assert_eq!(
            concat_list(&parts, &paths),
            "file '/r/part-001.ts'\nduration 12.500000\nfile '/r/it'\\''s.ts'\nduration 3.000000\n"
        );
        assert_eq!(total_seconds(&parts), 15.5);
    }

    #[test]
    fn teletext_and_data_are_left_out() {
        let rows = "0,h264,video\n1,aac,audio\n2,dvb_teletext,subtitle\n3,dvb_subtitle,subtitle\n\
                    4,scte_35,data\n1,aac,audio\n\n0,h264,video\n";
        assert_eq!(kept_streams(rows), [0, 1, 3]);
    }

    #[test]
    fn a_short_output_is_refused() {
        assert_eq!(check_duration("59.0\n", 60.0), Ok(59.0));
        assert!(check_duration("10.0", 60.0).is_err());
        assert!(check_duration("N/A", 60.0).is_err());
    }

    #[test]
    fn parts_of_one_layout_read_the_same() {
        let a = "0,h264,video\n1,aac,audio\n\n0,h264,video\n1,aac,audio\n";
        assert_eq!(layout(a), layout("1,aac,audio\n0,h264,video\n"));
        assert_ne!(layout(a), layout("0,h264,video\n1,dvb_teletext,subtitle\n"));
    }

    #[test]
    fn an_unusable_request_is_refused() {
        let ok = [part("/r/part-001.ts", 1.0)];
        assert!(validate(&ok, "/lib/a.mkv").is_ok());
        assert!(validate(&[], "/lib/a.mkv").is_err());
        assert!(validate(&ok, "/lib/a.mp4").is_err());
        assert!(validate(&ok, "a.mkv").is_err());
        assert!(validate(&[part("x.ts", 1.0)], "/lib/a.mkv").is_err());
        assert!(validate(&[part("/r/a.ts", 0.0)], "/lib/a.mkv").is_err());
    }
}
