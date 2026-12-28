//! Decoder descriptors and the argv slice each puts before `-i`.
//! [ts:backend/src/modules/streaming/transcoding/codec/decoders/index.ts:30-125]
use std::borrow::Cow;

use super::device::Device;
use crate::api::{HostCaps, HwAccel, Platform, VideoCodec};
use crate::strs;

const TEN_BIT: &str = "_10bit";
const CHROMA_422: &str = "_422";

/// Frame memory between decode and encode. [ts:backend/src/modules/streaming/transcoding/codec/decoders/types.ts:20]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Surface {
    Cpu,
    Vaapi,
    Cuda,
    D3d11,
    Videotoolbox,
}

/// A source codec some decoder reads: the output codecs plus the legacy inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecodeCodec {
    H264,
    Hevc,
    Av1,
    Vp9,
    Mpeg2,
    Vc1,
}

impl From<VideoCodec> for DecodeCodec {
    fn from(c: VideoCodec) -> Self {
        match c {
            VideoCodec::H264 => Self::H264,
            VideoCodec::Hevc => Self::Hevc,
            VideoCodec::Av1 => Self::Av1,
        }
    }
}

impl DecodeCodec {
    /// ffprobe codec name, aliases collapsed.
    pub fn from_source(name: &str) -> Option<Self> {
        match name.to_lowercase().as_str() {
            "h264" | "avc" | "avc1" => Some(Self::H264),
            "hevc" | "h265" | "hvc1" | "hev1" => Some(Self::Hevc),
            "av1" | "av01" => Some(Self::Av1),
            "vp9" | "vp09" => Some(Self::Vp9),
            "mpeg2video" | "mpeg2" => Some(Self::Mpeg2),
            "vc1" => Some(Self::Vc1),
            _ => None,
        }
    }

