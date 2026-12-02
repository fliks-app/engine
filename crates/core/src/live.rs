//! Live TV, pure: mode, session key, probe parsing, manifest sniffing, failover walk, playlist
//! token rewrite. Spec: `docs/spec/live.md`; tags relative to `backend/src/modules/livetv/`.
use crate::api::{
    HwAccel, LiveCaps, LiveMode, LiveProbe, PipelineStage, QoeOutput, QoePipeline, QoeSource,
};
use crate::args::{http_header_args, live_h264_encoder};
use crate::jsnum::js_string;
use crate::probe::pix_fmt_depth;
use std::collections::BTreeMap;

/// Tries per upstream before a session gives up on it. [ts:services/livetv-session.service.ts:143]
pub const MAX_FAILURES_PER_UPSTREAM: u32 = 2;
/// [ts:services/live-ffmpeg-args.ts:41]
pub const DEFAULT_TRANSCODE_BITRATE_BPS: f64 = 4_000_000.0;
/// [ts:services/livetv-session.service.ts:216]
const BITRATE_RUNGS: [f64; 5] = [
    1_500_000.0,
    3_000_000.0,
    6_000_000.0,
    10_000_000.0,
    20_000_000.0,
];
const MANIFEST_CONTENT_TYPES: [&str; 7] = [
    "mpegurl",
    "dash+xml",
    "application/xml",
    "text/xml",
    "text/html",
    "application/json",
    "text/plain",
];
const MANIFEST_CONTAINERS: [&str; 3] = ["hls", "applehttp", "dash"];
const PROBE_STREAM_TYPES: [&str; 5] = ["video", "audio", "subtitle", "data", "attachment"];
const MANIFEST_SIGNATURES: [&[u8]; 3] = [b"#EXTM3U", b"<?xml", b"<MPD"];

/// A rung, so nearby requests share one session. [ts:services/livetv-session.service.ts:218-223]
pub fn snap_bitrate(bps: f64) -> f64 {
    BITRATE_RUNGS
        .into_iter()
        .find(|r| *r >= bps)
        .unwrap_or(BITRATE_RUNGS[4])
}

/// `caps` with its bitrate snapped. [ts:services/livetv-session.service.ts:335-337]
pub fn snapped(caps: &LiveCaps) -> LiveCaps {
    LiveCaps {
        max_bitrate_bps: caps.max_bitrate_bps.map(snap_bitrate),
        ..caps.clone()
    }
}

/// Transcoding reaches the first segment sooner, so it wins whenever encoding is free.
/// [ts:services/livetv-session.service.ts:695-704]
pub fn decide_mode(caps: &LiveCaps, fast_zap: Option<bool>, hw: HwAccel) -> LiveMode {
    if caps.direct_play {
        return LiveMode::Direct;
    }
    if caps.max_bitrate_bps.is_some() {
        return LiveMode::Transcode;
    }
    match fast_zap {
        Some(true) => LiveMode::Transcode,
        Some(false) => LiveMode::Remux,
        None if hw != HwAccel::None => LiveMode::Transcode,
        None => LiveMode::Remux,
    }
}

fn mode_name(m: LiveMode) -> &'static str {
    match m {
        LiveMode::Direct => "direct",
        LiveMode::Remux => "remux",
        LiveMode::Transcode => "transcode",
    }
}

/// Viewers share an upstream only when they would decode the same output.
/// [ts:services/livetv-session.service.ts:706-711]
pub fn session_key(channel_id: &str, mode: LiveMode, caps: &LiveCaps) -> String {
    let container = if caps.use_ts { "ts" } else { "fmp4" };
    let bitrate = js_string(caps.max_bitrate_bps.unwrap_or(0.0));
    format!("{channel_id}:{}:{container}:{bitrate}", mode_name(mode))
}

/// The requested mode (the key's) and the snapped caps: a direct request on a manifest is
/// packaged instead. `probe0` is upstream 0's, needed only for a direct request.
/// [ts:services/livetv-session.service.ts:333-358]
pub fn plan(
    caps: &LiveCaps,
    fast_zap: Option<bool>,
    hw: HwAccel,
    probe0: Option<&LiveProbe>,
) -> (LiveMode, LiveCaps) {
    let mut caps = snapped(caps);
    let mut mode = decide_mode(&caps, fast_zap, hw);
    if mode == LiveMode::Direct
        && is_manifest_container(probe0.and_then(|p| p.container.as_deref()))
    {
        caps.direct_play = false;
        mode = decide_mode(&caps, fast_zap, hw);
    }
    (mode, caps)
}

/// Only progressive H.264 survives a copy into fMP4 in every browser: a copied interlaced one
/// combs. [ts:services/livetv-session.service.ts:459-463]
pub fn effective_mode(mode: LiveMode, probed_video: Option<&str>, interlaced: bool) -> LiveMode {
    if mode == LiveMode::Remux && (probed_video != Some("h264") || interlaced) {
        LiveMode::Transcode
    } else {
        mode
    }
}

/// A failover upstream the running init cannot describe needs a fresh transcode.
/// [ts:services/livetv-session.service.ts:880-886]
pub fn forces_transcode(
    probed_video: Option<&str>,
    active_video: Option<&str>,
    interlaced: bool,
) -> bool {
    let codec = probed_video.unwrap_or("");
    codec != "h264" || interlaced || active_video.is_some_and(|a| a != codec)
}

/// ffprobe's `csv=p=0`: a stream row is its codec, its type, then (video) its pixel format and
/// field order (ffprobe's order, not `probe_args`'); the format row has no type, maybe commas.
/// [ts:services/livetv-session.service.ts:170-193]
pub fn parse_probe_output(stdout: &str) -> LiveProbe {
    let mut p = LiveProbe::default();
    // JS `trim()`: \s, which includes \r.
    for line in stdout.split('\n').map(|l| l.trim()) {
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split(',').collect();
        let Some(at) = parts.iter().position(|t| PROBE_STREAM_TYPES.contains(t)) else {
            p.container.get_or_insert_with(|| line.to_string());
            continue;
        };
        let kind = parts[at];
        if kind == "video" && p.video_codec.is_none() {
            p.video_codec = Some(parts[0].to_string());
            p.bit_depth = parts.get(at + 1).and_then(|f| pix_fmt_depth(f));
            p.field_order = parts.get(at + 2).map(|f| f.to_string());
        }
        if kind == "audio" && p.audio_codec.is_none() {
            p.audio_codec = Some(parts[0].to_string());
        }
    }
    p
}

