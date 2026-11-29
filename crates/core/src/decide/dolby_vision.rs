//! Dolby Vision classification and the checks that gate a copy.
use crate::api::{DeviceProfile, DvElType, HdrFormat, VideoStreamInfo};

/// Single-layer profiles (5, 8, 10) carry DV in the base NALs, so a raw copy keeps it; dual-layer
/// P7's enhancement layer cannot ride HLS.
pub struct DvInfo {
    pub profile: Option<u32>,
    pub compat_id: Option<u32>,
    pub single_layer: bool,
}

pub fn derive(v: Option<&VideoStreamInfo>) -> DvInfo {
    let profile = v.and_then(|v| v.dv_profile);
    DvInfo {
        profile,
        compat_id: v.and_then(|v| v.dv_bl_signal_compat_id),
        single_layer: matches!(profile, Some(5 | 8 | 10))
            && v.and_then(|v| v.dv_el_present) != Some(true),
    }
}

/// A P7 source whose minimal enhancement layer can be dropped: the copy path rewrites it as
/// profile 8.1 for a client that declares profile 8. A full enhancement layer stays on its base.
pub fn converts_to_p81(v: Option<&VideoStreamInfo>, client_profiles: &[i32]) -> bool {
    client_profiles.contains(&8)
        && v.is_some_and(|v| v.dv_profile == Some(7) && v.dv_el_type == Some(DvElType::Mel))
}

/// The stream as the client receives it once converted by [`converts_to_p81`].
pub fn p81_view(v: &VideoStreamInfo) -> VideoStreamInfo {
    VideoStreamInfo {
        dv_profile: Some(8),
        dv_bl_signal_compat_id: Some(1),
        dv_el_present: Some(false),
        ..v.clone()
    }
}

/// Level of the `dvcC` of a copy that converts its P7 source, `None` for any other copy.
pub fn p81_level(v: Option<&VideoStreamInfo>, dolby_vision: bool) -> Option<u32> {
    v.filter(|v| dolby_vision && v.dv_profile == Some(7))
        .and_then(|v| v.dv_level)
}

/// Profiles the client presents; a bare `supportsDolbyVision` means 5 and 8, never 10.
pub fn client_profiles(d: &DeviceProfile) -> Vec<i32> {
    match (&d.dolby_vision_profiles, d.supports_dolby_vision) {
        (Some(p), _) => p.clone(),
        (None, Some(true)) => vec![5, 8],
        _ => vec![],
    }
}

/// P5, or P10 with compat 0/unknown: no HDR10/HLG base to fall back to.
pub fn has_no_base(profile: Option<u32>, compat: Option<u32>) -> bool {
    profile == Some(5) || (profile == Some(10) && matches!(compat, Some(0) | None))
}

/// No base, or an HLG base (P8.4/P10.4): the RPU must be applied when tone-mapping on GPU.
pub fn applies_rpu(profile: Option<u32>, compat: Option<u32>) -> bool {
    has_no_base(profile, compat) || (matches!(profile, Some(8 | 10)) && compat == Some(4))
}

/// `SUPPLEMENTAL-CODECS` of a DV stream with an HDR10 or HLG base (P8.1/8.4/10.1/10.4) passing
/// the muxer gate. [ts:modules/streaming/transcoding/codec/dolby-vision.ts:69-79]
pub fn dv_supplemental_codecs(v: Option<&VideoStreamInfo>) -> Option<String> {
    let v = v?;
    let prefix = match v.dv_profile {
        Some(8) => "dvh1.08",
        Some(10) => "dav1.10",
        _ => return None,
    };
    let level = v.dv_level.filter(|l| *l != 0)?;
    if v.color_range.as_deref() != Some("tv") || v.color_space.as_deref() != Some("bt2020nc") {
        return None;
    }
    if !matches!(v.pixel_format.as_deref(), Some("yuv420p10" | "yuv420p10le")) {
        return None;
    }
    match (v.dv_bl_signal_compat_id, v.hdr_format) {
        (Some(1), Some(HdrFormat::Hdr10)) => Some(format!("{prefix}.{level:02}/db1p")),
        (Some(4), Some(HdrFormat::Hlg)) => Some(format!("{prefix}.{level:02}/db4h")),
        _ => None,
    }
}

/// CODECS of a no-base remux: P5 `dvh1.05.LL` or P10.0 `dav1.10.LL`, with a probed level.
/// [ts:modules/streaming/transcoding/codec/dolby-vision.ts:83-91]
pub fn dv_standalone_codecs(v: Option<&VideoStreamInfo>) -> Option<String> {
    let v = v?;
    let level = v.dv_level.filter(|l| *l != 0)?;
    match (v.dv_profile, v.dv_bl_signal_compat_id) {
        (Some(5), _) => Some(format!("dvh1.05.{level:02}")),
        (Some(10), Some(0) | None) => Some(format!("dav1.10.{level:02}")),
        _ => None,
    }
}

/// Whether a CODECS string can be built from the probed profile and level of a copied stream.
pub fn has_copy_codec_string(v: Option<&VideoStreamInfo>) -> bool {
    let Some(v) = v else { return false };
    let profile = v
        .profile
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(str::to_lowercase);
    let (Some(profile), Some(level)) = (profile, v.level.filter(|l| *l > 0)) else {
        return false;
    };
    if v.codec.is_empty() {
        return false;
    }
    match v.codec.to_lowercase().as_str() {
        "h264" | "avc1" => {
            level <= 255
                && matches!(
                    profile.as_str(),
                    "baseline"
                        | "constrained baseline"
                        | "main"
                        | "extended"
                        | "high"
                        | "high 10"
                        | "high 4:2:2"
                        | "high 4:4:4 predictive"
                )
        }
        "hevc" | "h265" => level >= 30 && matches!(profile.as_str(), "main" | "main 10"),
        "av1" => {
            level <= 31
                && matches!(profile.as_str(), "main" | "high" | "professional")
                && (matches!(v.bit_depth, Some(8 | 10 | 12))
                    || v.pixel_format.as_deref().is_some_and(|p| !p.is_empty()))
        }
        _ => false,
    }
}

#[cfg(test)]
mod p81_tests {
    use super::*;

    fn p7(el: Option<DvElType>) -> VideoStreamInfo {
        VideoStreamInfo {
            dv_profile: Some(7),
            dv_bl_signal_compat_id: Some(6),
            dv_el_present: Some(true),
            dv_el_type: el,
            ..VideoStreamInfo::default()
        }
    }

    #[test]
    fn only_a_mel_source_converts_for_a_client_declaring_profile_8() {
        let mel = p7(Some(DvElType::Mel));
        assert!(converts_to_p81(Some(&mel), &[5, 8]));
        assert!(!converts_to_p81(Some(&mel), &[5]));
        assert!(!converts_to_p81(Some(&p7(Some(DvElType::Fel))), &[8]));
        assert!(!converts_to_p81(Some(&p7(None)), &[8]));
        let v = p81_view(&mel);
        assert_eq!((v.dv_profile, v.dv_bl_signal_compat_id), (Some(8), Some(1)));
        assert_eq!(derive(Some(&v)).single_layer, true);
    }
}