    /// The prefix of every decoder id of this codec.
    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
            Self::Vp9 => "vp9",
            Self::Mpeg2 => "mpeg2",
            Self::Vc1 => "vc1",
        }
    }

    /// The output codec this source codec is also, when it is one.
    pub fn video_codec(self) -> Option<VideoCodec> {
        match self {
            Self::H264 => Some(VideoCodec::H264),
            Self::Hevc => Some(VideoCodec::Hevc),
            Self::Av1 => Some(VideoCodec::Av1),
            _ => None,
        }
    }

    /// The deepest profile a hardware decoder may read; past 8 bits the boot probe decides.
    pub fn max_bit_depth(self) -> u32 {
        match self {
            Self::Mpeg2 | Self::Vc1 => 8,
            _ => 10,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Cpu,
    Vaapi,
    QsvVaapi,
    QsvD3d11,
    Cuda,
    D3d11Cpu,
    D3d11Native,
    D3d11Mf,
    Vt,
}

pub(crate) struct Decoder {
    pub id: &'static str,
    /// `None` is the software path, which decodes any codec.
    pub codec: Option<DecodeCodec>,
    pub kind: Kind,
}

impl Decoder {
    /// Descriptor `supports()`. [ts:backend/src/modules/streaming/transcoding/codec/decoders/qsv.ts:21]
    pub fn supported(&self, p: Platform) -> bool {
        match self.kind {
            Kind::Cpu | Kind::Vaapi | Kind::Cuda => true,
            Kind::QsvVaapi => p != Platform::Win32,
            Kind::QsvD3d11 | Kind::D3d11Cpu | Kind::D3d11Native | Kind::D3d11Mf => {
                p == Platform::Win32
            }
            Kind::Vt => p == Platform::Darwin,
        }
    }

    /// Frames stay on the GPU, so the probe downloads one. [ts:backend/src/modules/streaming/transcoding/codec/decoder-probe.ts:156-158]
    pub fn gpu_output(&self) -> bool {
        matches!(
            self.kind,
            Kind::Vaapi
                | Kind::QsvVaapi
                | Kind::QsvD3d11
                | Kind::Cuda
                | Kind::D3d11Native
                | Kind::D3d11Mf
        )
    }

    /// The backend the registry pairs it with. [ts:backend/src/modules/streaming/transcoding/codec/decoders/qsv.ts:8-70]
    pub fn hw(&self) -> HwAccel {
        match self.kind {
            Kind::Cpu => HwAccel::None,
            Kind::Vaapi => HwAccel::Vaapi,
            Kind::QsvVaapi | Kind::QsvD3d11 => HwAccel::Qsv,
            Kind::Cuda => HwAccel::Nvenc,
            Kind::D3d11Cpu | Kind::D3d11Native => HwAccel::Amf,
            Kind::D3d11Mf => HwAccel::Mf,
            Kind::Vt => HwAccel::Videotoolbox,
        }
    }

    pub fn max_bit_depth(&self) -> u32 {
        self.codec.map_or(10, DecodeCodec::max_bit_depth)
    }

    /// The id the boot probe reports this decoder's 10-bit decode under, if its codec has one.
    pub fn id_10bit(&self) -> Option<String> {
        (self.codec.is_some() && self.max_bit_depth() > 8).then(|| format!("{}{TEN_BIT}", self.id))
    }

    /// The id the boot probe reports this decoder's 4:2:2 decode under, probed for H.264 only.
    pub fn id_422(&self) -> Option<String> {
        (self.codec == Some(DecodeCodec::H264)).then(|| format!("{}{CHROMA_422}", self.id))
    }

    /// Runs here, reads `codec` at `depth`, and passed the boot probe at that depth.
    pub(crate) fn usable(&self, codec: DecodeCodec, depth: u32, caps: &HostCaps) -> bool {
        self.supported(caps.platform)
            && self.codec.is_none_or(|c| c == codec)
            && depth <= self.max_bit_depth()
            && !caps
                .disabled_decoders
                .iter()
                .any(|x| x == self.id || (depth > 8 && x.strip_suffix(TEN_BIT) == Some(self.id)))
    }

    /// Where decoded frames land; VideoToolbox reports CPU, the argv opts into its surface.
    pub fn surface(&self) -> Surface {
        match self.kind {
            Kind::Cpu | Kind::D3d11Cpu | Kind::Vt => Surface::Cpu,
            Kind::Vaapi | Kind::QsvVaapi => Surface::Vaapi,
            Kind::QsvD3d11 | Kind::D3d11Native | Kind::D3d11Mf => Surface::D3d11,
            Kind::Cuda => Surface::Cuda,
        }
    }

    pub fn input_args(&self, d: &Device) -> Vec<String> {
        let tail = ["-extra_hw_frames", "32", "-noautorotate"];
        match self.kind {
            Kind::Cpu => vec![],
            Kind::Vaapi => d
                .vaapi_init()
                .into_iter()
                .chain(strs(&[
                    "-filter_hw_device",
                    "va",
                    "-hwaccel",
                    "vaapi",
                    "-hwaccel_output_format",
                    "vaapi",
                    "-hwaccel_device",
                    "va",
                ]))
                .chain(strs(&tail))
                .collect(),
            Kind::QsvVaapi => d
                .qsv_init()
                .into_iter()
                .chain(strs(&[
                    "-filter_hw_device",
                    "qs",
                    "-hwaccel",
                    "vaapi",
                    "-hwaccel_output_format",
                    "vaapi",
                    "-hwaccel_device",
                    "va",
                ]))
                .chain(strs(&tail))
                .collect(),
            Kind::QsvD3d11 => Device::qsv_via_d3d11_init()
                .into_iter()
                .chain(strs(&[
                    "-filter_hw_device",
                    "qs",
                    "-hwaccel",
                    "d3d11va",
                    "-hwaccel_output_format",
                    "d3d11",
                    "-hwaccel_device",
                    "dx",
                ]))
                .chain(strs(&tail))
                .collect(),
            Kind::Cuda => d
                .cuda_hwaccel(true)
                .into_iter()
                .chain(strs(&["-threads", "1", "-noautorotate"]))
                .collect(),
            Kind::D3d11Cpu => strs(&["-hwaccel", "d3d11va", "-noautorotate"]),
            Kind::D3d11Native => Device::amf_d3d11_opencl_init()
                .into_iter()
                .chain(strs(&[
                    "-hwaccel",
                    "d3d11va",
                    "-hwaccel_output_format",
                    "d3d11",
                    "-hwaccel_device",
                    "dx",
                ]))
                .chain(strs(&tail))
                .collect(),
            // No -extra_hw_frames: Qualcomm's driver corrupts the picture with it.
            Kind::D3d11Mf => strs(&[
                "-hwaccel",
                "d3d11va",
                "-hwaccel_output_format",
                "d3d11",
                "-noautorotate",
            ]),
            Kind::Vt => {
                let mut a = strs(&["-hwaccel", "videotoolbox"]);
                // ffmpeg defaults AV1 to libdav1d, which ignores the hwaccel.
                if self.codec == Some(DecodeCodec::Av1) {
                    a.extend(strs(&["-c:v", "av1"]));
                }
                a.push("-noautorotate".into());
                a
            }
        }
    }
}

use DecodeCodec::{Av1, H264, Hevc, Mpeg2, Vc1, Vp9};
use Kind as K;

const fn dec(id: &'static str, codec: Option<DecodeCodec>, kind: Kind) -> Decoder {
    Decoder { id, codec, kind }
}

/// Registry order, then the Windows QSV/AMF/MF D3D11 variants the registry only looks up.
pub(crate) const DECODERS: &[Decoder] = &[
    dec("h264_qsv_decode", Some(H264), K::QsvVaapi),
    dec("hevc_qsv_decode", Some(Hevc), K::QsvVaapi),
    dec("av1_qsv_decode", Some(Av1), K::QsvVaapi),
    dec("vp9_qsv_decode", Some(Vp9), K::QsvVaapi),
    dec("mpeg2_qsv_decode", Some(Mpeg2), K::QsvVaapi),
    dec("vc1_qsv_decode", Some(Vc1), K::QsvVaapi),
    dec("h264_vaapi_decode", Some(H264), K::Vaapi),
    dec("hevc_vaapi_decode", Some(Hevc), K::Vaapi),
    dec("av1_vaapi_decode", Some(Av1), K::Vaapi),
    dec("vp9_vaapi_decode", Some(Vp9), K::Vaapi),
    dec("mpeg2_vaapi_decode", Some(Mpeg2), K::Vaapi),
    dec("vc1_vaapi_decode", Some(Vc1), K::Vaapi),
    dec("h264_cuda_decode", Some(H264), K::Cuda),
    dec("hevc_cuda_decode", Some(Hevc), K::Cuda),
    dec("av1_cuda_decode", Some(Av1), K::Cuda),
    dec("vp9_cuda_decode", Some(Vp9), K::Cuda),
    dec("mpeg2_cuda_decode", Some(Mpeg2), K::Cuda),
    dec("vc1_cuda_decode", Some(Vc1), K::Cuda),
    dec("h264_d3d11va_decode", Some(H264), K::D3d11Cpu),
    dec("hevc_d3d11va_decode", Some(Hevc), K::D3d11Cpu),
    dec("av1_d3d11va_decode", Some(Av1), K::D3d11Cpu),
    dec("vp9_d3d11va_decode", Some(Vp9), K::D3d11Cpu),
    dec("mpeg2_d3d11va_decode", Some(Mpeg2), K::D3d11Cpu),
    dec("vc1_d3d11va_decode", Some(Vc1), K::D3d11Cpu),
    dec("h264_videotoolbox_decode", Some(H264), K::Vt),
    dec("hevc_videotoolbox_decode", Some(Hevc), K::Vt),
    dec("av1_videotoolbox_decode", Some(Av1), K::Vt),
    dec("vp9_videotoolbox_decode", Some(Vp9), K::Vt),
    dec("mpeg2_videotoolbox_decode", Some(Mpeg2), K::Vt),
    dec("cpu", None, K::Cpu),
    dec("h264_qsv_d3d11_decode", Some(H264), K::QsvD3d11),
    dec("hevc_qsv_d3d11_decode", Some(Hevc), K::QsvD3d11),
    dec("av1_qsv_d3d11_decode", Some(Av1), K::QsvD3d11),
    dec("vp9_qsv_d3d11_decode", Some(Vp9), K::QsvD3d11),
    dec("mpeg2_qsv_d3d11_decode", Some(Mpeg2), K::QsvD3d11),
    dec("vc1_qsv_d3d11_decode", Some(Vc1), K::QsvD3d11),
    dec("h264_d3d11va_native_decode", Some(H264), K::D3d11Native),
    dec("hevc_d3d11va_native_decode", Some(Hevc), K::D3d11Native),
    dec("av1_d3d11va_native_decode", Some(Av1), K::D3d11Native),
    dec("vp9_d3d11va_native_decode", Some(Vp9), K::D3d11Native),
    dec("mpeg2_d3d11va_native_decode", Some(Mpeg2), K::D3d11Native),
    dec("vc1_d3d11va_native_decode", Some(Vc1), K::D3d11Native),
    dec("h264_d3d11va_mf_decode", Some(H264), K::D3d11Mf),
    dec("hevc_d3d11va_mf_decode", Some(Hevc), K::D3d11Mf),
    dec("av1_d3d11va_mf_decode", Some(Av1), K::D3d11Mf),
    dec("vp9_d3d11va_mf_decode", Some(Vp9), K::D3d11Mf),
    dec("mpeg2_d3d11va_mf_decode", Some(Mpeg2), K::D3d11Mf),
    dec("vc1_d3d11va_mf_decode", Some(Vc1), K::D3d11Mf),
];

/// `caps` without the decoders the source rules out: all of them when its metadata turns it
/// (ffmpeg only turns software frames), else those that cannot read its H.264 past 4:2:0.
pub(crate) fn caps_for_source<'a>(
    caps: &'a HostCaps,
    codec: Option<&str>,
    pixel_format: Option<&str>,
    turned: bool,
) -> Cow<'a, HostCaps> {
    if turned {
        let hardware = DECODERS.iter().filter(|d| d.id != "cpu");
        let mut caps = caps.clone();
        caps.disabled_decoders
            .extend(hardware.map(|d| d.id.to_string()));
        return Cow::Owned(caps);
    }
    let has = |chroma| pixel_format.is_some_and(|f| f.contains(chroma));
    let (full, half) = (has("444"), has("422"));
    if codec.and_then(DecodeCodec::from_source) != Some(H264) || !(full || half) {
        return Cow::Borrowed(caps);
    }
    let reads = |d: &Decoder| {
        half && d.hw() == caps.hw_accel
            && d.id_422()
                .is_some_and(|id| !caps.disabled_decoders.contains(&id))
    };
    let unable: Vec<String> = DECODERS
        .iter()
        .filter(|d| d.codec == Some(H264) && !reads(d))
        .map(|d| d.id.into())
        .collect();
    let mut caps = caps.clone();
    caps.disabled_decoders.extend(unable);
    Cow::Owned(caps)
}

