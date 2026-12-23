//! P7 MEL to profile 8.1 on the copy path: the enhancement layer goes, each RPU is converted
//! (`docs/spec/mp4.md`, Dolby Vision).
use super::Mp4Error;
use super::boxes::{boxes, find_box, make_box};
use super::timeline::{
    TRUN_DATA_OFFSET, TRUN_SAMPLE_CTS, TRUN_SAMPLE_DURATION, TRUN_SAMPLE_FLAGS, TRUN_SAMPLE_SIZE,
    trun_samples,
};
use dolby_vision::rpu::{ConversionMode, dovi_rpu::DoviRpu};

pub(super) const NAL_RPU: u8 = 62;
pub(super) const NAL_EL: u8 = 63;
const HEVC_ENTRIES: [&[u8; 4]; 4] = [b"hvc1", b"hev1", b"dvh1", b"dvhe"];
/// Fixed part of a visual sample entry before its child boxes.
const VISUAL_ENTRY_HEAD: usize = 78;
/// `tfhd` flag: the box carries a default sample size.
const TFHD_DEFAULT_SIZE: u32 = 0x10;

pub(super) fn err(m: &str) -> Mp4Error {
    Mp4Error::Msg(m.into())
}

/// NAL type of `nal`, from its header.
pub(super) fn nal_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|b| (b >> 1) & 0x3f)
}

/// The NALs of one length-prefixed sample.
pub(super) fn nals(
    sample: &[u8],
    nal_len: usize,
) -> impl Iterator<Item = Result<&[u8], Mp4Error>> + '_ {
    let mut at = 0;
    std::iter::from_fn(move || {
        if at >= sample.len() {
            return None;
        }
        let nal = sample
            .get(at..at + nal_len)
            .ok_or_else(|| err("truncated NAL length"))
            .and_then(|head| {
                let len = head.iter().fold(0usize, |n, b| (n << 8) | usize::from(*b));
                let from = at + nal_len;
                at = from + len;
                sample.get(from..at).ok_or_else(|| err("truncated NAL"))
            });
        if nal.is_err() {
            at = sample.len();
        }
        Some(nal)
    })
}

/// Appends `nal` behind its length.
pub(super) fn put_nal(out: &mut Vec<u8>, nal: &[u8], nal_len: usize) -> Result<(), Mp4Error> {
    out.extend_from_slice(&be_len(nal.len(), nal_len)?);
    out.extend_from_slice(nal);
    Ok(())
}

/// An RPU NAL as profile 8.1.
pub(super) fn rpu_to_81(nal: &[u8]) -> Result<Vec<u8>, Mp4Error> {
    let msg = |e: &dyn std::fmt::Display| Mp4Error::Msg(e.to_string());
    let mut rpu = DoviRpu::parse_unspec62_nalu(nal).map_err(|e| msg(&e))?;
    rpu.convert_with_mode(ConversionMode::To81)
        .map_err(|e| msg(&e))?;
    rpu.write_hevc_unspec62_nalu().map_err(|e| msg(&e))
}

