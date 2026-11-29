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

/// A fragment (`moof` plus the `mdat` that follows it), its samples converted when it belongs to
/// `video_track`: the `trun` sizes and the `mdat` change, nothing else. Needs `default_base_moof`
/// and per-sample sizes, as ffmpeg writes them.
pub fn convert_fragment(
    moof: &[u8],
    mdat: &[u8],
    nal_len: usize,
    video_track: u32,
) -> Result<Vec<u8>, Mp4Error> {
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
        return Ok([moof, mdat].concat());
    }
    let trun =
        find_box(moof, traf.payload_start, traf.end(), b"trun").ok_or_else(|| err("no trun"))?;
    let flags = super::boxes::u24_at(moof, trun.payload_start + 1)?;
    let (data_offset, sizes_at, stride) = trun_layout(moof, trun.payload_start, flags)?;
    let mdat_body = if super::boxes::u32_at(mdat, 0)? == 1 {
        16
    } else {
        8
    };
    if data_offset != moof.len() + mdat_body {
        return Err(err("samples do not start at the mdat payload"));
    }
    let samples = trun_samples(moof, &traf, 0)?;
    let mut moof = moof.to_vec();
    let mut data = Vec::with_capacity(mdat.len());
    let mut at = mdat_body;
    for (i, s) in samples.iter().enumerate() {
        let end = at + s.size as usize;
        let raw = mdat
            .get(at..end)
            .ok_or_else(|| err("sample past the mdat"))?;
        let converted = convert_sample(raw, nal_len)?;
        let size = u32::try_from(converted.len()).map_err(|_| Mp4Error::OutOfRange)?;
        let pos = sizes_at + i * stride;
        moof[pos..pos + 4].copy_from_slice(&size.to_be_bytes());
        data.extend_from_slice(&converted);
        at = end;
    }
    moof.extend(make_box(b"mdat", &[&data])?);
    Ok(moof)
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

/// `dvcC` for profile 8.1: HDR10-compatible base, RPU and base layer, no enhancement layer.
fn dvcc_81(level: u32) -> Result<Vec<u8>, Mp4Error> {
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
    make_box(b"dvcC", &[&p])
}

/// `init` with a profile 8.1 `dvcC` in the video entry, after `hvcC`; an existing one is replaced.
pub fn dv81_init(init: &[u8], level: u32) -> Result<Vec<u8>, Mp4Error> {
    let chain = hevc_entry(init).ok_or_else(|| err("no HEVC sample entry"))?;
    let (es, esize) = *chain.last().ok_or_else(|| err("no HEVC sample entry"))?;
    let kids = es + 8 + VISUAL_ENTRY_HEAD;
    let mut entry = init[es..kids].to_vec();
    for b in boxes(init, kids, es + esize).filter(|b| !matches!(&b.kind, b"dvcC" | b"dvvC")) {
        entry.extend_from_slice(&init[b.start..b.end()]);
    }
    entry.extend(dvcc_81(level)?);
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

    #[test]
    fn a_truncated_nal_is_an_error() {
        assert!(convert_sample(&[0, 0, 0, 9, 1], 4).is_err());
    }
}
