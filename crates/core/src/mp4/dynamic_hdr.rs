//! HDR10+ and Dolby Vision RPUs carried from a source's samples to its re-encode, frame by frame
//! (`docs/spec/mp4.md`, Dynamic HDR). Both streams come as ffmpeg's fragmented MP4.
use super::Mp4Error;
use super::boxes::{boxes, find_box, u32_at};
use super::dovi::{
    ConvertedFragment, NAL_EL, NAL_RPU, dv8_init, err, hevc_nal_length_size, nal_type, nals,
    put_nal, rewrite_fragment, rpu_to_81,
};
use super::timeline::{get, parse_init_tracks, read_init_edits, read_tfdt, trun_samples};

/// `-video_track_timescale` of both streams: their display times compare tick for tick.
pub const PIPE_TIMESCALE: u32 = 90_000;
const NAL_SEI_PREFIX: u8 = 39;
/// First non-VCL type; the slices are below.
const NAL_VPS: u8 = 32;
/// End of sequence and of bitstream: nothing of the frame follows them.
const NAL_END: [u8; 2] = [36, 37];
const SEI_T35: usize = 4;
/// ITU-T T.35 header of SMPTE ST 2094-40: United States, Samsung, oriented code 1, application 4.
const HDR10_PLUS_T35: [u8; 6] = [0xb5, 0x00, 0x3c, 0x00, 0x01, 0x04];

/// The Dolby Vision configuration of the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dovi {
    pub level: u32,
    pub compat: u8,
    /// Profile 7 source: its RPUs become profile 8.1.
    pub to_81: bool,
}

/// The per-frame metadata a source carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DynamicHdr {
    pub dovi: Option<Dovi>,
    pub hdr10_plus: bool,
}

/// One frame's metadata: an RPU NAL and an ST 2094-40 message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameHdr {
    pub rpu: Option<Vec<u8>>,
    pub hdr10_plus: Option<Vec<u8>>,
}

/// The single video track of a piped stream, from its `moov`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipeTrack {
    id: u32,
    nal_len: usize,
    /// Media time of display time 0.
    edit: i64,
}

/// The display time of each sample of a fragment, in decode order, and the decode time after it.
type Times = (Vec<i64>, i64);

impl PipeTrack {
    pub fn parse(moov: &[u8]) -> Result<Self, Mp4Error> {
        let (id, _) = *parse_init_tracks(moov)?
            .iter()
            .find(|(_, t)| t.is_video && t.timescale == PIPE_TIMESCALE)
            .ok_or_else(|| err("no video track in the piped stream"))?;
        let edit = get(&read_init_edits(moov)?, id).unwrap_or(0);
        Ok(Self {
            id,
            nal_len: hevc_nal_length_size(moov).ok_or_else(|| err("no hvcC"))?,
            edit: i64::try_from(edit).map_err(|_| Mp4Error::OutOfRange)?,
        })
    }

    /// Last display time of a fragment.
    pub fn last_pts(&self, moof: &[u8]) -> Result<Option<i64>, Mp4Error> {
        Ok(self.times(moof)?.0.into_iter().max())
    }

    fn times(&self, moof: &[u8]) -> Result<Times, Mp4Error> {
        let (mut pts, mut end) = (vec![], i64::MIN);
        let head = if u32_at(moof, 0)? == 1 { 16 } else { 8 };
        for traf in boxes(moof, head, moof.len()).filter(|b| &b.kind == b"traf") {
            let tfhd = find_box(moof, traf.payload_start, traf.end(), b"tfhd")
                .ok_or_else(|| err("no tfhd"))?;
            if u32_at(moof, tfhd.payload_start + 4)? != self.id {
                continue;
            }
            let start = read_tfdt(moof, &traf)?.ok_or_else(|| err("no tfdt"))?.value;
            let mut dts = i64::try_from(start).map_err(|_| Mp4Error::OutOfRange)? - self.edit;
            for s in trun_samples(moof, &traf, 0)? {
                pts.push(dts + i64::from(s.cts.unwrap_or(0)));
                dts += i64::from(s.duration);
            }
            end = dts;
        }
        Ok((pts, end))
    }
}

/// The metadata of each source frame of a fragment (`mdat` is the payload), by display time, and
/// the decode time reached: every frame displayed before it has been read.
pub fn read_samples(
    track: &PipeTrack,
    moof: &[u8],
    mdat: &[u8],
    hdr: &DynamicHdr,
) -> Result<(Vec<(i64, FrameHdr)>, i64), Mp4Error> {
    let (pts, end) = track.times(moof)?;
    let mut frames = Vec::with_capacity(pts.len());
    each_sample(track, moof, mdat, |s| {
        frames.push(extract(s, track.nal_len, hdr)?);
        Ok(vec![])
    })?;
    Ok((pts.into_iter().zip(frames).collect(), end))
}

