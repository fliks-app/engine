//! P7 MEL to profile 8.1 on the copy path: the enhancement layer goes, each RPU is converted
//! (`docs/spec/mp4.md`, Dolby Vision).
use super::Mp4Error;
use super::boxes::{boxes, find_box, make_box};
use super::timeline::{
    TRUN_DATA_OFFSET, TRUN_SAMPLE_CTS, TRUN_SAMPLE_DURATION, TRUN_SAMPLE_FLAGS, TRUN_SAMPLE_SIZE,
    trun_samples,
};
use dolby_vision::rpu::{ConversionMode, dovi_rpu::DoviRpu};

const NAL_RPU: u8 = 62;
const NAL_EL: u8 = 63;
const HEVC_ENTRIES: [&[u8; 4]; 4] = [b"hvc1", b"hev1", b"dvh1", b"dvhe"];
/// Fixed part of a visual sample entry before its child boxes.
const VISUAL_ENTRY_HEAD: usize = 78;

fn err(m: &str) -> Mp4Error {
    Mp4Error::Msg(m.into())
}

/// One length-prefixed sample without its enhancement layer, every RPU as profile 8.1.
fn convert_sample(sample: &[u8], nal_len: usize) -> Result<Vec<u8>, Mp4Error> {
    let mut out = Vec::with_capacity(sample.len());
    let mut at = 0;
    while at < sample.len() {
        let head = sample
            .get(at..at + nal_len)
            .ok_or_else(|| err("truncated NAL length"))?;
        let len = head.iter().fold(0usize, |n, b| (n << 8) | usize::from(*b));
        let nal = sample
            .get(at + nal_len..at + nal_len + len)
            .ok_or_else(|| err("truncated NAL"))?;
        at += nal_len + len;
        match nal.first().map(|b| (b >> 1) & 0x3f) {
            Some(NAL_EL) => {}
            Some(NAL_RPU) => {
                let mut rpu =
                    DoviRpu::parse_unspec62_nalu(nal).map_err(|e| Mp4Error::Msg(e.to_string()))?;
                rpu.convert_with_mode(ConversionMode::To81)
                    .map_err(|e| Mp4Error::Msg(e.to_string()))?;
                let nal = rpu
                    .write_hevc_unspec62_nalu()
                    .map_err(|e| Mp4Error::Msg(e.to_string()))?;
                out.extend_from_slice(&be_len(nal.len(), nal_len)?);
                out.extend_from_slice(&nal);
            }
            _ => {
                out.extend_from_slice(head);
                out.extend_from_slice(nal);
            }
        }
    }
    Ok(out)
}

fn be_len(len: usize, nal_len: usize) -> Result<Vec<u8>, Mp4Error> {
    let be = u32::try_from(len)
        .map_err(|_| Mp4Error::OutOfRange)?
        .to_be_bytes();
    be.get(4 - nal_len..)
        .map(<[u8]>::to_vec)
        .ok_or(Mp4Error::OutOfRange)
}

/// A video fragment with its samples converted: the new `moof`, the `mdat` header (the same width
/// as the source's, so the `trun` data offset holds) and the converted samples to write after it.
pub struct ConvertedFragment {
    pub moof: Vec<u8>,
    pub mdat_header: Vec<u8>,
    pub samples: Vec<Vec<u8>>,
}