/// A live run's stderr tail shows ffmpeg failing before any decode: the upstream could not be
/// opened or read up to its streams, or holds no video stream.
pub fn input_failed(stderr_tail: &[String]) -> bool {
    stderr_tail
        .iter()
        .any(|l| l.contains("Error opening input") || l.contains("matches no streams"))
}

/// A live run's stderr tail shows its video decoder failing a packet with another error than
/// invalid data: QSV refuses a stream so, and ffmpeg runs on without ever outputting a frame.
pub fn decoder_refused(stderr_tail: &[String]) -> bool {
    stderr_tail.iter().any(|l| {
        l.contains("[vist#")
            && l.contains("Error submitting packet to decoder")
            && !l.contains("Invalid data found when processing input")
    })
}

/// Unknown fails open: an unrecognised container is still worth a direct attempt.
/// [ts:services/livetv-session.service.ts:197-200]
pub fn is_manifest_container(container: Option<&str>) -> bool {
    container.is_some_and(|c| {
        c.split(',')
            .any(|n| MANIFEST_CONTAINERS.contains(&n.trim().to_lowercase().as_str()))
    })
}

/// An HLS playlist, as ffprobe names its demuxer in a `format_name` list.
pub fn is_hls_container(container: Option<&str>) -> bool {
    container.is_some_and(|c| {
        c.split(',')
            .any(|n| matches!(n.trim(), "hls" | "applehttp"))
    })
}

/// [ts:services/livetv-session.service.ts:964]
pub fn is_manifest_content_type(content_type: &str) -> bool {
    let ct = content_type.to_lowercase();
    MANIFEST_CONTENT_TYPES.iter().any(|t| ct.contains(t))
}

/// The first bytes are a playlist, after an optional UTF-8 BOM and leading whitespace within 16
/// bytes. [ts:services/livetv-session.service.ts:203-208]
pub fn is_manifest_payload(chunk: &[u8]) -> bool {
    let from = if chunk.starts_with(&[0xef, 0xbb, 0xbf]) {
        3
    } else {
        0
    };
    let head = &chunk[from.min(chunk.len())..(from + 16).min(chunk.len())];
    // latin1 `trimStart()`: ASCII whitespace plus NBSP (0xa0).
    let start = head
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r' | 0xa0))
        .unwrap_or(head.len());
    MANIFEST_SIGNATURES
        .iter()
        .any(|s| head[start..].starts_with(s))
}

/// `User-Agent` and `Referer` (any case) of an upstream's headers, then the rest in key order.
pub fn split_headers(
    headers: &BTreeMap<String, String>,
) -> (Option<String>, Option<String>, Vec<(String, String)>) {
    let (mut ua, mut referer, mut rest) = (None, None, vec![]);
    for (k, v) in headers {
        match k.to_ascii_lowercase().as_str() {
            "user-agent" => ua = Some(v.clone()),
            "referer" => referer = Some(v.clone()),
            _ => rest.push((k.clone(), v.clone())),
        }
    }
    (ua, referer, rest)
}

/// The codec probe of one upstream. [ts:services/livetv-session.service.ts:746-773]
pub fn probe_args(
    url: &str,
    headers: &BTreeMap<String, String>,
    vet_proxy: Option<&str>,
    cookies: Option<&str>,
) -> Vec<String> {
    let (ua, referer, rest) = split_headers(headers);
    let mut a: Vec<String> = [
        "-v",
        "error",
        "-analyzeduration",
        "3000000",
        "-probesize",
        "5000000",
        "-show_entries",
        "format=format_name:stream=codec_type,codec_name,pix_fmt,field_order",
        "-of",
        "csv=p=0",
    ]
    .map(String::from)
    .into();
    a.extend(vetted_input_args(vet_proxy));
    a.extend(http_header_args(ua.as_deref(), referer.as_deref(), &rest));
    a.extend(cookie_args(cookies));
    a.push(url.into());
    a
}

/// `-cookies`: the `CookieJar::handoff` of what a playlist's answer set.
pub fn cookie_args(cookies: Option<&str>) -> Vec<String> {
    cookies
        .filter(|c| !c.is_empty())
        .map_or(vec![], |c| vec!["-cookies".into(), c.into()])
}

/// The cookies the answers of one upstream fetch set, kept and sent as RFC 6265 says (section
/// 5.3 storage, 5.4 sending). No public suffix list: a `Domain` of one label, or on an IP host,
/// is only taken when it is the setting host. Times are unix seconds the caller reads.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CookieJar(Vec<Cookie>);

#[derive(Clone, Debug, PartialEq)]
struct Cookie {
    name: String,
    value: String,
    /// The setting host for a host-only cookie, else its `Domain`; lowercase, no port.
    domain: String,
    host_only: bool,
    /// The setting host as written, port included: what ffmpeg matches a `domain` against.
    written_host: String,
    path: String,
    secure: bool,
    expires: Option<i64>,
}

/// 9999-12-31T23:59:59Z, the latest expiry kept.
const COOKIE_MAX_EXPIRY: i64 = 253_402_300_799;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

impl CookieJar {
    /// Keeps a `Set-Cookie` value `url` answered with. One that is malformed, `Secure` over
    /// http, or names a `Domain` the host is not in is ignored; an expired one deletes its match.
    pub fn store(&mut self, set_cookie: &str, url: &str, now: i64) {
        let Some(t) = CookieUrl::parse(url) else {
            return;
        };
        let Some(c) = Cookie::parse(set_cookie, &t, now) else {
            return;
        };
        // RFC 6265bis 5.7: over http, a Secure cookie is neither replaced nor deleted.
        if !t.https
            && self.0.iter().any(|o| {
                o.secure
                    && o.name == c.name
                    && (domain_match(&o.domain, &c.domain) || domain_match(&c.domain, &o.domain))
                    && path_match(&c.path, &o.path)
            })
        {
            return;
        }
        self.0
            .retain(|o| !(o.name == c.name && o.domain == c.domain && o.path == c.path));
        if !c.expired(now) {
            self.0.push(c);
        }
    }

    /// The `Cookie` header of a request to `url`, longer paths first.
    pub fn header(&self, url: &str, now: i64) -> Option<String> {
        let t = CookieUrl::parse(url)?;
        let mut sent: Vec<&Cookie> = self.0.iter().filter(|c| c.sent_to(&t, now)).collect();
        sent.sort_by_key(|c| std::cmp::Reverse(c.path.len()));
        let pairs: Vec<String> = sent
            .iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect();
        (!pairs.is_empty()).then(|| pairs.join("; "))
    }