/// One length-prefixed sample without its enhancement layer, every RPU as profile 8.1.
fn convert_sample(sample: &[u8], nal_len: usize) -> Result<Vec<u8>, Mp4Error> {
    let mut out = Vec::with_capacity(sample.len());
    for nal in nals(sample, nal_len) {
        let nal = nal?;
        match nal_type(nal) {
            Some(NAL_EL) => {}
            Some(NAL_RPU) => put_nal(&mut out, &rpu_to_81(nal)?, nal_len)?,
            _ => put_nal(&mut out, nal, nal_len)?,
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

/// A multiplexed fragment with converted video: rewritten offsets and sizes in `moof`, an
/// `mdat` header of the source's width, and all tracks' samples in physical payload order.
pub struct ConvertedFragment {
    pub moof: Vec<u8>,
    pub mdat_header: Vec<u8>,
    pub samples: Vec<Vec<u8>>,
}

/// Convert video samples and preserve other tracks, using the physical order of trun offsets.
/// Supports FFmpeg's default-base-is-moof, one explicit-offset run per track layout.
pub fn convert_fragment(
    moof: &[u8],
    mdat_header_len: usize,
    mdat_payload: u64,
    nal_len: usize,
    video_track: u32,
    read_sample: impl FnMut(usize) -> Result<Vec<u8>, Mp4Error>,
) -> Result<Option<ConvertedFragment>, Mp4Error> {
    rewrite_fragment(
        moof,
        mdat_header_len,
        mdat_payload,
        nal_len,
        video_track,
        read_sample,
        |s| convert_sample(s, nal_len),
    )
}

/// [`convert_fragment`] with each video sample, in decode order, going through `convert`.
pub(super) fn rewrite_fragment(
    moof: &[u8],
    mdat_header_len: usize,
    mdat_payload: u64,
    nal_len: usize,
    video_track: u32,
    mut read_sample: impl FnMut(usize) -> Result<Vec<u8>, Mp4Error>,
    mut convert: impl FnMut(&[u8]) -> Result<Vec<u8>, Mp4Error>,
) -> Result<Option<ConvertedFragment>, Mp4Error> {
    use super::boxes::{u24_at, u32_at};
    if !(1..=4).contains(&nal_len) || !matches!(mdat_header_len, 8 | 16) {
        return Err(Mp4Error::OutOfRange);
    }
    let body = if u32_at(moof, 0)? == 1 { 16 } else { 8 };
    let trafs: Vec<_> = boxes(moof, body, moof.len())
        .filter(|b| &b.kind == b"traf")
        .collect();
    let mut tfhds = Vec::with_capacity(trafs.len());
    for traf in &trafs {
        let tfhd = find_box(moof, traf.payload_start, traf.end(), b"tfhd")
            .ok_or_else(|| err("no tfhd"))?;
        tfhds.push((tfhd, u32_at(moof, tfhd.payload_start + 4)?));
    }
    // Without the video track the fragment passes through as is, whatever its layout.
    if !tfhds.iter().any(|(_, id)| *id == video_track) {
        return Ok(None);
    }
    let mut runs = Vec::new();
    for (traf, (tfhd, id)) in trafs.iter().zip(&tfhds) {
        let tf = u24_at(moof, tfhd.payload_start + 1)?;
        if tf & 0x020001 != 0x020000 {
            return Err(err(
                "fragment needs default-base-is-moof without a base offset",
            ));
        }
        let video = *id == video_track;
        let mut truns = boxes(moof, traf.payload_start, traf.end()).filter(|b| &b.kind == b"trun");
        let (Some(trun), None) = (truns.next(), truns.next()) else {
            return Err(err("a track fragment needs one trun"));
        };
        let flags = u24_at(moof, trun.payload_start + 1)?;
        if flags & TRUN_DATA_OFFSET == 0 {
            return Err(err("trun without a data offset"));
        }
        // The rebuilt moof gets its data offset written at this place of the box.
        if trun.payload_start + 12 > trun.end() {
            return Err(err("trun data offset outside its box"));
        }
        let offset = u32_at(moof, trun.payload_start + 8)? as usize;
        let samples = trun_samples(moof, traf, 0)?;
        if !samples.is_empty() && flags & TRUN_SAMPLE_SIZE == 0 && tf & TFHD_DEFAULT_SIZE == 0 {
            return Err(err("samples without a size in the trun or the tfhd"));
        }
        runs.push((offset, video, trun, samples, Vec::<u32>::new(), 0usize));
    }
    let mut order: Vec<_> = (0..runs.len()).collect();
    order.sort_by_key(|i| runs[*i].0);
    let mut read = moof
        .len()
        .checked_add(mdat_header_len)
        .ok_or(Mp4Error::OutOfRange)?;
    let mut total = 0usize;
    let mut samples = Vec::new();
    for i in order {
        let (offset, video, _, sizes, new_sizes, new_offset) = &mut runs[i];
        if *offset != read {
            return Err(err("runs do not cover the mdat contiguously"));
        }
        *new_offset = total;
        for s in sizes {
            read = read
                .checked_add(s.size as usize)
                .ok_or(Mp4Error::OutOfRange)?;
            if (read - moof.len() - mdat_header_len) as u64 > mdat_payload {
                return Err(err("sample exceeds mdat"));
            }
            let sample = read_sample(s.size as usize)?;
            if sample.len() != s.size as usize {
                return Err(err("short sample"));
            }
            let converted = if *video { convert(&sample)? } else { sample };
            new_sizes.push(u32::try_from(converted.len()).map_err(|_| Mp4Error::OutOfRange)?);
            total = total
                .checked_add(converted.len())
                .ok_or(Mp4Error::OutOfRange)?;
            samples.push(converted);
        }
    }
    if (read - moof.len() - mdat_header_len) as u64 != mdat_payload {
        return Err(err("runs do not cover the mdat"));
    }
    let mut children = Vec::new();
    let mut track = 0;
    for child in boxes(moof, body, moof.len()) {
        if &child.kind != b"traf" {
            children.extend_from_slice(&moof[child.start..child.end()]);
            continue;
        }
        let (_, video, trun, _, sizes, _) = &runs[track];
        track += 1;
        let mut payload = Vec::new();
        for b in boxes(moof, child.payload_start, child.end()) {
            if b.start != trun.start || !video {
                payload.extend_from_slice(&moof[b.start..b.end()]);
                continue;
            }
            let flags = u24_at(moof, b.payload_start + 1)?;
            let head = 12 + usize::from(flags & 4 != 0) * 4;
            let mut p = moof
                .get(b.payload_start..b.payload_start + head)
                .filter(|_| b.payload_start + head <= b.end())
                .ok_or(Mp4Error::OutOfRange)?
                .to_vec();
            p[2] |= 2; // explicit converted sizes, even when tfhd supplied the source default
            let mut at = b.payload_start + head;
            for size in sizes {
                for flag in [
                    TRUN_SAMPLE_DURATION,
                    TRUN_SAMPLE_SIZE,
                    TRUN_SAMPLE_FLAGS,
                    TRUN_SAMPLE_CTS,
                ] {
                    if flag == TRUN_SAMPLE_SIZE {
                        p.extend_from_slice(&size.to_be_bytes());
                    }
                    if flags & flag != 0 {
                        let field = moof
                            .get(at..at + 4)
                            .filter(|_| at + 4 <= b.end())
                            .ok_or(Mp4Error::OutOfRange)?;
                        if flag != TRUN_SAMPLE_SIZE {
                            p.extend_from_slice(field);
                        }
                        at += 4;
                    }
                }
            }
            if at != b.end() {
                return Err(err("invalid trun sample table"));
            }
            payload.extend(make_box(b"trun", &[&p])?);
        }
        children.extend(make_box(b"traf", &[&payload])?);
    }
    let mut rewritten = make_box(b"moof", &[&children])?;
    let new_trafs: Vec<_> = boxes(&rewritten, 8, rewritten.len())
        .filter(|b| &b.kind == b"traf")
        .collect();
    for (traf, run) in new_trafs.iter().zip(&runs) {
        let trun = find_box(&rewritten, traf.payload_start, traf.end(), b"trun")
            .ok_or_else(|| err("no trun"))?;
        let offset = rewritten
            .len()
            .checked_add(mdat_header_len)
            .and_then(|n| n.checked_add(run.5))
            .and_then(|n| i32::try_from(n).ok())
            .ok_or(Mp4Error::OutOfRange)?;
        rewritten[trun.payload_start + 8..trun.payload_start + 12]
            .copy_from_slice(&offset.to_be_bytes());
    }
    let size = mdat_header_len as u64 + total as u64;
    let mut mdat_header = Vec::new();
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
        moof: rewritten,
        mdat_header,
        samples,
    }))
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

/// `dvvC` (the box of profiles above 7) for profile 8: RPU and base layer, no enhancement layer;
/// `compat` is what the base plays as (1 HDR10, 2 SDR, 4 HLG).
fn dvvc_8(level: u32, compat: u8) -> Result<Vec<u8>, Mp4Error> {
    let level = u8::try_from(level)
        .ok()
        .filter(|l| *l < 64)
        .ok_or(Mp4Error::OutOfRange)?;
    let mut p = vec![
        1,
        0,
        (8 << 1) | (level >> 5),
        ((level & 31) << 3) | 0b101,
        compat << 4,
    ];
    p.resize(24, 0);
    make_box(b"dvvC", &[&p])
}

/// `init` with a profile 8.1 `dvvC` in the video entry, after `hvcC`; an existing one is replaced.
pub fn dv81_init(init: &[u8], level: u32) -> Result<Vec<u8>, Mp4Error> {
    dv8_init(init, level, 1)
}

/// [`dv81_init`] for a base layer of compatibility `compat`.
pub(super) fn dv8_init(init: &[u8], level: u32, compat: u8) -> Result<Vec<u8>, Mp4Error> {
    let chain = hevc_entry(init).ok_or_else(|| err("no HEVC sample entry"))?;
    let (es, esize) = *chain.last().ok_or_else(|| err("no HEVC sample entry"))?;
    let kids = es + 8 + VISUAL_ENTRY_HEAD;
    let mut entry = init[es..kids].to_vec();
    for b in boxes(init, kids, es + esize).filter(|b| !matches!(&b.kind, b"dvcC" | b"dvvC")) {
        entry.extend_from_slice(&init[b.start..b.end()]);
    }
    entry.extend(dvvc_8(level, compat)?);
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

    #[test]
    fn multiplexed_default_sizes_preserve_audio_and_timestamps_after_seek() {
        use super::super::boxes::u32_at;
        use super::super::timeline::read_tfdt;
        let slice = prefixed(&[0x26, 1, 0xaf, 0]);
        let video = [
            slice.clone(),
            prefixed(&mel_rpu_nal()),
            prefixed(&[0x7e, 1, 2]),
        ]
        .concat();
        let audio = vec![0x21, 0x10, 0xff, 0x42, 0];
        for seek in [0u64, 900_000] {
            for audio_first in [false, true] {
                // traf order deliberately differs from physical payload order in one case.
                let build = |base: usize| {
                    let traf = |id: u32, size: usize, offset: usize| {
                        let tfhd = mb(
                            b"tfhd",
                            &[
                                &[0, 2, 0, 0x18],
                                &id.to_be_bytes(),
                                &1000u32.to_be_bytes(),
                                &(size as u32).to_be_bytes(),
                            ],
                        );
                        let tfdt = mb(b"tfdt", &[&[1, 0, 0, 0], &seek.to_be_bytes()]);
                        let trun = mb(
                            b"trun",
                            &[
                                &[0, 0, 0, 1],
                                &1u32.to_be_bytes(),
                                &(offset as u32).to_be_bytes(),
                            ],
                        );
                        mb(b"traf", &[&tfhd, &tfdt, &trun])
                    };
                    let v = traf(
                        1,
                        video.len(),
                        base + if audio_first { audio.len() } else { 0 },
                    );
                    let a = traf(
                        2,
                        audio.len(),
                        base + if audio_first { 0 } else { video.len() },
                    );
                    mb(b"moof", &[&mb(b"mfhd", &[&[0; 8]]), &v, &a])
                };
                let moof = build(build(0).len() + 8);
                let payload = if audio_first {
                    [audio.clone(), video.clone()].concat()
                } else {
                    [video.clone(), audio.clone()].concat()
                };
                let c = run(&moof, 8, &payload).unwrap().unwrap();
                let result = c.samples.concat();
                assert_eq!(
                    u32_at(&c.mdat_header, 0).unwrap() as usize,
                    result.len() + 8
                );
                for traf in boxes(&c.moof, 8, c.moof.len()).filter(|b| &b.kind == b"traf") {
                    assert_eq!(
                        read_tfdt(&c.moof, &traf).unwrap().unwrap().value,
                        seek as i128
                    );
                    let tfhd = find_box(&c.moof, traf.payload_start, traf.end(), b"tfhd").unwrap();
                    let trun = find_box(&c.moof, traf.payload_start, traf.end(), b"trun").unwrap();
                    let offset = u32_at(&c.moof, trun.payload_start + 8).unwrap() as usize
                        - c.moof.len()
                        - 8;
                    let samples = trun_samples(&c.moof, &traf, 0).unwrap();
                    let data = &result[offset..offset + samples[0].size as usize];
                    if u32_at(&c.moof, tfhd.payload_start + 4).unwrap() == 2 {
                        assert_eq!(data, audio);
                    } else {
                        assert_eq!(&data[..slice.len()], &slice);
                        let rpu = &data[slice.len() + 4..];
                        assert_eq!(DoviRpu::parse_unspec62_nalu(rpu).unwrap().dovi_profile, 8);
                    }
                }
            }
        }
    }

    /// A trun's bytes but its data offset and sample sizes, and its sample sizes.
    fn trun_fields(moof: &[u8], trun: &super::super::boxes::BoxRef) -> (Vec<u8>, Vec<u32>) {
        use super::super::boxes::{u24_at, u32_at};
        let flags = u24_at(moof, trun.payload_start + 1).unwrap();
        let mut kept = moof[trun.payload_start..trun.payload_start + 8].to_vec();
        let mut at = trun.payload_start + 12;
        if flags & 4 != 0 {
            kept.extend_from_slice(&moof[at..at + 4]);
            at += 4;
        }
        let mut sizes = vec![];
        for _ in 0..u32_at(moof, trun.payload_start + 4).unwrap() {
            for flag in [
                TRUN_SAMPLE_DURATION,
                TRUN_SAMPLE_SIZE,
                TRUN_SAMPLE_FLAGS,
                TRUN_SAMPLE_CTS,
            ] {
                if flags & flag != 0 {
                    if flag == TRUN_SAMPLE_SIZE {
                        sizes.push(u32_at(moof, at).unwrap());
                    } else {
                        kept.extend_from_slice(&moof[at..at + 4]);
                    }
                    at += 4;
                }
            }
        }
        assert_eq!(at, trun.end());
        (kept, sizes)
    }

    #[test]
    fn a_full_video_trun_keeps_every_field_but_its_sizes_and_audio_keeps_its_bytes() {
        use super::super::boxes::{BoxRef, u32_at};
        let rpu = prefixed(&mel_rpu_nal());
        let el = prefixed(&[0x7e, 1, 9, 9, 9]);
        let video: Vec<Vec<u8>> = (0..3u8)
            .map(|i| [prefixed(&[0x26, 1, 0xaf, i]), rpu.clone(), el.clone()].concat())
            .collect();
        let audio = [vec![0x21, 1, 2], vec![0x21, 3, 4]];
        let build = |video_at: u32, audio_at: u32| {
            // Version 1 (signed cts): data offset, first sample flags, duration, size, flags, cts.
            let mut v = vec![1, 0, 0x0f, 0x05];
            v.extend(3u32.to_be_bytes());
            v.extend(video_at.to_be_bytes());
            v.extend(0x0200_0000u32.to_be_bytes());
            for (i, s) in video.iter().enumerate() {
                v.extend((1001 + i as u32).to_be_bytes());
                v.extend((s.len() as u32).to_be_bytes());
                v.extend((0x0101_0000 + i as u32).to_be_bytes());
                v.extend((-1001 * i as i32).to_be_bytes());
            }
            let v = mb(
                b"traf",
                &[
                    &mb(b"tfhd", &[&[0, 2, 0, 0], &1u32.to_be_bytes()]),
                    &mb(b"tfdt", &[&[1, 0, 0, 0], &5005u64.to_be_bytes()]),
                    &mb(b"trun", &[&v]),
                ],
            );
            // Audio: sizes from the tfhd default, durations in the trun.
            let mut a = vec![0, 0, 1, 1];
            a.extend(2u32.to_be_bytes());
            a.extend(audio_at.to_be_bytes());
            a.extend(1024u32.to_be_bytes());
            a.extend(1024u32.to_be_bytes());
            let a = mb(
                b"traf",
                &[
                    &mb(
                        b"tfhd",
                        &[&[0, 2, 0, 0x10], &2u32.to_be_bytes(), &3u32.to_be_bytes()],
                    ),
                    &mb(b"trun", &[&a]),
                ],
            );
            mb(
                b"moof",
                &[&mb(b"mfhd", &[&[0, 0, 0, 0, 0, 0, 0, 7]]), &v, &a],
            )
        };
        let len = build(0, 0).len() as u32 + 8;
        let moof = build(len, len + video.iter().map(Vec::len).sum::<usize>() as u32);
        let c = run(&moof, 8, &[video.concat(), audio.concat()].concat())
            .unwrap()
            .unwrap();
        assert_eq!(c.moof.len(), moof.len());
        let trafs = |m: &[u8]| -> Vec<BoxRef> {
            boxes(m, 8, m.len())
                .filter(|b| &b.kind == b"traf")
                .collect()
        };
        let trun = |m: &[u8], t: &BoxRef| find_box(m, t.payload_start, t.end(), b"trun").unwrap();
        let (before, after) = (trafs(&moof), trafs(&c.moof));
        assert_eq!(
            moof[..before[0].start],
            c.moof[..after[0].start],
            "moof head and mfhd"
        );
        assert_eq!(
            moof[before[0].start..trun(&moof, &before[0]).start],
            c.moof[after[0].start..trun(&c.moof, &after[0]).start],
            "video tfhd and tfdt"
        );
        let (kept, _) = trun_fields(&moof, &trun(&moof, &before[0]));
        let (kept_after, sizes) = trun_fields(&c.moof, &trun(&c.moof, &after[0]));
        assert_eq!(
            kept, kept_after,
            "every video trun field but sizes and offset"
        );
        let converted: Vec<_> = video
            .iter()
            .map(|s| convert_sample(s, 4).unwrap())
            .collect();
        assert!(converted.iter().zip(&video).all(|(c, s)| c.len() < s.len()));
        assert_eq!(
            sizes,
            converted.iter().map(|s| s.len() as u32).collect::<Vec<_>>()
        );
        let offset_at = trun(&moof, &before[1]).payload_start + 8 - before[1].start;
        let mut audio_before = moof[before[1].start..before[1].end()].to_vec();
        let mut audio_after = c.moof[after[1].start..after[1].end()].to_vec();
        audio_before[offset_at..offset_at + 4].fill(0);
        audio_after[offset_at..offset_at + 4].fill(0);
        assert_eq!(audio_before, audio_after, "audio traf but its data offset");
        let data = |t: &BoxRef| {
            u32_at(&c.moof, trun(&c.moof, t).payload_start + 8).unwrap() as usize - c.moof.len() - 8
        };
        let out = c.samples.concat();
        assert_eq!(data(&after[0]), 0);
        assert_eq!(out[..data(&after[1])], converted.concat()[..]);
        assert_eq!(out[data(&after[1])..], audio.concat()[..]);
        assert_eq!(u32_at(&c.mdat_header, 0).unwrap() as usize, 8 + out.len());
    }

    #[test]
    fn a_data_offset_outside_its_trun_is_an_error() {
        let sample = prefixed(&[0x26, 0x01, 0xaf, 0x00]);
        let build = |video_at: u32| {
            let traf = |id: u32, trun: &[u8]| {
                let tfhd = mb(b"tfhd", &[&[0, 2, 0, 0], &id.to_be_bytes()]);
                mb(b"traf", &[&tfhd, &mb(b"trun", &[trun])])
            };
            let mut video = vec![0, 0, 2, 1, 0, 0, 0, 1];
            video.extend(video_at.to_be_bytes());
            video.extend((sample.len() as u32).to_be_bytes());
            // The audio trun ends at its sample count: its offset is read past the traf.
            let audio = [0, 0, 0, 1, 0, 0, 0, 0];
            let after = (video_at + sample.len() as u32).to_be_bytes();
            let mfhd = mb(b"mfhd", &[&[0; 8]]);
            mb(
                b"moof",
                &[&mfhd, &traf(1, &video), &traf(2, &audio), &after],
            )
        };
        let moof = build(build(0).len() as u32 + 8);
        assert_eq!(
            run(&moof, 8, &sample).err(),
            Some(err("trun data offset outside its box"))
        );
    }

    #[test]
    fn a_sample_of_size_zero_passes_and_one_without_a_size_is_an_error() {
        let sample = prefixed(&[0x26, 0x01, 0xaf, 0x00]);
        let sized = moof(1, &[&[0, sample.len() as u32]], 8);
        let c = run(&sized, 8, &sample).unwrap().unwrap();
        assert_eq!(c.samples, vec![vec![], sample]);
        // One sample, its size neither in the trun nor in the tfhd.
        let build = |offset: u32| {
            let mut trun = vec![0, 0, 0, 1, 0, 0, 0, 1];
            trun.extend(offset.to_be_bytes());
            let tfhd = mb(b"tfhd", &[&[0, 2, 0, 0], &1u32.to_be_bytes()]);
            mb(b"moof", &[&mb(b"traf", &[&tfhd, &mb(b"trun", &[&trun])])])
        };
        let sizeless = build(build(0).len() as u32 + 8);
        assert_eq!(
            run(&sizeless, 8, &[]).err(),
            Some(err("samples without a size in the trun or the tfhd"))
        );
    }

    #[test]
    fn a_fragment_without_the_video_track_passes_whatever_its_layout() {
        // No default-base-is-moof and two runs: an error for the video track only.
        let moof = |track: u32| {
            let tfhd = mb(b"tfhd", &[&[0, 0, 0, 0], &track.to_be_bytes()]);
            let trun = mb(b"trun", &[&[0, 0, 0, 0], &0u32.to_be_bytes()]);
            mb(b"moof", &[&mb(b"traf", &[&tfhd, &trun, &trun])])
        };
        let read = |_| -> Result<Vec<u8>, Mp4Error> { panic!("a sample was read") };
        assert!(
            convert_fragment(&moof(2), 8, 0, 4, 1, read)
                .unwrap()
                .is_none()
        );
        assert!(convert_fragment(&moof(1), 8, 0, 4, 1, read).is_err());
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
