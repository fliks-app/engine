//! Text subtitle extraction, bitmap track copies and the burn-in `.ass`: argv, the ASS to WebVTT
//! and SRT conversion and the libass filter. [ts:modules/streaming/{subtitle-stream.service,subtitle-vtt.util,subtitle-burn-in.service}.ts]
use crate::api::{BurnInKind, MediaInfo, SubtitleFormat};
use crate::jsnum::{is_space, js_string, number, to_fixed};
use crate::strs;
use std::collections::HashMap;

/// The host rejects a stream index above this.
pub const MAX_STREAM_INDEX: u32 = 999;

/// ffmpeg writing each stream as ASS to its own file in one run: the container read dominates the cost.
/// `-analyzeduration 0 -probesize 200000` trusts the stored stream info.
pub fn extract_args(path: &str, outputs: &[(u32, &str)]) -> Vec<String> {
    let mut a = strs(&[
        "-analyzeduration",
        "0",
        "-probesize",
        "200000",
        "-vn",
        "-an",
        "-i",
    ]);
    a.push(path.into());
    for (idx, raw) in outputs {
        a.extend(strs(&["-map"]));
        a.push(format!("0:{idx}"));
        a.extend(strs(&["-c:s", "ass", "-f", "ass", "-y"]));
        a.push((*raw).into());
    }
    a
}

/// Read before a window: a cue starting up to this long before it is still found.
const WINDOW_LEAD_SECONDS: f64 = 30.0;
/// Read past a window, for a cue stored behind its video: ffmpeg's muxer writes one that overlaps an
/// earlier cue 10 s before that cue's end, so later than this when it is over 20 s long.
const WINDOW_TAIL_SECONDS: f64 = 10.0;

/// ffmpeg writing the cues around `[from, to)` as ASS on stdout, timed as [`extract_args`]'s. Concat's
/// `outpoint` ends the read on any stream's packet; `-t` waits for the track's next cue.
pub fn window_args(
    path: &str,
    idx: u32,
    from: f64,
    to: f64,
    format_start: f64,
) -> Option<Vec<String>> {
    // The script is read line by line.
    if path.contains(['\n', '\r']) {
        return None;
    }
    let start = (from - WINDOW_LEAD_SECONDS).max(0.0).floor();
    let script = format!(
        "ffconcat version 1.0\nfile 'file:{}'\noption analyzeduration 0\noption probesize 200000\n\
         inpoint {:.6}\noutpoint {:.6}\n",
        path.replace('\'', "'\\''"),
        start + format_start,
        to + WINDOW_TAIL_SECONDS + format_start,
    );
    let mut a = strs(&["-v", "error", "-copyts", "-f", "concat", "-safe", "0"]);
    a.extend(strs(&["-protocol_whitelist", "file,data", "-i"]));
    a.push(format!("data:text/plain,{script}"));
    a.extend(["-map".into(), format!("0:{idx}")]);
    a.extend(strs(&["-c:s", "ass", "-output_ts_offset"]));
    a.push(format!("{start:.0}"));
    a.extend(strs(&["-f", "ass", "pipe:1"]));
    Some(a)
}

/// Attachments dumped at most: two argv entries each, well under Windows' 32k command line.
pub const MAX_FONTS: u32 = 128;

/// ffmpeg dumping the first `count` attachments to `dir/<rank>`, never under their own file name:
/// one packet of the played `video` copied, so the file is not read to its end.
pub fn fonts_args(path: &str, dir: &str, count: u32, video: Option<u32>) -> Vec<String> {
    let mut a = strs(&["-y"]);
    for n in 0..count.min(MAX_FONTS) {
        a.push(format!("-dump_attachment:t:{n}"));
        a.push(format!("{dir}/{n}"));
    }
    a.push("-i".into());
    a.push(path.into());
    a.extend(["-map".into(), crate::args::video_map(video)]);
    a.extend(strs(&[
        "-c",
        "copy",
        "-copyinkf",
        "-frames:v",
        "1",
        "-f",
        "null",
        "-",
    ]));
    a
}