    /// `-cookies` lines for ffmpeg and ffprobe, each live cookie's scope spelled out: `Path`,
    /// `domain` (a host-only one's the host as written, port included), `Secure`, and `Expires`
    /// (`Max-Age` made absolute).
    pub fn handoff(&self, now: i64) -> Option<String> {
        let lines: Vec<String> = self
            .0
            .iter()
            .filter(|c| !c.expired(now))
            .map(|c| {
                let domain = if c.host_only {
                    &c.written_host
                } else {
                    &c.domain
                };
                let mut l = format!("{}={}; Path={}; domain={domain}", c.name, c.value, c.path);
                if c.secure {
                    l.push_str("; Secure");
                }
                if let Some(e) = c.expires {
                    l.push_str("; Expires=");
                    l.push_str(&http_date(e));
                }
                l
            })
            .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

/// What a cookie is matched on in an http(s) URL.
struct CookieUrl<'a> {
    https: bool,
    host: String,
    written_host: &'a str,
    path: &'a str,
}

impl<'a> CookieUrl<'a> {
    fn parse(url: &'a str) -> Option<Self> {
        let (scheme, rest) = url.split_once("://")?;
        let https = scheme.eq_ignore_ascii_case("https");
        if !https && !scheme.eq_ignore_ascii_case("http") {
            return None;
        }
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..end];
        let written_host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = match written_host.strip_prefix('[') {
            Some(v6) => &written_host[..v6.find(']')? + 2],
            None => written_host
                .rsplit_once(':')
                .map_or(written_host, |(h, _)| h),
        };
        if host.is_empty() {
            return None;
        }
        let tail = &rest[end..];
        Some(Self {
            https,
            host: host.to_ascii_lowercase(),
            written_host,
            path: &tail[..tail.find(['?', '#']).unwrap_or(tail.len())],
        })
    }
}

impl Cookie {
    /// RFC 6265 sections 5.2 and 5.3 for a `Set-Cookie` value `t` answered with.
    fn parse(set_cookie: &str, t: &CookieUrl, now: i64) -> Option<Self> {
        if set_cookie
            .bytes()
            .any(|b| (b < 0x20 && b != b'\t') || b == 0x7f)
        {
            return None;
        }
        let mut parts = set_cookie.split(';');
        let (name, value) = parts.next()?.split_once('=')?;
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() {
            return None;
        }
        let (mut domain, mut path, mut secure, mut expires, mut max_age) =
            (None, None, false, None, None);
        for a in parts {
            let (k, v) = a.split_once('=').unwrap_or((a, ""));
            let v = v.trim();
            match k.trim().to_ascii_lowercase().as_str() {
                "expires" => expires = cookie_date(v).or(expires),
                "max-age" => max_age = max_age_expiry(v, now).or(max_age),
                "domain" if !v.is_empty() => {
                    domain = Some(v.strip_prefix('.').unwrap_or(v).to_ascii_lowercase());
                }
                "path" => path = Some(v),
                "secure" => secure = true,
                _ => {}
            }
        }
        if secure && !t.https {
            return None;
        }
        let (domain, host_only) = match domain.filter(|d| !d.is_empty()) {
            None => (t.host.clone(), true),
            Some(d) if d.ends_with('.') => return None,
            Some(d) if d == t.host => {
                let host_only = !d.contains('.') || is_ip(&d);
                (d, host_only)
            }
            Some(d) if d.contains('.') && domain_match(&t.host, &d) => (d, false),
            Some(_) => return None,
        };
        let c = Self {
            name: name.into(),
            value: value.into(),
            domain,
            host_only,
            written_host: t.written_host.to_ascii_lowercase(),
            path: path
                .filter(|p| p.starts_with('/'))
                .map_or_else(|| default_path(t.path), str::to_string),
            secure,
            expires: max_age.or(expires).map(|e| e.min(COOKIE_MAX_EXPIRY)),
        };
        // A handoff line splits on `;` (ffmpeg's attributes): nothing may add one. Commas stay
        // legal in paths and hosts (`/i/x/,300,600,.csmil/`), not in a cookie-octet.
        let plain = |s: &str| !s.bytes().any(|b| b == b';' || b <= b' ' || b == 0x7f);
        let octets = |s: &str| plain(s) && !s.contains(',');
        (octets(&c.name)
            && octets(&c.value)
            && plain(&c.path)
            && plain(&c.domain)
            && plain(&c.written_host))
        .then_some(c)
    }

    fn sent_to(&self, t: &CookieUrl, now: i64) -> bool {
        let path = if t.path.starts_with('/') { t.path } else { "/" };
        let host = if self.host_only {
            t.host == self.domain
        } else {
            domain_match(&t.host, &self.domain)
        };
        host && path_match(path, &self.path) && (!self.secure || t.https) && !self.expired(now)
    }

    fn expired(&self, now: i64) -> bool {
        self.expires.is_some_and(|e| e <= now)
    }
}

fn is_ip(host: &str) -> bool {
    host.starts_with('[') || host.parse::<std::net::Ipv4Addr>().is_ok()
}

/// RFC 6265 5.1.3.
fn domain_match(host: &str, domain: &str) -> bool {
    host == domain || (!is_ip(host) && host.strip_suffix(domain).is_some_and(|h| h.ends_with('.')))
}

/// RFC 6265 5.1.4.
fn default_path(path: &str) -> String {
    match path.rfind('/') {
        Some(i) if i > 0 && path.starts_with('/') => path[..i].into(),
        _ => "/".into(),
    }
}

/// RFC 6265 5.1.4.
fn path_match(path: &str, cookie_path: &str) -> bool {
    path.strip_prefix(cookie_path)
        .is_some_and(|r| r.is_empty() || cookie_path.ends_with('/') || r.starts_with('/'))
}

/// RFC 6265 5.2.2: `None` ignores the attribute, a delta of 0 or less is already past.
fn max_age_expiry(v: &str, now: i64) -> Option<i64> {
    let digits = v.strip_prefix('-').unwrap_or(v);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if v.starts_with('-') || digits.bytes().all(|b| b == b'0') {
        return Some(i64::MIN);
    }
    Some(now.saturating_add(digits.parse().unwrap_or(i64::MAX)))
}