/// The decoder a QSV encode path uses for HEVC: D3D11 on Windows, VAAPI-backed elsewhere.
/// [ts:backend/src/modules/streaming/transcoding/codec/decoders/index.ts:108-121]
pub(super) fn qsv_native_hevc(p: Platform) -> &'static Decoder {
    let id = if p == Platform::Win32 {
        "hevc_qsv_d3d11_decode"
    } else {
        "hevc_qsv_decode"
    };
    DECODERS.iter().find(|d| d.id == id).unwrap()
}

/// Decoder registry: same backend, then any other HW one, then CPU.
/// [ts:backend/src/modules/streaming/transcoding/codec/decoders/index.ts:66-103]
pub(crate) fn resolve_decoder(
    codec: DecodeCodec,
    depth: u32,
    preferred: HwAccel,
    caps: &HostCaps,
) -> &'static Decoder {
    let registry = DECODERS.iter().take_while(|d| d.id != "cpu");
    let usable = |d: &&Decoder| d.usable(codec, depth, caps);
    registry
        .clone()
        .filter(|d| d.hw() == preferred)
        .find(usable)
        .or_else(|| {
            (preferred != HwAccel::None)
                .then(|| {
                    registry
                        .filter(|d| d.hw() != preferred && d.hw() != HwAccel::None)
                        .find(usable)
                })
                .flatten()
        })
        .unwrap_or_else(|| find("cpu"))
}