/// ffprobe listing every stream as `index,codec,type` lines (a header read, no demux).
pub fn list_args(path: &str) -> Vec<String> {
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

fn listed(out: &str) -> impl Iterator<Item = (&str, &str, &str)> {
    out.lines().filter_map(|l| {
        let mut f = l.trim().splitn(3, ',').map(str::trim);
        Some((f.next()?, f.next()?, f.next()?))
    })
}

/// The subtitle indices of a [`list_args`] output that convert to ASS.
pub fn parse_text_streams(out: &str) -> Vec<u32> {
    listed(out)
        .filter(|(_, codec, kind)| {
            *kind == "subtitle" && crate::probe::converts_to_ass(Some(codec))
        })
        .filter_map(|(idx, _, _)| idx.parse().ok())
        .collect()
}

/// Bitmap codecs Matroska carries, so a track can be copied into a file of its own.
fn copies_to_mks(codec: &str) -> bool {
    matches!(codec, "hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle")
}

/// The bitmap subtitle indices of a [`list_args`] output that [`bitmap_args`] can copy.
pub fn parse_bitmap_streams(out: &str) -> Vec<u32> {
    listed(out)
        .filter(|(_, codec, kind)| *kind == "subtitle" && copies_to_mks(codec))
        .filter_map(|(idx, _, _)| idx.parse().ok())
        .collect()
}

/// ffmpeg copying one bitmap track, timed like the extracted text tracks, into a Matroska subtitle
/// file a player loads beside the video.
pub fn bitmap_args(path: &str, idx: u32, out: &str) -> Vec<String> {
    let mut a = strs(&[
        "-analyzeduration",
        "0",
        "-probesize",
        "200000",
        "-vn",
        "-an",
        "-i",
    ]);
    a.push(path.into());
    a.push("-map".into());
    a.push(format!("0:{idx}"));
    a.extend(strs(&["-c:s", "copy", "-f", "matroska", "-y"]));
    a.push(out.into());
    a
}

/// The attachments of a [`list_args`] output.
pub fn count_attachments(out: &str) -> u32 {
    listed(out)
        .filter(|(_, _, kind)| *kind == "attachment")
        .count() as u32
}

/// ffmpeg converting an external text subtitle file to ASS on stdout, for [`ass_to_vtt`].
pub fn external_ass_args(path: &str) -> Vec<String> {
    let mut a = strs(&["-hide_banner", "-loglevel", "error", "-i"]);
    a.push(path.into());
    a.extend(strs(&[
        "-map", "0:s:0", "-c:s", "ass", "-f", "ass", "pipe:1",
    ]));
    a
}

/// Streams the extraction applies to: every track ffmpeg converts to ASS.
pub fn text_stream_indices(info: &MediaInfo) -> Vec<u32> {
    info.subtitles
        .iter()
        .filter(|s| !s.is_image_based && crate::probe::converts_to_ass(Some(&s.codec)))
        .map(|s| s.stream_index)
        .collect()
}

/// The info of a [`list_args`] output: its subtitle tracks, for a request that has none.
pub fn listed_info(out: &str) -> MediaInfo {
    let subtitles = listed(out)
        .filter(|(_, _, kind)| *kind == "subtitle")
        .filter_map(|(idx, codec, _)| {
            Some(crate::api::SubtitleStreamInfo {
                stream_index: idx.parse().ok()?,
                codec: codec.into(),
                is_image_based: !crate::probe::converts_to_ass(Some(codec)),
                ..Default::default()
            })
        })
        .collect();
    MediaInfo {
        subtitles,
        ..MediaInfo::default()
    }
}

/// ffmpeg can exit 0 having written nothing; a track with no cues still has its ASS header.
pub fn check_extracted(len: u64, raw: &str) -> Result<(), String> {
    if len == 0 {
        return Err(format!("ffmpeg wrote an empty subtitle file: \"{raw}\""));
    }
    Ok(())
}

/// What the burn-in filter reads: a sidecar file, or the engine's extract of an embedded track.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BurnInSource {
    #[serde(rename = "type")]
    pub kind: BurnInKind,
    #[serde(default)]
    pub subtitle_path: Option<String>,
    /// The video's attached fonts, which the `subtitles` filter read from the video itself.
    #[serde(default)]
    pub fonts_dir: Option<String>,
    /// An extract of a non-ASS track: libass wraps lines without spaces (CJK) only when asked.
    #[serde(default)]
    pub wrap_unicode: bool,
    /// Source time cue 0 of a text file sits at (the container start).
    #[serde(default)]
    pub cue_offset_seconds: Option<f64>,
}