/// An RFC 6265 5.1.1 cookie-date as unix seconds.
fn cookie_date(s: &str) -> Option<i64> {
    let delimiter =
        |b: &u8| matches!(*b, 0x09 | 0x20..=0x2f | 0x3b..=0x40 | 0x5b..=0x60 | 0x7b..=0x7e);
    let (mut time, mut day, mut month, mut year) = (None, None, None, None);
    for tok in s.as_bytes().split(delimiter).filter(|t| !t.is_empty()) {
        if time.is_none()
            && let Some(t) = cookie_time(tok)
        {
            time = Some(t);
        } else if day.is_none()
            && let Some((d, _)) = lead_digits(tok, 1, 2)
        {
            day = Some(d);
        } else if month.is_none()
            && let Some(m) = MONTHS
                .iter()
                .position(|m| tok.len() >= 3 && tok[..3].eq_ignore_ascii_case(m.as_bytes()))
        {
            month = Some(m as u32 + 1);
        } else if year.is_none()
            && let Some((y, _)) = lead_digits(tok, 2, 4)
        {
            year = Some(y);
        }
    }
    let ((h, mi, se), d, m, mut y) = (time?, day?, month?, year?);
    if (70..=99).contains(&y) {
        y += 1900;
    } else if y <= 69 {
        y += 2000;
    }
    if y < 1601 || d < 1 || d > days_in_month(y, m) || h > 23 || mi > 59 || se > 59 {
        return None;
    }
    Some(days_from_civil(i64::from(y), m, d) * 86_400 + i64::from(h * 3600 + mi * 60 + se))
}

/// `hh:mm:ss`, each 1 or 2 digits, anything but a digit after.
fn cookie_time(tok: &[u8]) -> Option<(u32, u32, u32)> {
    let (h, r) = lead_digits(tok, 1, 2)?;
    let (m, r) = lead_digits(r.strip_prefix(b":")?, 1, 2)?;
    let (s, _) = lead_digits(r.strip_prefix(b":")?, 1, 2)?;
    Some((h, m, s))
}

/// The `min..=max` digits `tok` starts with, and what follows them.
fn lead_digits(tok: &[u8], min: usize, max: usize) -> Option<(u32, &[u8])> {
    let n = tok.iter().take_while(|b| b.is_ascii_digit()).count();
    if n < min || n > max {
        return None;
    }
    let v = tok[..n].iter().fold(0, |v, b| v * 10 + u32::from(b - b'0'));
    Some((v, &tok[n..]))
}

fn days_in_month(y: u32, m: u32) -> u32 {
    match m {
        2 if y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400)) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// Unix seconds as an IMF-fixdate (`Wed, 02 Dec 2026 10:00:00 GMT`), which ffmpeg reads.
fn http_date(secs: i64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{}, {d:02} {} {y:04} {:02}:{:02}:{:02} GMT",
        DAYS[days.rem_euclid(7) as usize],
        MONTHS[(m - 1) as usize],
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// A vetted input only speaks http(s), every request of it through the vetting proxy.
pub fn vetted_input_args(vet_proxy: Option<&str>) -> Vec<String> {
    vet_proxy.map_or(vec![], |p| {
        crate::strs(&[
            "-protocol_whitelist",
            "http,https,tcp,tls,crypto",
            "-http_proxy",
            p,
        ])
    })
}

/// `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `?token=` after every URI of ffmpeg's playlist: native players rarely send a header.
/// [ts:controllers/livetv.controller.ts:59-82]
pub fn with_token(raw: &str, token: Option<&str>) -> String {
    let Some(token) = token.filter(|t| !t.is_empty()) else {
        return raw.to_string();
    };
    let suffix = format!("?token={}", encode_uri_component(token));
    raw.split('\n')
        .map(|line| {
            if line.starts_with("#EXT-X-MAP") {
                // The first `URI="<1+ chars>"`, as `/URI="([^"]+)"/`.
                let end = line.match_indices("URI=\"").find_map(|(i, _)| {
                    let v = i + 5;
                    line[v..].find('"').filter(|j| *j > 0).map(|j| v + j)
                });
                return match end {
                    Some(end) => format!("{}{suffix}{}", &line[..end], &line[end..]),
                    None => line.to_string(),
                };
            }
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                line.to_string()
            } else {
                format!("{trimmed}{suffix}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The fMP4 init of a session's `run`: one name per run, a player keeps an init by its URL.
pub fn init_name(run: u32) -> String {
    match run {
        0 => "init.mp4".into(),
        n => format!("init-{n}.mp4"),
    }
}

/// `init.mp4`, `init-<digits>.mp4` [new] or `seg-<5+ ASCII digits>.(m4s|ts)`.
/// [ts:controllers/livetv.controller.ts:45-47]
pub fn is_segment_name(name: &str) -> bool {
    let run = name
        .strip_prefix("init-")
        .and_then(|r| r.strip_suffix(".mp4"));
    if name == "init.mp4"
        || run.is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
    {
        return true;
    }
    let Some(rest) = name.strip_prefix("seg-") else {
        return false;
    };
    let Some((digits, ext)) = rest.split_once('.') else {
        return false;
    };
    digits.len() >= 5 && digits.bytes().all(|b| b.is_ascii_digit()) && matches!(ext, "m4s" | "ts")
}

/// The `seg-N` number of a segment file.
pub fn segment_number(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("seg-")?;
    rest[..rest.find('.')?].parse().ok()
}

/// What a session's playlists have listed, each segment counted once by media sequence: the next
/// run numbers on from `next` and starts its timestamps at `seconds`, the listed duration. [new]
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Deserialize)]
pub struct Timeline {
    /// The media sequence number after the last counted segment.
    pub next: u64,
    pub seconds: f64,
}

impl Timeline {
    /// Counts the segments of `playlist` not counted yet.
    pub fn read(&mut self, playlist: &str) {
        let mut seq = 0;
        for line in playlist.lines() {
            if let Some(n) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                seq = n.trim().parse().unwrap_or(0);
            } else if let Some(d) = line.strip_prefix("#EXTINF:") {
                let d: f64 = d
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .parse()
                    .unwrap_or(0.0);
                if seq >= self.next {
                    self.seconds += d;
                    self.next = seq + 1;
                }
                seq += 1;
            }
        }
    }
}

/// ffmpeg's playlist with one `#EXT-X-MAP` per run: `inits` holds each run's first media sequence
/// and init, ascending. ffmpeg writes one map, the latest run's, for every listed segment. [new]
pub fn with_inits(raw: &str, inits: &[(u64, String)]) -> String {
    if inits.is_empty() {
        return raw.to_string();
    }
    let mut out = Vec::new();
    let (mut seq, mut mapped) = (0, None);
    for line in raw.split('\n') {
        if line.starts_with("#EXT-X-MAP") {
            continue;
        }
        if let Some(n) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = n.trim().parse().unwrap_or(0);
        } else if line.starts_with("#EXTINF:") {
            let init = inits.iter().rev().find(|(first, _)| *first <= seq);
            if let Some((_, init)) = init
                && mapped != Some(init)
            {
                out.push(format!("#EXT-X-MAP:URI=\"{init}\""));
                mapped = Some(init);
            }
            seq += 1;
        }
        out.push(line.to_string());
    }
    out.join("\n")
}

/// The upstream walk of a session: tries per upstream, round robin from the failed one.
/// [ts:services/livetv-session.service.ts:820-858,1087-1102]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failover {
    pub index: usize,
    pub failures: Vec<u32>,
    pub restarts: u32,
}