/// An encoded fragment with the metadata `find` gives for each frame's display time.
pub fn inject_fragment(
    track: &PipeTrack,
    moof: &[u8],
    mdat: &[u8],
    mut find: impl FnMut(i64) -> Result<FrameHdr, Mp4Error>,
) -> Result<ConvertedFragment, Mp4Error> {
    let mut pts = track.times(moof)?.0.into_iter();
    each_sample(track, moof, mdat, |s| {
        let at = pts.next().ok_or(Mp4Error::OutOfRange)?;
        inject(s, track.nal_len, &find(at)?)
    })
}

fn each_sample(
    track: &PipeTrack,
    moof: &[u8],
    mdat: &[u8],
    convert: impl FnMut(&[u8]) -> Result<Vec<u8>, Mp4Error>,
) -> Result<ConvertedFragment, Mp4Error> {
    let mut at = 0;
    rewrite_fragment(
        moof,
        8,
        mdat.len() as u64,
        track.nal_len,
        track.id,
        |n| {
            let s = mdat.get(at..at + n).ok_or(Mp4Error::OutOfRange)?.to_vec();
            at += n;
            Ok(s)
        },
        convert,
    )?
    .ok_or_else(|| err("a fragment without the video track"))
}

impl DynamicHdr {
    /// The encoded stream's `moov`, with the Dolby Vision configuration of the output.
    pub fn init(&self, moov: &[u8]) -> Result<Vec<u8>, Mp4Error> {
        match self.dovi {
            Some(d) => dv8_init(moov, d.level, d.compat),
            None => Ok(moov.to_vec()),
        }
    }

    /// What `f` misses of the metadata every frame must have.
    pub fn missing(&self, f: &FrameHdr) -> Option<&'static str> {
        if self.dovi.is_some() && f.rpu.is_none() {
            Some("Dolby Vision")
        } else if self.hdr10_plus && f.hdr10_plus.is_none() {
            Some("HDR10+")
        } else {
            None
        }
    }
}

fn extract(sample: &[u8], nal_len: usize, hdr: &DynamicHdr) -> Result<FrameHdr, Mp4Error> {
    let mut f = FrameHdr::default();
    for nal in nals(sample, nal_len) {
        let nal = nal?;
        match (nal_type(nal), hdr.dovi) {
            (Some(NAL_RPU), Some(d)) => {
                f.rpu = Some(if d.to_81 {
                    rpu_to_81(nal)?
                } else {
                    nal.to_vec()
                });
            }
            (Some(NAL_SEI_PREFIX), _) if hdr.hdr10_plus && f.hdr10_plus.is_none() => {
                f.hdr10_plus = hdr10_plus_message(nal);
            }
            _ => {}
        }
    }
    Ok(f)
}

/// `sample` with `hdr` in place: the HDR10+ message before the first slice, unless the encoder
/// wrote its own, and the RPU last, instead of any other.
fn inject(sample: &[u8], nal_len: usize, hdr: &FrameHdr) -> Result<Vec<u8>, Mp4Error> {
    let mut out = Vec::with_capacity(sample.len() + 1024);
    let mut message = hdr.hdr10_plus.as_deref();
    let mut rpu = hdr.rpu.as_deref();
    for nal in nals(sample, nal_len) {
        let nal = nal?;
        let kind = nal_type(nal).ok_or_else(|| err("empty NAL"))?;
        if matches!(kind, NAL_RPU | NAL_EL) {
            continue;
        }
        if kind == NAL_SEI_PREFIX && hdr10_plus_message(nal).is_some() {
            message = None;
        }
        if kind < NAL_VPS
            && let Some(m) = message.take()
        {
            // The SEI belongs to the slice's temporal layer.
            let layer = *nal.get(1).ok_or_else(|| err("truncated NAL header"))?;
            put_nal(&mut out, &sei_nal(m, layer), nal_len)?;
        }
        if NAL_END.contains(&kind)
            && let Some(r) = rpu.take()
        {
            put_nal(&mut out, r, nal_len)?;
        }
        put_nal(&mut out, nal, nal_len)?;
    }
    if let Some(r) = rpu {
        put_nal(&mut out, r, nal_len)?;
    }
    Ok(out)
}