fn escape(p: &str) -> String {
    p.replace('\\', "\\\\")
        .replace(':', "\\:")
        .replace('\'', "'\\''")
}

/// Node's `path.extname` on a POSIX path, lowercased.
fn extname(p: &str) -> String {
    let base = p.rsplit('/').next().unwrap_or(p);
    match base.rfind('.') {
        Some(i) if i > 0 && base != ".." => base[i..].to_lowercase(),
        _ => String::new(),
    }
}

/// Seconds as a signed `setpts` term, microsecond precision.
fn pts_term(sign: f64, seconds: f64) -> String {
    let x = sign * seconds;
    let abs = number(&to_fixed(x.abs(), 6)).unwrap_or(f64::NAN);
    format!("{}{}/TB", if x < 0.0 { '-' } else { '+' }, js_string(abs))
}

/// `filter` rendered against cue time: under `-copyts` frames carry source PTS, which libass would read as cue time.
pub fn at_cue_time(filter: &str, cue_offset_seconds: f64) -> String {
    if cue_offset_seconds == 0.0 {
        return filter.into();
    }
    format!(
        "setpts=PTS{},{filter},setpts=PTS{}",
        pts_term(-1.0, cue_offset_seconds),
        pts_term(1.0, cue_offset_seconds)
    )
}

/// The `-vf` step of a text subtitle; `None` for an image one (overlaid, no filter).
pub fn burn_in_filter(s: &BurnInSource) -> Option<String> {
    if s.kind != BurnInKind::Text {
        return None;
    }
    let p = s.subtitle_path.as_deref()?;
    let e = escape(p);
    let mut f = match extname(p).as_str() {
        ".ass" | ".ssa" if !s.wrap_unicode => format!("ass='{e}'"),
        _ => format!("subtitles='{e}'"),
    };
    if let Some(d) = &s.fonts_dir {
        f.push_str(&format!(":fontsdir='{}'", escape(d)));
    }
    if s.wrap_unicode {
        f.push_str(":wrap_unicode=1");
    }
    Some(at_cue_time(&f, s.cue_offset_seconds.unwrap_or(0.0)))
}

/// SSA v4 `\a` / style numbering to the numpad layout `\an` uses.
fn ssa_to_numpad(n: i64) -> Option<i64> {
    Some(match n {
        1 => 1,
        2 => 2,
        3 => 3,
        5 => 7,
        6 => 8,
        7 => 9,
        9 => 4,
        10 => 5,
        11 => 6,
        _ => return None,
    })
}

/// Numpad alignment to WebVTT cue settings, as percentages every renderer maps the same way.
fn cue_settings(an: Option<i64>) -> String {
    let Some(an) = an.filter(|n| (1..=9).contains(n)) else {
        return String::new();
    };
    let mut s: Vec<&str> = vec![];
    if an >= 7 {
        s.push("line:5%");
    } else if an >= 4 {
        s.push("line:45%");
    }
    if an % 3 == 1 {
        s.extend(["position:10%", "align:left"]);
    } else if an % 3 == 0 {
        s.extend(["position:90%", "align:right"]);
    }
    if s.is_empty() {
        String::new()
    } else {
        format!(" {}", s.join(" "))
    }
}

/// `{...}` blocks of `text`: the regex `\{[^}]*\}`, as (start, end) byte ranges.
fn blocks(text: &str) -> Vec<(usize, usize)> {
    let mut out = vec![];
    let mut i = 0;
    while let Some(o) = text[i..].find('{') {
        let s = i + o;
        match text[s..].find('}') {
            Some(c) => {
                out.push((s, s + c + 1));
                i = s + c + 1;
            }
            None => break,
        }
    }
    out
}

fn digits(b: &[u8], from: usize) -> usize {
    b[from.min(b.len())..]
        .iter()
        .take_while(|c| c.is_ascii_digit())
        .count()
}