impl Failover {
    pub fn new(upstreams: usize) -> Self {
        Self {
            index: 0,
            failures: vec![0; upstreams],
            restarts: 0,
        }
    }

    /// The upstream to try next; `None` once every upstream is spent (the session ends).
    pub fn pick(&mut self) -> Option<usize> {
        let n = self.failures.len();
        if self
            .failures
            .iter()
            .all(|f| *f >= MAX_FAILURES_PER_UPSTREAM)
        {
            return None;
        }
        while self.failures[self.index % n] >= MAX_FAILURES_PER_UPSTREAM {
            self.index += 1;
        }
        Some(self.index % n)
    }

    /// The upstream `pick` gave failed, at startup or while running.
    pub fn failed(&mut self, upstream: usize) {
        self.failures[upstream] += 1;
        self.index += 1;
        self.restarts += 1;
    }
}

/// What the live run does to the stream, for QoE reports. [ts:services/livetv-session.service.ts:625-653]
pub fn qoe_pipeline(
    mode: LiveMode,
    hw: HwAccel,
    video_codec: Option<&str>,
    bitrate_bps: Option<f64>,
) -> QoePipeline {
    let transcode = mode == LiveMode::Transcode;
    QoePipeline {
        source: Some(QoeSource {
            codec: video_codec.map(String::from),
            width: None,
            height: None,
            hdr: None,
        }),
        output: transcode.then(|| QoeOutput {
            codec: Some("h264".into()),
            hdr: None,
            quality: None,
            bitrate: Some(bitrate_bps.unwrap_or(DEFAULT_TRANSCODE_BITRATE_BPS) as u32),
            requested: None,
        }),
        decode: None,
        encode: transcode.then(|| PipelineStage {
            hw: hw != HwAccel::None,
            kind: match hw {
                HwAccel::None => "cpu".into(),
                hw => serde_json::to_value(hw)
                    .ok()
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_default(),
            },
            name: Some(live_h264_encoder(hw)),
        }),
        tonemap: None,
        burn_in: None,
        crop: None,
        audio_transcode: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_input_failure_is_told_apart_from_a_decode_failure() {
        let tail = |t: &str| t.lines().map(String::from).collect::<Vec<_>>();
        // ffmpeg 8.1.2 with the live input options: refused, 404, silent, not media.
        for t in [
            "[in#0 @ 0x5c8a50796c40] Error opening input: Connection refused\n\
             Error opening input file http://127.0.0.1:18089/x.ts.\n\
             Error opening input files: Connection refused",
            "[http @ 0x6422b35d30c0] HTTP error 404 File not found\n\
             [in#0 @ 0x6422b2eb0140] Error opening input: Server returned 404 Not Found",
            "[in#0 @ 0x5c849fabdc40] Error opening input: Connection timed out",
            "[in#0 @ 0x5a23aed0d040] Error opening input: Invalid data found when processing input",
            // An upstream with no video stream.
            "Stream map '' matches no streams.\nTo ignore this, add a trailing '?' to the map.",
        ] {
            assert!(input_failed(&tail(t)), "{t}");
        }
        // 10-bit H.264 through h264_qsv: the input opened, the decoder failed.
        let decode = "[h264_qsv @ 0x63db92a13240] get_buffer() failed\n\
            [vist#0:0/h264 @ 0x63db9256f8c0] [dec:h264_qsv @ 0x63db92a17140] Decoding error: \
            Invalid argument\nConversion failed!";
        assert!(!input_failed(&tail(decode)));
        assert!(!input_failed(&[]));
    }

    #[test]
    fn each_run_has_an_init_name_the_segment_route_takes() {
        assert_eq!(init_name(0), "init.mp4");
        assert_eq!(init_name(2), "init-2.mp4");
        for n in [0, 1, 12] {
            assert!(is_segment_name(&init_name(n)), "{n}");
        }
        for bad in [
            "init-.mp4",
            "init-a.mp4",
            "init-1.mp4.tmp",
            "init-1",
            "../init-1.mp4",
        ] {
            assert!(!is_segment_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_decoder_refusing_the_stream_is_told_apart_from_damaged_data() {
        let tail = |t: &str| t.lines().map(String::from).collect::<Vec<_>>();
        // ffmpeg 8.1.2, 10-bit H.264 through h264_qsv on a live input: once per keyframe.
        let refused = "[h264_qsv @ 0x6020ab2dec80] Error querying IO surface: unsupported (-3)\n\
            [vist#0:0/h264 @ 0x6020a9ad85c0] [dec:h264_qsv @ 0x6020ab290740] Error submitting \
            packet to decoder: Function not implemented";
        assert!(decoder_refused(&tail(refused)));
        // A stream joined between two keyframes.
        let damaged = "[vist#0:0/h264 @ 0x55d0] [dec:h264 @ 0x55d1] Error submitting packet to \
            decoder: Invalid data found when processing input";
        assert!(!decoder_refused(&tail(damaged)));
        // An audio decoder's trouble says nothing about the GPU.
        let audio = "[aist#0:1/aac_latm @ 0x55d0] [dec:aac_latm @ 0x55d1] Error submitting packet \
            to decoder: Not yet implemented in FFmpeg, patches welcome";
        assert!(!decoder_refused(&tail(audio)));
        assert!(!decoder_refused(&[]));
    }

    #[test]
    fn a_probe_reads_the_field_order_and_bit_depth_of_the_video() {
        // ffprobe 6.1 and 9 on an interlaced H.264 TS: the program lists its streams again.
        let p = parse_probe_output(
            "h264,video,yuv420p,tt\naac,audio\n\nh264,video,yuv420p,tt\naac,audio\nmpegts\n",
        );
        assert_eq!(
            (
                p.video_codec.as_deref(),
                p.audio_codec.as_deref(),
                p.interlaced(),
                p.bit_depth
            ),
            (Some("h264"), Some("aac"), Some(true), None)
        );
        let p = parse_probe_output("mpegts\nhevc,video,yuv420p10le,progressive\n");
        assert_eq!((p.interlaced(), p.bit_depth), (Some(false), Some(10)));
        let wire = serde_json::to_value(&p).unwrap();
        assert_eq!(wire["fieldOrder"], "progressive");
        assert_eq!(wire["bitDepth"], 10);
        let p = parse_probe_output("h264,video\n");
        assert_eq!((p.interlaced(), p.bit_depth), (None, None));
        let p = parse_probe_output("h264,video,unknown,unknown\n");
        assert_eq!((p.interlaced(), p.bit_depth), (None, None));
        assert_eq!(
            effective_mode(LiveMode::Remux, Some("h264"), true),
            LiveMode::Transcode
        );
        assert_eq!(
            effective_mode(LiveMode::Remux, Some("h264"), false),
            LiveMode::Remux
        );
    }

    #[test]
    fn failover_walks_round_robin_and_ends() {
        let mut f = Failover::new(2);
        assert_eq!(f.pick(), Some(0));
        f.failed(0);
        assert_eq!(f.pick(), Some(1));
        f.failed(1);
        f.failed(0);
        assert_eq!(f.pick(), Some(1));
        f.failed(1);
        assert_eq!(f.pick(), None);
        assert_eq!(f.restarts, 4);
    }

    #[test]
    fn headers_split_case_insensitively() {
        let h = BTreeMap::from([
            ("referer".into(), "http://r/".into()),
            ("USER-AGENT".into(), "UA".into()),
            ("X-Token".into(), "t".into()),
        ]);
        assert_eq!(
            probe_args("http://u/", &h, None, None)[10..],
            [
                "-user_agent",
                "UA",
                "-headers",
                "Referer: http://r/\r\nX-Token: t\r\n",
                "http://u/"
            ]
        );
    }

    #[test]
    fn timeline_counts_each_listed_segment_once() {
        let mut t = Timeline::default();
        t.read("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2.000000,\nseg-00000.m4s\n#EXTINF:1.960000,\nseg-00001.m4s\n");
        assert_eq!((t.next, t.seconds), (2, 3.96));
        // The window slid and an appended run followed, after a discontinuity.
        t.read("#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-DISCONTINUITY\n#EXTINF:1.960000,\nseg-00001.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:2.000000,\n#EXT-X-PROGRAM-DATE-TIME:2026-11-27T17:13:34.600+0100\nseg-00002.m4s\n");
        assert_eq!(t.next, 3);
        assert!((t.seconds - 5.96).abs() < 1e-9, "{t:?}");
        // A playlist restarted at 0 adds nothing.
        t.read("#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2.000000,\nseg-00000.m4s\n");
        assert_eq!(t.next, 3);
    }

    /// 2026-12-02T00:00:00Z, a Wednesday.
    const NOW: i64 = 1_796_169_600;

    fn jar(set: &[(&str, &str)]) -> CookieJar {
        let mut j = CookieJar::default();
        for (c, url) in set {
            j.store(c, url, NOW);
        }
        j
    }

    #[test]
    fn a_host_only_cookie_goes_back_to_its_host_alone() {
        let j = jar(&[("tok=1", "https://cdn.example/live/master.m3u8")]);
        let to = |url: &str| j.header(url, NOW);
        assert_eq!(
            to("https://cdn.example/live/v.m3u8").as_deref(),
            Some("tok=1")
        );
        // RFC 6265 does not isolate cookies by port.
        assert_eq!(
            to("https://CDN.example:8443/live/x").as_deref(),
            Some("tok=1")
        );
        for other in [
            "https://a.cdn.example/live/x",
            "https://evilcdn.example/live/x",
            "https://example/live/x",
            "https://other.example/live/x",
        ] {
            assert_eq!(to(other), None, "{other}");
        }
    }

    #[test]
    fn a_domain_cookie_goes_to_its_domain_on_a_label_boundary() {
        let j = jar(&[("d=1; Domain=.CDN.example", "https://a.cdn.example/m")]);
        let to = |url: &str| j.header(url, NOW);
        for ok in [
            "https://cdn.example/x",
            "https://a.cdn.example/x",
            "https://b.a.cdn.example/x",
        ] {
            assert_eq!(to(ok).as_deref(), Some("d=1"), "{ok}");
        }
        for not in [
            "https://evilcdn.example/x",
            "https://example/x",
            "https://cdn.example.evil/x",
        ] {
            assert_eq!(to(not), None, "{not}");
        }
    }

    #[test]
    fn a_domain_the_setting_host_is_not_in_is_refused() {
        let j = jar(&[
            ("a=1; Domain=other.example", "https://cdn.example/m"),
            ("b=1; Domain=a.cdn.example", "https://cdn.example/m"),
            ("c=1; Domain=example", "https://cdn.example/m"),
            ("d=1; Domain=com", "https://cdn.example/m"),
            ("e=1; Domain=0.0.1", "http://127.0.0.1/m"),
        ]);
        assert_eq!(j, CookieJar::default());
    }

    #[test]
    fn a_domain_naming_a_single_label_or_ip_host_is_host_only() {
        let j = jar(&[
            ("a=1; Domain=localhost", "http://localhost:8080/m"),
            ("b=1; Domain=127.0.0.1", "http://127.0.0.1/m"),
        ]);
        assert_eq!(j.header("http://localhost/x", NOW).as_deref(), Some("a=1"));
        assert_eq!(j.header("http://a.localhost/x", NOW), None);
        assert_eq!(
            j.header("http://127.0.0.1:81/x", NOW).as_deref(),
            Some("b=1")
        );
    }

    #[test]
    fn a_cookie_goes_to_its_path_and_below_it() {
        let j = jar(&[
            ("dir=1", "https://h.example/live/ch1/master.m3u8"),
            ("root=1; Path=/", "https://h.example/a"),
            ("rel=1; Path=rel", "https://h.example/live/ch1/x"),
            ("slash=1; Path=/live/", "https://h.example/x"),
        ]);
        let to = |p: &str| j.header(&format!("https://h.example{p}"), NOW);
        assert_eq!(
            to("/live/ch1/seg.ts?x=1").as_deref(),
            Some("dir=1; rel=1; slash=1; root=1")
        );
        assert_eq!(
            to("/live/ch1").as_deref(),
            Some("dir=1; rel=1; slash=1; root=1")
        );
        assert_eq!(to("/live/ch10/x").as_deref(), Some("slash=1; root=1"));
        assert_eq!(to("/LIVE/ch1/x").as_deref(), Some("root=1"));
        assert_eq!(to("/live").as_deref(), Some("root=1"));
        assert_eq!(to("?q").as_deref(), Some("root=1"));
        assert_eq!(default_path("/a"), "/");
        assert_eq!(default_path(""), "/");
        assert_eq!(default_path("/a/b/c"), "/a/b");
    }

    #[test]
    fn a_secure_cookie_travels_over_https_only() {
        let j = jar(&[
            ("s=1; Secure; Path=/", "https://h.example/m"),
            ("p=1; Path=/", "https://h.example/m"),
            ("over_http=1; Secure", "http://h.example/m"),
        ]);
        assert_eq!(
            j.header("https://h.example/x", NOW).as_deref(),
            Some("s=1; p=1")
        );
        assert_eq!(j.header("http://h.example/x", NOW).as_deref(), Some("p=1"));
        assert_eq!(j.header("ftp://h.example/x", NOW), None);
    }

    #[test]
    fn an_expired_cookie_is_not_kept_and_deletes_its_match() {
        let h = "https://h.example/";
        let mut j = jar(&[
            ("old=1; Expires=Thu, 01 Jan 2026 00:00:00 GMT", h),
            ("new=1; Expires=Fri, 01 Jan 2027 00:00:00 GMT", h),
            ("gone=1; Max-Age=0", h),
            ("neg=1; Max-Age=-5", h),
            // Max-Age wins over Expires, both ways.
            ("ma=1; Max-Age=60; Expires=Thu, 01 Jan 2026 00:00:00 GMT", h),
            ("ex=1; Expires=Fri, 01 Jan 2027 00:00:00 GMT; Max-Age=0", h),
            ("bad=1; Max-Age=1x", h),
        ]);
        assert_eq!(j.header(h, NOW).as_deref(), Some("new=1; ma=1; bad=1"));
        assert_eq!(j.header(h, NOW + 60).as_deref(), Some("new=1; bad=1"));
        j.store("new=2; Path=/", "https://h.example/a", NOW);
        assert_eq!(j.header(h, NOW).as_deref(), Some("ma=1; bad=1; new=2"));
        j.store("new=3; Max-Age=0", h, NOW);
        assert_eq!(j.header(h, NOW).as_deref(), Some("ma=1; bad=1"));
        // A Domain cookie and a host-only one of one name and path are one cookie.
        j.store("bad=2; Domain=h.example", h, NOW);
        assert_eq!(j.header(h, NOW).as_deref(), Some("ma=1; bad=2"));
        assert_eq!(
            j.header("https://a.h.example/", NOW).as_deref(),
            Some("bad=2")
        );
    }

    #[test]
    fn cookie_dates_are_read_as_rfc_6265_says() {
        assert_eq!(
            cookie_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(
            cookie_date("Sunday, 06-Nov-94 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(cookie_date("Sun Nov  6 08:49:37 1994"), Some(784_111_777));
        assert_eq!(
            cookie_date("Thu, 01-Jan-69 00:00:00 GMT"),
            Some(3_124_224_000)
        );
        assert_eq!(cookie_date("1 jan 1970 0:0:0"), Some(0));
        assert_eq!(cookie_date("Wed, 02 Dec 2026 00:00:00 GMT"), Some(NOW));
        assert_eq!(
            cookie_date("Thu, 29 Feb 2024 23:59:59 GMT"),
            Some(1_709_251_199)
        );
        for bad in [
            "Sat, 29 Feb 2025 00:00:00 GMT",
            "Wed, 02 Dec 2026 24:00:00 GMT",
            "Wed, 02 Dec 1600 00:00:00 GMT",
            "Wed, 02 Dec 2026",
            "Wed, 002 Dec 2026 00:00:00 GMT",
            "",
        ] {
            assert_eq!(cookie_date(bad), None, "{bad}");
        }
        assert_eq!(http_date(NOW), "Wed, 02 Dec 2026 00:00:00 GMT");
        assert_eq!(http_date(784_111_777), "Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(
            http_date(COOKIE_MAX_EXPIRY),
            "Fri, 31 Dec 9999 23:59:59 GMT"
        );
        for t in [0, 784_111_777, 951_782_400, NOW, COOKIE_MAX_EXPIRY] {
            assert_eq!(cookie_date(&http_date(t)), Some(t));
        }
    }

    #[test]
    fn a_malformed_set_cookie_is_ignored() {
        let j = jar(&[
            ("noequals", "https://h.example/"),
            ("=v", "https://h.example/"),
            ("a=1\nb=2; Domain=other.example", "https://h.example/"),
            ("a=1", "file:///etc/x"),
            ("a=1", "https:///x"),
        ]);
        assert_eq!(j, CookieJar::default());
        let j = jar(&[(" sp = ab ;Path=/;; secure ", "https://u:p@h.example?x")]);
        assert_eq!(
            j.header("https://h.example/", NOW).as_deref(),
            Some("sp=ab")
        );
        assert_eq!(j.header("http://h.example/", NOW), None);
    }

    #[test]
    fn a_cookie_that_could_add_a_handoff_attribute_is_refused() {
        let j = jar(&[
            ("a=1", "https://h.example/a;expires=X/b/m.m3u8"),
            ("b=1; Path=/", "http://h;x.example/m"),
            ("c=1 2", "https://h.example/"),
            ("d=1,2", "https://h.example/"),
            ("e,f=1", "https://h.example/"),
            ("g=1; Path=/a b", "https://h.example/"),
        ]);
        assert_eq!(j, CookieJar::default());
        // Commas are ffmpeg-safe in a path (it splits attributes on `;` only).
        let csmil = "https://cdn.example/i/ch/,300,600,.mp4.csmil";
        let j = jar(&[("tok=1", &format!("{csmil}/master.m3u8"))]);
        assert_eq!(
            j.handoff(NOW).as_deref(),
            Some("tok=1; Path=/i/ch/,300,600,.mp4.csmil; domain=cdn.example")
        );
        assert_eq!(
            j.header(&format!("{csmil}/index_0.m3u8"), NOW).as_deref(),
            Some("tok=1")
        );
    }

    #[test]
    fn a_domain_ending_with_a_dot_is_refused() {
        let j = jar(&[
            ("a=1; Domain=com.", "https://evil.com./m"),
            ("b=1; Domain=evil.com.", "https://evil.com./m"),
            ("c=1", "https://h.example./m"),
        ]);
        assert_eq!(j.header("https://x.com./", NOW), None);
        assert_eq!(j.header("https://evil.com./", NOW), None);
        assert_eq!(j.header("https://h.example./", NOW).as_deref(), Some("c=1"));
        assert_eq!(j.header("https://h.example/", NOW), None);
        assert_eq!(j.header("https://a.h.example./", NOW), None);
    }

    #[test]
    fn http_neither_replaces_nor_deletes_a_secure_cookie() {
        let mut j = jar(&[("s=1; Secure; Path=/", "https://h.example/")]);
        j.store("s=evil; Path=/", "http://h.example/", NOW);
        j.store("s=evil; Path=/live", "http://h.example/", NOW);
        j.store("s=gone; Max-Age=0; Path=/", "http://h.example/", NOW);
        j.store(
            "s=evil; Domain=h.example; Path=/",
            "http://a.h.example/",
            NOW,
        );
        assert_eq!(
            j.header("https://h.example/live", NOW).as_deref(),
            Some("s=1")
        );
        // Another name over http is kept, the same one over https replaces it.
        j.store("o=1; Path=/", "http://h.example/", NOW);
        j.store("s=2; Secure; Path=/", "https://h.example/", NOW);
        assert_eq!(
            j.header("https://h.example/", NOW).as_deref(),
            Some("o=1; s=2")
        );
    }

    #[test]
    fn ipv6_hosts_empty_or_ported_domains_and_attribute_names() {
        let j = jar(&[
            ("v6=1; Path=/", "http://[::1]:8080/m"),
            ("v6d=1; Domain=[::1]; Path=/", "http://[::1]/m"),
            ("empty=1; Domain=; Path=/", "https://h.example/m"),
            ("dot=1; Domain=.; Path=/", "https://h.example/m"),
            (
                "port=1; Domain=h.example:443; Path=/",
                "https://h.example/m",
            ),
            ("domain=evil.example; Path=/", "https://h.example/m"),
            ("path=/x; Path=/", "https://h.example/m"),
        ]);
        assert_eq!(
            j.header("http://[::1]/x", NOW).as_deref(),
            Some("v6=1; v6d=1")
        );
        assert_eq!(j.header("http://[::2]/x", NOW), None);
        assert_eq!(
            j.header("https://h.example/", NOW).as_deref(),
            Some("empty=1; dot=1; domain=evil.example; path=/x")
        );
        assert_eq!(j.header("https://a.h.example/", NOW), None);
        assert_eq!(j.header("https://evil.example/", NOW), None);
        // The scope attributes follow the name, so a parser keeping the last `domain` or
        // `path` gets the engine's.
        assert_eq!(
            j.handoff(NOW).unwrap().lines().collect::<Vec<_>>(),
            [
                "v6=1; Path=/; domain=[::1]:8080",
                "v6d=1; Path=/; domain=[::1]",
                "empty=1; Path=/; domain=h.example",
                "dot=1; Path=/; domain=h.example",
                "domain=evil.example; Path=/; domain=h.example",
                "path=/x; Path=/; domain=h.example",
            ]
        );
    }

    #[test]
    fn a_redirect_chain_across_hosts_sends_each_hop_what_is_its_own() {
        let mut j = CookieJar::default();
        j.store("a=1; Path=/", "https://a.example/start", NOW);
        j.store(
            "p=1; Domain=provider.example; Path=/",
            "https://a.provider.example/x",
            NOW,
        );
        // A hop to another host gets none of them.
        assert_eq!(j.header("https://b.example/next", NOW), None);
        j.store("b=1; Path=/", "https://b.example/next", NOW);
        assert_eq!(j.header("https://b.example/x", NOW).as_deref(), Some("b=1"));
        assert_eq!(
            j.header("https://cdn.provider.example/x", NOW).as_deref(),
            Some("p=1")
        );
        assert_eq!(j.header("https://a.example/x", NOW).as_deref(), Some("a=1"));
        assert_eq!(j.header("http://a.example/x", NOW).as_deref(), Some("a=1"));
    }

    #[test]
    fn ffmpeg_is_handed_live_cookies_with_their_scope_spelled_out() {
        let j = jar(&[
            ("tok=1; Path=/", "http://127.0.0.1:8796/c/master.m3u8"),
            (
                "d=2; Domain=.cdn.example; Secure",
                "https://a.cdn.example/live/m",
            ),
            (
                "m=3; Max-Age=60; Path=/x",
                "https://User@CDN.example:8443/x",
            ),
            (
                "e=4; Expires=Fri, 01 Jan 2027 00:00:00 GMT",
                "https://cdn.example/a/b",
            ),
            (
                "old=5; Expires=Thu, 01 Jan 2026 00:00:00 GMT",
                "https://cdn.example/",
            ),
        ]);
        let lines = j.handoff(NOW).unwrap();
        assert_eq!(
            lines.lines().collect::<Vec<_>>(),
            [
                "tok=1; Path=/; domain=127.0.0.1:8796",
                "d=2; Path=/live; domain=cdn.example; Secure",
                "m=3; Path=/x; domain=cdn.example:8443; Expires=Wed, 02 Dec 2026 00:01:00 GMT",
                "e=4; Path=/a; domain=cdn.example; Expires=Fri, 01 Jan 2027 00:00:00 GMT",
            ]
        );
        // The Max-Age one ran out.
        assert_eq!(j.handoff(NOW + 60).unwrap().lines().count(), 3);
        assert_eq!(CookieJar::default().handoff(NOW), None);
        let a = probe_args("http://u/", &BTreeMap::new(), None, Some(&lines));
        assert_eq!(a[a.len() - 3..], ["-cookies", lines.as_str(), "http://u/"]);
        let a = probe_args("http://u/", &BTreeMap::new(), None, None);
        assert!(!a.iter().any(|a| a == "-cookies"));
    }

    #[test]
    fn hls_is_told_from_other_containers() {
        assert!(is_hls_container(Some("hls")));
        assert!(is_hls_container(Some("applehttp")));
        assert!(!is_hls_container(Some("mpegts")));
        assert!(!is_hls_container(Some("dash")));
        assert!(!is_hls_container(None));
    }

    #[test]
    fn with_inits_maps_each_run_to_its_own_init() {
        let raw = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init-2.mp4\"\n\
                   #EXTINF:2.000000,\nseg-00004.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:2.000000,\nseg-00005.m4s\n\
                   #EXTINF:2.000000,\nseg-00006.m4s\n";
        let inits = [
            (0, "init.mp4".to_string()),
            (3, "init-1.mp4".to_string()),
            (5, "init-2.mp4".to_string()),
        ];
        assert_eq!(
            with_inits(raw, &inits),
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init-1.mp4\"\n\
             #EXTINF:2.000000,\nseg-00004.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init-2.mp4\"\n\
             #EXTINF:2.000000,\nseg-00005.m4s\n#EXTINF:2.000000,\nseg-00006.m4s\n"
        );
        assert_eq!(with_inits(raw, &[]), raw);
    }

    #[test]
    fn qoe_pipeline_names_the_backend_encoder() {
        let p = qoe_pipeline(LiveMode::Transcode, HwAccel::Vaapi, Some("hevc"), None);
        let e = p.encode.unwrap();
        assert_eq!((e.hw, e.kind.as_str()), (true, "vaapi"));
        assert_eq!(e.name.as_deref(), Some("h264_vaapi"));
        assert_eq!(p.output.unwrap().bitrate, Some(4_000_000));
        assert!(
            qoe_pipeline(LiveMode::Remux, HwAccel::None, None, None)
                .encode
                .is_none()
        );
    }
}