/// Converts the fragment `moof` (with an `mdat` of `mdat_header_len` header bytes and
/// `mdat_payload` payload bytes) when it belongs to `video_track`, `None` for another track.
/// `read_sample(size)` yields the next source sample. Needs `default_base_moof`, one `trun` with
/// per-sample sizes and a data offset at the payload, as ffmpeg writes them.
pub fn convert_fragment(
    moof: &[u8],
    mdat_header_len: usize,
    mdat_payload: u64,
    nal_len: usize,
    video_track: u32,
    mut read_sample: impl FnMut(usize) -> Result<Vec<u8>, Mp4Error>,
) -> Result<Option<ConvertedFragment>, Mp4Error> {
    let body = if super::boxes::u32_at(moof, 0)? == 1 {
        16
    } else {
        8
    };
    let mut trafs = boxes(moof, body, moof.len()).filter(|b| &b.kind == b"traf");
    let (Some(traf), None) = (trafs.next(), trafs.next()) else {
        return Err(err("a video fragment has one traf"));
    };
    let tfhd =
        find_box(moof, traf.payload_start, traf.end(), b"tfhd").ok_or_else(|| err("no tfhd"))?;
    if super::boxes::u32_at(moof, tfhd.payload_start + 4)? != video_track {
        return Ok(None);
    }
    let mut truns = boxes(moof, traf.payload_start, traf.end()).filter(|b| &b.kind == b"trun");
    let (Some(trun), None) = (truns.next(), truns.next()) else {
        return Err(err("a video fragment has one trun"));
    };
    let flags = super::boxes::u24_at(moof, trun.payload_start + 1)?;
    let (data_offset, sizes_at, stride) = trun_layout(moof, trun.payload_start, flags)?;
    if data_offset != moof.len() + mdat_header_len {
        return Err(err("samples do not start at the mdat payload"));
    }
    let sample_sizes = trun_samples(moof, &traf, 0)?;
    let mut moof = moof.to_vec();
    let mut samples = Vec::with_capacity(sample_sizes.len());
    let (mut read, mut total) = (0u64, 0u64);
    for (i, s) in sample_sizes.iter().enumerate() {
        read += u64::from(s.size);
        let converted = convert_sample(&read_sample(s.size as usize)?, nal_len)?;
        let size = u32::try_from(converted.len()).map_err(|_| Mp4Error::OutOfRange)?;
        let pos = sizes_at + i * stride;
        moof[pos..pos + 4].copy_from_slice(&size.to_be_bytes());
        total += u64::from(size);
        samples.push(converted);
    }
    if read != mdat_payload {
        return Err(err("the trun does not cover the mdat"));
    }
    let size = mdat_header_len as u64 + total;
    let mut mdat_header = Vec::with_capacity(mdat_header_len);
    if mdat_header_len == 16 {
        mdat_header.extend_from_slice(&1u32.to_be_bytes());
        mdat_header.extend_from_slice(b"mdat");
        mdat_header.extend_from_slice(&size.to_be_bytes());
    } else {
        mdat_header.extend_from_slice(
            &u32::try_from(size)
                .map_err(|_| Mp4Error::OutOfRange)?
                .to_be_bytes(),
        );
        mdat_header.extend_from_slice(b"mdat");
    }
    Ok(Some(ConvertedFragment {
        moof,
        mdat_header,
        samples,
    }))
}

/// `(data_offset, offset of the first sample's size field, bytes per sample)` of a trun.
fn trun_layout(buf: &[u8], payload: usize, flags: u32) -> Result<(usize, usize, usize), Mp4Error> {
    if flags & (TRUN_DATA_OFFSET | TRUN_SAMPLE_SIZE) != (TRUN_DATA_OFFSET | TRUN_SAMPLE_SIZE) {
        return Err(err("trun without a data offset or sample sizes"));
    }
    let data_offset = super::boxes::u32_at(buf, payload + 8)? as usize;
    let mut at = payload + 12;
    if flags & 0x4 != 0 {
        at += 4;
    }
    let present = |f: u32| usize::from(flags & f != 0) * 4;
    let before = present(TRUN_SAMPLE_DURATION);
    let stride = before + 4 + present(TRUN_SAMPLE_FLAGS) + present(TRUN_SAMPLE_CTS);
    Ok((data_offset, at + before, stride))
}

/// The path to a video track's HEVC sample entry: its boxes from `moov` down to the entry.
fn hevc_entry(init: &[u8]) -> Option<Vec<(usize, usize)>> {
    let mut chain = vec![];
    let (mut s, mut e) = (0, init.len());
    for kind in [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd"] {
        let b = if kind == b"trak" {
            boxes(init, s, e).filter(|b| &b.kind == kind).find(|t| {
                find_box(init, t.payload_start, t.end(), b"mdia")
                    .and_then(|m| find_box(init, m.payload_start, m.end(), b"minf"))
                    .and_then(|m| find_box(init, m.payload_start, m.end(), b"stbl"))
                    .and_then(|m| find_box(init, m.payload_start, m.end(), b"stsd"))
                    .and_then(|m| boxes(init, m.payload_start + 8, m.end()).next())
                    .is_some_and(|en| HEVC_ENTRIES.contains(&&en.kind))
            })?
        } else {
            find_box(init, s, e, kind)?
        };
        chain.push((b.start, b.size));
        (s, e) = (b.payload_start, b.end());
    }
    let stsd = *chain.last()?;
    let entry = boxes(init, stsd.0 + 16, stsd.0 + stsd.1).next()?;
    chain.push((entry.start, entry.size));
    Some(chain)
}

/// Length-prefix size of the video track's HEVC samples (from `hvcC`).
pub fn hevc_nal_length_size(init: &[u8]) -> Option<usize> {
    let (start, size) = *hevc_entry(init)?.last()?;
    let hvcc = find_box(init, start + 8 + VISUAL_ENTRY_HEAD, start + size, b"hvcC")?;
    Some(usize::from(init.get(hvcc.payload_start + 21)? & 3) + 1)
}