/// A source codec as ffprobe names it: `None` for a reported codec no hardware decoder reads, an
/// unreported one is taken for H.264.
fn hw_codec(source: Option<&str>) -> Option<DecodeCodec> {
    match source.filter(|c| !c.is_empty()) {
        Some(c) => DecodeCodec::from_source(c),
        None => Some(DecodeCodec::H264),
    }
}

/// The decoder for a source codec as ffprobe names it (`hw_codec`; `None` decodes on the CPU).
pub(crate) fn source_decoder(
    source: Option<&str>,
    depth: u32,
    preferred: HwAccel,
    caps: &HostCaps,
) -> &'static Decoder {
    hw_codec(source).map_or_else(
        || find("cpu"),
        |c| resolve_decoder(c, depth, preferred, caps),
    )
}

/// Where a run whose argv forces `backend`'s frames decodes `source` at `bit_depth` (unknown: 8):
/// `backend` if the boot probe left it any decoder for both (D3D11 variants too), else the CPU.
pub(crate) fn decode_on(
    backend: HwAccel,
    source: Option<&str>,
    bit_depth: Option<u32>,
    caps: &HostCaps,
) -> HwAccel {
    let depth = bit_depth.unwrap_or(8);
    let decodes = hw_codec(source).is_some_and(|c| {
        DECODERS
            .iter()
            .any(|d| d.hw() == backend && d.usable(c, depth, caps))
    });
    if decodes { backend } else { HwAccel::None }
}