/// Last alignment override in a cue's blocks, as a numpad value: `\anN` or SSA `\aN`.
fn inline_alignment(text: &str) -> Option<i64> {
    let mut an = None;
    for (s, e) in blocks(text) {
        let b = &text.as_bytes()[s..e];
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'\\' && b.get(i + 1) == Some(&b'a') {
                if b.get(i + 2) == Some(&b'n') && digits(b, i + 3) > 0 {
                    an = Some(i64::from(b[i + 3] - b'0'));
                    i += 4;
                    continue;
                }
                let n = digits(b, i + 2);
                if n > 0 {
                    an = std::str::from_utf8(&b[i + 2..i + 2 + n])
                        .ok()
                        .and_then(|d| d.parse::<i64>().ok())
                        .and_then(ssa_to_numpad);
                    i += 2 + n;
                    continue;
                }
            }
            i += 1;
        }
    }
    an
}

/// Override block to the b/i/u tags it toggles; everything else is dropped.
fn overrides_to_tags(block: &str, open: &mut Vec<char>) -> String {
    let b = block.as_bytes();
    let (mut out, mut i) = (String::new(), 0);
    while i < b.len() {
        if b[i] == b'\\' && matches!(b.get(i + 1), Some(b'b' | b'i' | b'u')) {
            let n = digits(b, i + 2);
            if n > 0 {
                let tag = b[i + 1] as char;
                let on = &block[i + 2..i + 2 + n] != "0";
                if on && !open.contains(&tag) {
                    open.push(tag);
                    out.push_str(&format!("<{tag}>"));
                } else if !on && open.contains(&tag) {
                    open.retain(|t| *t != tag);
                    out.push_str(&format!("</{tag}>"));
                }
                i += 2 + n;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// `H:MM:SS.CC` to `HH:MM:SS.CC0`; empty when it does not read so.
fn ass_time(t: &str) -> String {
    let t = t.trim_matches(is_space);
    let all = |s: &str, n: Option<usize>| {
        !s.is_empty() && n.is_none_or(|n| s.len() == n) && s.bytes().all(|c| c.is_ascii_digit())
    };
    let p: Vec<&str> = t.split(':').collect();
    if let [h, m, rest] = p[..]
        && let [s, cs] = rest.split('.').collect::<Vec<_>>()[..]
        && all(h, None)
        && all(m, Some(2))
        && all(s, Some(2))
        && all(cs, Some(2))
    {
        return format!("{h:0>2}:{m}:{s}.{cs}0");
    }
    String::new()
}

/// JS `parseInt(s, 10)`; `None` is NaN.
fn parse_int(s: &str) -> Option<i64> {
    let t = s.trim_start_matches(is_space);
    let (neg, d) = t
        .strip_prefix('-')
        .map_or((false, t.strip_prefix('+').unwrap_or(t)), |d| (true, d));
    let n = d.bytes().take_while(u8::is_ascii_digit).count();
    let x = d[..n].parse::<f64>().ok()?;
    Some((if neg { -x } else { x }) as i64)
}

fn strip_tags(s: &str) -> String {
    let (mut out, mut rest) = (String::new(), s);
    while let Some(o) = rest.find('<') {
        match rest[o..].find('>') {
            Some(c) => {
                out.push_str(&rest[..o]);
                rest = &rest[o + c + 1..];
            }
            None => break,
        }
    }
    out + rest
}

/// Argument of the last `\<tag>` of a block, read as libass does: `\p(1)` and `\p 1` count,
/// a bare tag is 0, `\pos` is not `\p`; `None` when the block has no such tag.
fn last_int_tag(block: &str, tag: &str) -> Option<i64> {
    let mut v = None;
    for (i, m) in block.match_indices(&format!("\\{tag}")) {
        let rest = &block[i + m.len()..];
        if rest.starts_with(|c: char| c.is_ascii_alphabetic()) {
            continue;
        }
        let arg = rest.trim_start_matches(|c: char| c == '(' || is_space(c));
        v = Some(parse_int(arg).unwrap_or(0));
    }
    v
}

/// Text between override blocks with `\N` a break, `\h` a space and `\n` the soft break.
fn push_escaped(out: &mut String, seg: &str, soft_break: char) {
    let mut it = seg.chars().peekable();
    while let Some(c) = it.next() {
        let sub = match (c, it.peek()) {
            ('\\', Some('N')) => '\n',
            ('\\', Some('n')) => soft_break,
            ('\\', Some('h')) => ' ',
            _ => {
                out.push(c);
                continue;
            }
        };
        it.next();
        out.push(sub);
    }
}

/// Event text to cue text: b/i/u tags, drawings (`\p` above 0) dropped, `\N` a break, `\n` one
/// under wrap style 2 (from the file, then each `\q`), a space otherwise, as libass. No line
/// without visible text: an empty one would end the cue.
fn convert_text(text: &str, file_wrap_style: i64) -> String {
    let mut open: Vec<char> = vec![];
    let (mut out, mut last, mut drawing, mut wrap) = (String::new(), 0, false, file_wrap_style);
    let soft = |wrap: i64| if wrap == 2 { '\n' } else { ' ' };
    for (s, e) in blocks(text) {
        if !drawing {
            push_escaped(&mut out, &text[last..s], soft(wrap));
        }
        let block = &text[s + 1..e - 1];
        drawing = last_int_tag(block, "p").map_or(drawing, |n| n > 0);
        wrap = last_int_tag(block, "q").unwrap_or(wrap);
        out.push_str(&overrides_to_tags(block, &mut open));
        last = e;
    }
    if !drawing {
        push_escaped(&mut out, &text[last..], soft(wrap));
    }
    // A line of tags alone joins the next visible line, or the last one at the end.
    let (mut lines, mut carry): (Vec<String>, String) = (vec![], String::new());
    for l in out.split('\n').map(|l| l.trim_end_matches(is_space)) {
        if strip_tags(l).trim_matches(is_space).is_empty() {
            carry.push_str(l.trim_matches(is_space));
        } else {
            lines.push(std::mem::take(&mut carry) + l);
        }
    }
    match lines.last_mut() {
        Some(l) => l.push_str(&carry),
        None => lines.push(carry),
    }
    let mut out = lines.join("\n");
    for t in open {
        out.push_str(&format!("</{t}>"));
    }
    out.trim_matches(is_space).to_string()
}

/// One `Dialogue:` event: `HH:MM:SS.mmm` times, numpad alignment, text from [`convert_text`].
struct Cue {
    start: String,
    end: String,
    an: Option<i64>,
    text: String,
}

/// The `[Events]` columns of a file that has no `Format:` line.
const EVENT_FORMAT: [&str; 10] = [
    "layer", "start", "end", "style", "name", "marginl", "marginr", "marginv", "effect", "text",
];

/// The visible events of an ASS/SSA document, in file order. Field positions come from the
/// `Format:` lines, so any column order works.
fn ass_cues(ass: &str) -> Vec<Cue> {
    let mut style_align: HashMap<String, Option<i64>> = HashMap::new();
    let mut event_format: Vec<String> = EVENT_FORMAT.map(String::from).to_vec();
    let (mut section, mut style_format, mut wrap_style) = (String::new(), vec![], 0);
    let mut cues = vec![];
    let col = |f: &[String], name: &str| f.iter().position(|x| x == name);

    for raw in ass.strip_prefix('\u{feff}').unwrap_or(ass).split('\n') {
        let line = raw.trim_matches(is_space);
        if line.starts_with('[') {
            section = line.to_lowercase();
            continue;
        }
        let Some(sep) = line.find(':') else { continue };
        let key = line[..sep].trim_matches(is_space).to_lowercase();
        let value = &line[sep + 1..];
        let f: Vec<&str> = value.split(',').collect();

        if key == "wrapstyle" {
            wrap_style = parse_int(value).unwrap_or(0);
        } else if key == "format" {
            let fields = f
                .iter()
                .map(|x| x.trim_matches(is_space).to_lowercase())
                .collect();
            if section.contains("styles") {
                style_format = fields;
            } else if section == "[events]" {
                event_format = fields;
            }
        } else if key == "style" && !style_format.is_empty() {
            let name = col(&style_format, "name")
                .and_then(|i| f.get(i))
                .map(|s| s.trim_matches(is_space))
                .filter(|s| !s.is_empty());
            let align = col(&style_format, "alignment")
                .and_then(|i| f.get(i))
                .and_then(|s| parse_int(s));
            if let (Some(name), Some(align)) = (name, align) {
                let legacy = section == "[v4 styles]";
                style_align.insert(
                    name.into(),
                    if legacy {
                        ssa_to_numpad(align)
                    } else {
                        Some(align)
                    },
                );
            }
        } else if key == "dialogue" {
            let Some(text_idx) = col(&event_format, "text") else {
                continue;
            };
            let text = f.get(text_idx..).map_or(String::new(), |t| t.join(","));
            let field = |name: &str| col(&event_format, name).and_then(|i| f.get(i)).copied();
            let (start, end) = (
                ass_time(field("start").unwrap_or("")),
                ass_time(field("end").unwrap_or("")),
            );
            if start.is_empty() || end.is_empty() {
                continue;
            }
            let body = convert_text(&text, wrap_style);
            if strip_tags(&body).trim_matches(is_space).is_empty() {
                continue;
            }
            let style = field("style").map_or("", |s| {
                let s = s.trim_matches(is_space);
                s.strip_prefix('*').unwrap_or(s)
            });
            let an = inline_alignment(&text).or_else(|| style_align.get(style).copied().flatten());
            cues.push(Cue {
                start,
                end,
                an,
                text: body,
            });
        }
    }
    cues
}

/// ASS/SSA to WebVTT.
pub fn ass_to_vtt(ass: &str) -> String {
    let cues: Vec<String> = ass_cues(ass)
        .iter()
        .map(|c| {
            format!(
                "{} --> {}{}\n{}",
                c.start,
                c.end,
                cue_settings(c.an),
                c.text
            )
        })
        .collect();
    format!("WEBVTT\n\n{}\n", cues.join("\n\n"))
}

/// The cues of an [`ass_to_vtt`] text shown at some point of `[from, to)`, whole and with their own
/// times: HLS repeats a cue in every segment it is shown in.
pub fn cut_vtt(vtt: &str, from: f64, to: f64) -> String {
    let (from, to) = ((from * 1000.0) as i64, (to * 1000.0) as i64);
    let shown = |cue: &&str| {
        super::cues::cue_spans(cue, SubtitleFormat::Vtt)
            .first()
            .is_some_and(|&(start, end)| start < to && end > from)
    };
    let cues: Vec<&str> = vtt.trim_end().split("\n\n").filter(shown).collect();
    format!("WEBVTT\n\n{}\n", cues.join("\n\n"))
}

/// ASS/SSA to SRT, alignment other than bottom centre as a leading `{\anN}`; empty when no event
/// is visible.
pub fn ass_to_srt(ass: &str) -> String {
    let blocks: Vec<String> = ass_cues(ass)
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let an =
                c.an.filter(|n| (1..=9).contains(n) && *n != 2)
                    .map_or(String::new(), |n| format!("{{\\an{n}}}"));
            let t = |s: &str| s.replacen('.', ",", 1);
            format!(
                "{}\n{} --> {}\n{an}{}",
                i + 1,
                t(&c.start),
                t(&c.end),
                c.text
            )
        })
        .collect();
    if blocks.is_empty() {
        String::new()
    } else {
        blocks.join("\n\n") + "\n"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::SubtitleStreamInfo;

    #[test]
    fn a_cue_crossing_a_window_edge_is_in_both_windows() {
        let crossing = "00:00:58.000 --> 00:01:02.000 line:5%\n<i>a</i>\nb";
        let vtt = format!(
            "WEBVTT\n\n00:00:10.000 --> 00:00:12.000\nfirst\n\n{crossing}\n\n\
             00:01:59.000 --> 00:02:00.000\nlast\n"
        );
        let cut = |n: f64| cut_vtt(&vtt, n * 60.0, (n + 1.0) * 60.0);
        assert_eq!(
            cut(0.0),
            format!("WEBVTT\n\n00:00:10.000 --> 00:00:12.000\nfirst\n\n{crossing}\n")
        );
        assert_eq!(
            cut(1.0),
            format!("WEBVTT\n\n{crossing}\n\n00:01:59.000 --> 00:02:00.000\nlast\n")
        );
        assert_eq!(cut(2.0), "WEBVTT\n\n\n", "a cue ending at the edge");
        assert_eq!(cut_vtt(&vtt, 0.0, 3600.0), vtt);
    }

    #[test]
    fn a_window_reads_around_its_edges_on_the_container_clock() {
        let a = window_args("/m/it's.mkv", 4, 120.5, 180.5, 1.4).unwrap();
        assert!(
            a.contains(
                &"data:text/plain,ffconcat version 1.0\nfile 'file:/m/it'\\''s.mkv'\n\
              option analyzeduration 0\noption probesize 200000\n\
              inpoint 91.400000\noutpoint 191.900000\n"
                    .to_string()
            )
        );
        assert!(
            a.join(" ")
                .contains("-map 0:4 -c:s ass -output_ts_offset 90 ")
        );
        assert!(window_args("/m/a\nb.mkv", 4, 0.0, 60.0, 0.0).is_none());
    }

    #[test]
    fn zero_bytes_is_the_only_failed_extraction() {
        assert!(check_extracted(1, "r").is_ok());
        assert_eq!(
            check_extracted(0, "/t/r").unwrap_err(),
            "ffmpeg wrote an empty subtitle file: \"/t/r\""
        );
    }

    #[test]
    fn an_extract_burns_in_with_the_video_fonts_and_wraps_non_ass_tracks() {
        let src = |p: &str, wrap| BurnInSource {
            kind: BurnInKind::Text,
            subtitle_path: Some(p.into()),
            fonts_dir: Some("/c/7/fonts".into()),
            wrap_unicode: wrap,
            cue_offset_seconds: None,
        };
        assert_eq!(
            burn_in_filter(&src("/c/7/2.ass", false)).unwrap(),
            "ass='/c/7/2.ass':fontsdir='/c/7/fonts'"
        );
        assert_eq!(
            burn_in_filter(&src("/c/7/2.ass", true)).unwrap(),
            "subtitles='/c/7/2.ass':fontsdir='/c/7/fonts':wrap_unicode=1"
        );
        assert_eq!(
            fonts_args("/m.mkv", "/c/7/fonts.x", 2, Some(1)),
            [
                "-y",
                "-dump_attachment:t:0",
                "/c/7/fonts.x/0",
                "-dump_attachment:t:1",
                "/c/7/fonts.x/1",
                "-i",
                "/m.mkv",
                "-map",
                "0:1",
                "-c",
                "copy",
                "-copyinkf",
                "-frames:v",
                "1",
                "-f",
                "null",
                "-"
            ]
        );
        assert_eq!(
            fonts_args("/m.mkv", "/d", 1000, None).len(),
            13 + 2 * MAX_FONTS as usize
        );
    }

    #[test]
    fn the_listing_keeps_text_streams_only() {
        let out = "0,h264,video\n2,subrip,subtitle\n3,hdmv_pgs_subtitle,subtitle\n4,ass,subtitle\n5,dvd_subtitle,subtitle\n6,,subtitle\nx,srt,subtitle\n7,dvb_teletext,subtitle\n8,ttml,subtitle\n9,hdmv_text_subtitle,subtitle\n10,unknown,subtitle\n11,ttf,attachment\n12,,attachment\n";
        assert_eq!(parse_text_streams(out), vec![2, 4]);
        assert_eq!(parse_bitmap_streams(out), vec![3, 5]);
        assert_eq!(
            parse_bitmap_streams("4,xsub,subtitle\n5,dvb_subtitle,subtitle"),
            vec![5]
        );
        assert_eq!(count_attachments(out), 2);
    }

    #[test]
    fn a_bitmap_track_is_copied_into_matroska() {
        assert_eq!(
            bitmap_args("/m.mkv", 3, "/c/3.mks.ab"),
            strs(&[
                "-analyzeduration",
                "0",
                "-probesize",
                "200000",
                "-vn",
                "-an",
                "-i",
                "/m.mkv",
                "-map",
                "0:3",
                "-c:s",
                "copy",
                "-f",
                "matroska",
                "-y",
                "/c/3.mks.ab"
            ])
        );
    }

    #[test]
    fn bitmap_tracks_are_not_extracted() {
        let s = |i, img| SubtitleStreamInfo {
            stream_index: i,
            codec: if img { "hdmv_pgs_subtitle" } else { "subrip" }.into(),
            language: String::new(),
            language_tag: None,
            title: None,
            forced: false,
            hearing_impaired: false,
            is_image_based: img,
            ..Default::default()
        };
        let info = MediaInfo {
            subtitles: vec![s(2, false), s(3, true), s(4, false)],
            ..Default::default()
        };
        assert_eq!(text_stream_indices(&info), [2, 4]);
    }
}