/// The ST 2094-40 payload of an SEI NAL.
fn hdr10_plus_message(nal: &[u8]) -> Option<Vec<u8>> {
    let rbsp = unescape(nal.get(2..)?);
    let mut at = 0;
    // The last byte is the trailing bits.
    while at + 1 < rbsp.len() {
        let kind = ff_coded(&rbsp, &mut at)?;
        let size = ff_coded(&rbsp, &mut at)?;
        let payload = rbsp.get(at..at + size)?;
        if kind == SEI_T35 && payload.starts_with(&HDR10_PLUS_T35) {
            return Some(payload.to_vec());
        }
        at += size;
    }
    None
}

fn ff_coded(b: &[u8], at: &mut usize) -> Option<usize> {
    let mut n = 0;
    loop {
        let v = *b.get(*at)?;
        *at += 1;
        n += usize::from(v);
        if v != 0xff {
            return Some(n);
        }
    }
}

fn sei_nal(payload: &[u8], layer: u8) -> Vec<u8> {
    let mut rbsp = vec![SEI_T35 as u8];
    rbsp.extend(std::iter::repeat_n(0xff, payload.len() / 255));
    rbsp.push((payload.len() % 255) as u8);
    rbsp.extend_from_slice(payload);
    rbsp.push(0x80);
    let mut nal = vec![NAL_SEI_PREFIX << 1, layer];
    let mut zeros = 0;
    for b in rbsp {
        if zeros == 2 && b <= 3 {
            nal.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        nal.push(b);
    }
    nal
}

/// `b` without its emulation prevention bytes.
fn unescape(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut zeros = 0;
    for &v in b {
        if zeros == 2 && v == 3 {
            zeros = 0;
            continue;
        }
        zeros = if v == 0 { zeros + 1 } else { 0 };
        out.push(v);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLICE: [u8; 4] = [0x26, 0x01, 0xaf, 0x00];
    const RPU: [u8; 4] = [0x7c, 0x01, 0x19, 0x08];

    fn sample(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = vec![];
        for n in nals {
            put_nal(&mut out, n, 4).unwrap();
        }
        out
    }

    /// A message with zero runs, longer than one size byte can say.
    fn message(tag: u8) -> Vec<u8> {
        let mut m = HDR10_PLUS_T35.to_vec();
        m.extend([0, 0, 0, 0, 1, 0, 0, 3, tag]);
        m.resize(300, 0);
        m
    }

    fn both() -> DynamicHdr {
        DynamicHdr {
            dovi: Some(Dovi {
                level: 6,
                compat: 1,
                to_81: false,
            }),
            hdr10_plus: true,
        }
    }

    #[test]
    fn a_frame_gets_back_exactly_what_its_source_carried() {
        let sei = sei_nal(&message(7), 1);
        // No start code can appear in the message once escaped.
        assert!(
            sei.windows(3)
                .all(|w| w[0] != 0 || w[1] != 0 || w[2] > 2 || w[2] == 3)
        );
        let f = extract(&sample(&[&sei, &SLICE, &RPU]), 4, &both()).unwrap();
        assert_eq!(f.hdr10_plus, Some(message(7)));
        assert_eq!(f.rpu.as_deref(), Some(&RPU[..]));
        assert_eq!(both().missing(&f), None);
        let pps = [0x44, 0x01, 0xc0];
        let slice = [0x02, 0x03, 0xd0];
        let out = inject(&sample(&[&pps, &slice, &slice]), 4, &f).unwrap();
        let sei = sei_nal(&message(7), 3);
        assert_eq!(out, sample(&[&pps, &sei, &slice, &slice, &RPU]));
        assert_eq!(extract(&out, 4, &both()).unwrap(), f);
    }

    #[test]
    fn an_encoders_own_metadata_is_never_doubled() {
        let f = FrameHdr {
            rpu: Some(RPU.to_vec()),
            hdr10_plus: Some(message(1)),
        };
        let own = sei_nal(&message(1), 1);
        let end = [NAL_END[0] << 1, 1];
        let encoded = sample(&[&own, &SLICE, &[0x7c, 0x01, 9], &[0x7e, 0x01, 9], &end]);
        let out = inject(&encoded, 4, &f).unwrap();
        assert_eq!(out, sample(&[&own, &SLICE, &RPU, &end]));
    }

    #[test]
    fn a_frame_without_its_metadata_is_told() {
        // Another T.35 message (closed captions) is not HDR10+.
        let captions = sei_nal(&[0xb5, 0x00, 0x31, 0x47, 0x41, 0x39, 0x34], 1);
        let f = extract(&sample(&[&captions, &SLICE]), 4, &both()).unwrap();
        assert_eq!(both().missing(&f), Some("Dolby Vision"));
        let plus = DynamicHdr {
            dovi: None,
            hdr10_plus: true,
        };
        assert_eq!(plus.missing(&f), Some("HDR10+"));
        assert!(extract(&[0, 0, 0, 9, 1], 4, &both()).is_err());
    }
}