/// `dvvC` (the box of profiles above 7) for profile 8.1: HDR10-compatible base, RPU and base
/// layer, no enhancement layer.
fn dvvc_81(level: u32) -> Result<Vec<u8>, Mp4Error> {
    let level = u8::try_from(level)
        .ok()
        .filter(|l| *l < 64)
        .ok_or(Mp4Error::OutOfRange)?;
    let mut p = vec![
        1,
        0,
        (8 << 1) | (level >> 5),
        ((level & 31) << 3) | 0b101,
        1 << 4,
    ];
    p.resize(24, 0);
    make_box(b"dvvC", &[&p])
}

/// `init` with a profile 8.1 `dvvC` in the video entry, after `hvcC`; an existing one is replaced.
pub fn dv81_init(init: &[u8], level: u32) -> Result<Vec<u8>, Mp4Error> {
    let chain = hevc_entry(init).ok_or_else(|| err("no HEVC sample entry"))?;
    let (es, esize) = *chain.last().ok_or_else(|| err("no HEVC sample entry"))?;
    let kids = es + 8 + VISUAL_ENTRY_HEAD;
    let mut entry = init[es..kids].to_vec();
    for b in boxes(init, kids, es + esize).filter(|b| !matches!(&b.kind, b"dvcC" | b"dvvC")) {
        entry.extend_from_slice(&init[b.start..b.end()]);
    }
    entry.extend(dvvc_81(level)?);
    let grown = entry.len() as isize - esize as isize;
    let mut out = init[..es].to_vec();
    out.extend_from_slice(&entry);
    out.extend_from_slice(&init[es + esize..]);
    for (start, size) in &chain[..chain.len() - 1] {
        let n = u32::try_from(*size as isize + grown).map_err(|_| Mp4Error::OutOfRange)?;
        out[*start..*start + 4].copy_from_slice(&n.to_be_bytes());
    }
    out[es..es + 4].copy_from_slice(&(entry.len() as u32).to_be_bytes());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dolby_vision::rpu::generate::GenerateConfig;

    fn mel_rpu_nal() -> Vec<u8> {
        let mut rpu = DoviRpu::profile81_config(&GenerateConfig::default()).unwrap();
        rpu.convert_with_mode(ConversionMode::ToMel).unwrap();
        rpu.write_hevc_unspec62_nalu().unwrap()
    }

    fn prefixed(nal: &[u8]) -> Vec<u8> {
        [&(nal.len() as u32).to_be_bytes()[..], nal].concat()
    }

    #[test]
    fn a_sample_loses_its_enhancement_layer_and_its_rpu_becomes_profile_8() {
        let slice = [0x26, 0x01, 0xaf, 0x00];
        let nal = mel_rpu_nal();
        let before = DoviRpu::parse_unspec62_nalu(&nal).unwrap();
        assert_eq!(before.dovi_profile, 7);
        let sample = [
            prefixed(&slice),
            prefixed(&nal),
            prefixed(&[0x7e, 0x01, 1, 2, 3]),
        ]
        .concat();
        let out = convert_sample(&sample, 4).unwrap();
        let rpu_len = u32::from_be_bytes(out[8..12].try_into().unwrap()) as usize;
        assert_eq!(out.len(), 8 + 4 + rpu_len);
        assert_eq!(out[..8], prefixed(&slice)[..]);
        assert_eq!(
            DoviRpu::parse_unspec62_nalu(&out[12..])
                .unwrap()
                .dovi_profile,
            8
        );
    }

    fn mb(kind: &[u8; 4], kids: &[&[u8]]) -> Vec<u8> {
        make_box(kind, kids).unwrap()
    }

    /// A `moof` of one traf for `track`: `truns` runs with the given sample sizes.
    fn moof(track: u32, truns: &[&[u32]], mdat_header: usize) -> Vec<u8> {
        let build = |offset: u32| {
            let tfhd = mb(b"tfhd", &[&[0, 2, 0, 0], &track.to_be_bytes()]);
            let mut kids = vec![tfhd];
            for sizes in truns {
                let mut p = vec![0, 0, 2, 1];
                p.extend((sizes.len() as u32).to_be_bytes());
                p.extend(offset.to_be_bytes());
                sizes.iter().for_each(|s| p.extend(s.to_be_bytes()));
                kids.push(mb(b"trun", &[&p]));
            }
            let traf = mb(b"traf", &kids.iter().map(Vec::as_slice).collect::<Vec<_>>());
            mb(b"moof", &[&mb(b"mfhd", &[&[0; 8]]), &traf])
        };
        let len = build(0).len();
        build((len + mdat_header) as u32)
    }

    fn run(
        moof: &[u8],
        header: usize,
        payload: &[u8],
    ) -> Result<Option<ConvertedFragment>, Mp4Error> {
        let mut at = 0;
        convert_fragment(moof, header, payload.len() as u64, 4, 1, |n| {
            let s = payload[at..at + n].to_vec();
            at += n;
            Ok(s)
        })
    }

    #[test]
    fn a_video_fragment_is_rewritten_with_new_sizes_and_a_matching_mdat_header() {
        let slice = prefixed(&[0x26, 0x01, 0xaf, 0x00]);
        let el = prefixed(&[0x7e, 0x01, 1, 2, 3]);
        let sample = [slice.clone(), el].concat();
        let payload = [sample.clone(), sample].concat();
        let m = moof(1, &[&[sample_len(&payload), sample_len(&payload)]], 8);
        let c = run(&m, 8, &payload).unwrap().unwrap();
        assert_eq!(c.samples, vec![slice.clone(), slice.clone()]);
        let size = u32::from_be_bytes(c.mdat_header[..4].try_into().unwrap());
        assert_eq!(size as usize, 8 + 2 * slice.len());
        assert_eq!(&c.mdat_header[4..], b"mdat");
        let sizes: Vec<u32> = (0..2)
            .map(|i| {
                u32::from_be_bytes(c.moof[c.moof.len() - 8 + 4 * i..][..4].try_into().unwrap())
            })
            .collect();
        assert_eq!(sizes, vec![slice.len() as u32; 2]);
        assert_eq!(c.moof.len(), m.len());
    }

    fn sample_len(payload: &[u8]) -> u32 {
        (payload.len() / 2) as u32
    }

    #[test]
    fn a_wide_mdat_header_stays_wide() {
        let sample = prefixed(&[0x26, 0x01, 0xaf, 0x00]);
        let m = moof(1, &[&[sample.len() as u32]], 16);
        let c = run(&m, 16, &sample).unwrap().unwrap();
        assert_eq!(c.mdat_header.len(), 16);
        assert_eq!(c.mdat_header[..4], [0, 0, 0, 1]);
        let size = u64::from_be_bytes(c.mdat_header[8..].try_into().unwrap());
        assert_eq!(size as usize, 16 + sample.len());
    }

    #[test]
    fn another_track_is_left_alone_and_odd_fragments_are_errors() {
        let sample = prefixed(&[0x26, 0x01, 0xaf, 0x00]);
        let n = sample.len() as u32;
        assert!(run(&moof(2, &[&[n]], 8), 8, &sample).unwrap().is_none());
        assert!(run(&moof(1, &[&[n], &[n]], 8), 8, &sample).is_err());
        assert!(
            run(
                &moof(1, &[&[n]], 8),
                8,
                &[sample.clone(), vec![0; 4]].concat()
            )
            .is_err()
        );
        assert!(run(&moof(1, &[&[n]], 16), 8, &sample).is_err());
    }

    fn init(entry_kids: &[&[u8]]) -> Vec<u8> {
        let mut hvcc = vec![0u8; 23];
        hvcc[21] = 0x03;
        let hvcc = mb(b"hvcC", &[&hvcc]);
        let mut kids: Vec<&[u8]> = vec![&hvcc];
        kids.extend_from_slice(entry_kids);
        let head = [0u8; VISUAL_ENTRY_HEAD];
        let mut parts: Vec<&[u8]> = vec![&head];
        parts.extend(kids);
        let entry = mb(b"hvc1", &parts);
        let stsd = mb(b"stsd", &[&[0, 0, 0, 0, 0, 0, 0, 1], &entry]);
        let stbl = mb(b"stbl", &[&stsd]);
        let minf = mb(b"minf", &[&stbl]);
        let mdia = mb(b"mdia", &[&minf]);
        let trak = mb(b"trak", &[&mdia]);
        mb(b"moov", &[&trak])
    }

    #[test]
    fn the_init_gets_one_dvvc_for_profile_8_and_stays_well_formed() {
        let stale = mb(b"dvcC", &[&[0u8; 24]]);
        let out = dv81_init(&init(&[&stale]), 6).unwrap();
        assert_eq!(
            u32::from_be_bytes(out[..4].try_into().unwrap()) as usize,
            out.len()
        );
        assert_eq!(out.windows(4).filter(|w| w == b"dvvC").count(), 1);
        assert_eq!(out.windows(4).filter(|w| w == b"dvcC").count(), 0);
        assert_eq!(hevc_nal_length_size(&out), Some(4));
        let at = out.windows(4).position(|w| w == b"dvvC").unwrap() + 4;
        assert_eq!(out[at..at + 5], [1, 0, 8 << 1, (6 << 3) | 0b101, 1 << 4]);
        let (start, size) = *hevc_entry(&out).unwrap().last().unwrap();
        assert_eq!(start + size, out.len());
    }

    #[test]
    fn a_truncated_nal_is_an_error() {
        assert!(convert_sample(&[0, 0, 0, 9, 1], 4).is_err());
    }
}