pub(crate) fn find(id: &str) -> &'static Decoder {
    DECODERS.iter().find(|d| d.id == id).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turned_source_is_decoded_on_the_cpu() {
        use HwAccel::*;
        let caps = HostCaps::default();
        for (codec, pixels) in [
            ("h264", "yuv420p"),
            ("h264", "yuv422p"),
            ("hevc", "yuv420p10le"),
        ] {
            let caps = caps_for_source(&caps, Some(codec), Some(pixels), true);
            for (hw, depth) in [Vaapi, Qsv, Nvenc, Amf, Videotoolbox]
                .into_iter()
                .flat_map(|hw| [(hw, 8), (hw, 10)])
            {
                let d = source_decoder(Some(codec), depth, hw, &caps);
                assert_eq!(d.id, "cpu", "{codec} {depth} {hw:?}");
            }
        }
    }

    #[test]
    fn every_codec_has_each_variant_the_pipeline_looks_up() {
        for c in [H264, Hevc, Av1, Vp9, Mpeg2, Vc1] {
            for suffix in [
                "_qsv_decode",
                "_qsv_d3d11_decode",
                "_d3d11va_native_decode",
                "_d3d11va_mf_decode",
            ] {
                find(&format!("{}{suffix}", c.name()));
            }
        }
    }

    #[test]
    fn source_names_collapse_to_one_codec() {
        assert_eq!(DecodeCodec::from_source("MPEG2VIDEO"), Some(Mpeg2));
        assert_eq!(DecodeCodec::from_source("vp09"), Some(Vp9));
        assert_eq!(DecodeCodec::from_source("vc1"), Some(Vc1));
        assert_eq!(DecodeCodec::from_source("wmv3"), None);
    }

    #[test]
    fn a_backend_decodes_only_what_its_probe_passed() {
        use HwAccel::{Nvenc, Qsv, Vaapi};
        let caps = |hw, disabled: &[&str]| HostCaps {
            hw_accel: hw,
            disabled_decoders: disabled.iter().map(|d| d.to_string()).collect(),
            ..HostCaps::default()
        };
        // An iGPU without AV1: its QSV and VAAPI descriptors failed the boot probe.
        let igpu = caps(Qsv, &["av1_qsv_decode", "av1_vaapi_decode"]);
        // Another backend that could decode it is not this run's: its argv is `backend`'s.
        let no_qsv = caps(Qsv, &["av1_qsv_decode"]);
        // Windows QSV decodes through its D3D11 variants, which the registry leaves out.
        let win = HostCaps {
            platform: Platform::Win32,
            ..caps(Qsv, &["av1_qsv_d3d11_decode"])
        };
        let all = caps(Nvenc, &[]);
        // A GPU that decodes H.264 only at 8 bits: its 10-bit run failed the boot probe.
        let no_hi10 = caps(Nvenc, &["h264_cuda_decode_10bit"]);
        let none = HwAccel::None;
        for (backend, codec, depth, c, want) in [
            (Qsv, Some("av1"), None, &igpu, none),
            (Vaapi, Some("av1"), None, &igpu, none),
            (Qsv, Some("hevc"), Some(10), &igpu, Qsv),
            (Qsv, Some("av1"), None, &no_qsv, none),
            (Vaapi, Some("av1"), None, &no_qsv, Vaapi),
            (Qsv, Some("hevc"), None, &win, Qsv),
            (Qsv, Some("av1"), None, &win, none),
            (Nvenc, Some("h264"), Some(10), &all, Nvenc),
            (Nvenc, Some("h264"), Some(10), &no_hi10, none),
            (Nvenc, Some("h264"), Some(8), &no_hi10, Nvenc),
            (Nvenc, Some("hevc"), Some(10), &no_hi10, Nvenc),
            // Past a codec's bit depth, or a codec no hardware decoder reads: the CPU.
            (Nvenc, Some("mpeg2video"), Some(10), &all, none),
            (Nvenc, Some("hevc"), Some(12), &all, none),
            (Nvenc, Some("mpeg4"), None, &all, none),
            // Unreported: taken for H.264.
            (Nvenc, None, None, &all, Nvenc),
            (none, Some("h264"), None, &all, none),
        ] {
            let got = decode_on(backend, codec, depth, c);
            assert_eq!(got, want, "{codec:?} at {depth:?} on {backend:?}");
        }
    }
}
