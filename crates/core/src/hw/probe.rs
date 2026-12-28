//! The ffmpeg commands of the boot detection, with the timeouts the TS gives each.
use super::Encoder;
use super::GpuDeint;
use super::decoders::{self, DecodeCodec, Decoder};
use super::device::Device;
use super::turn::Turn;
use crate::api::{HwAccel, Platform};
use crate::strs;

/// One ffmpeg invocation: argv after the binary, and the kill deadline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    pub args: Vec<String>,
    pub timeout_ms: u64,
}

pub fn cmd(args: Vec<String>, timeout_ms: u64) -> Cmd {
    Cmd { args, timeout_ms }
}

/// Argv pieces to one argv.
fn cat(parts: &[&[String]]) -> Vec<String> {
    parts.concat()
}

const QUIET: &[&str] = &["-hide_banner", "-loglevel", "error"];
// 320x240: AMD VCN rejects tinier frames. [ts:backend/src/modules/streaming/transcoding/hw-detect.ts:11-14]
const BLACK_INPUT: &[&str] = &["-f", "lavfi", "-i", "color=black:s=320x240:d=0.1"];
const ONE_FRAME_NULL: &[&str] = &["-frames:v", "1", "-f", "null", "-"];

/// `ffmpeg -encoders`, read for `libfdk_aac`. [ts:backend/src/modules/streaming/transcoding/audio-encoder-probe.ts:25-35]
pub fn encoders_listing() -> Cmd {
    cmd(strs(&["-hide_banner", "-encoders"]), 10_000)
}

/// One-frame encode per backend, in the platform's probe order: the first to pass is the backend.
/// [ts:backend/src/modules/streaming/transcoding/hw-detect.ts:20-138]
/// `media_foundation`: the host is Windows on ARM, where it is the only road to the GPU's encoder.
pub fn hw_tests(d: &Device, media_foundation: bool) -> Vec<(HwAccel, Cmd)> {
    let qsv_filter = if d.platform == Platform::Win32 {
        "format=nv12,hwupload,vpp_qsv=w=160:h=120:format=nv12"
    } else {
        "hwupload,format=qsv"
    };
    let qsv = cat(&[
        &strs(QUIET),
        &d.qsv_init(),
        &strs(&["-filter_hw_device", "qs"]),
        &strs(BLACK_INPUT),
        &strs(&["-vf", qsv_filter, "-c:v", "h264_qsv"]),
        &strs(ONE_FRAME_NULL),
    ]);
    let vaapi = cat(&[
        &strs(QUIET),
        &d.vaapi_init(),
        &strs(BLACK_INPUT),
        &strs(&["-filter_hw_device", "va", "-vf", "format=nv12,hwupload"]),
        &strs(&["-c:v", "h264_vaapi"]),
        &strs(ONE_FRAME_NULL),
    ]);
    // No -hwaccel on AMF: it probes the encoder only.
    let simple = |pre: &[&str], enc: &str| {
        cat(&[
            &strs(QUIET),
            &strs(pre),
            &strs(BLACK_INPUT),
            &strs(&["-c:v", enc]),
            &strs(ONE_FRAME_NULL),
        ])
    };
    let amf = simple(&[], "h264_amf");
    let cuda: Vec<String> = d.cuda_hwaccel(false);
    let nvenc = simple(
        &cuda.iter().map(String::as_str).collect::<Vec<_>>(),
        "h264_nvenc",
    );
    let vt = simple(&[], "h264_videotoolbox");
    let mf = cat(&[
        &strs(QUIET),
        &strs(BLACK_INPUT),
        &strs(&["-pix_fmt", "nv12", "-c:v", "h264_mf", "-hw_encoding", "1"]),
        &strs(ONE_FRAME_NULL),
    ]);
    let t = |h, a| (h, cmd(a, 10_000));
    let mut tests = match d.platform {
        Platform::Darwin => vec![t(HwAccel::Videotoolbox, vt)],
        Platform::Win32 => vec![
            t(HwAccel::Qsv, qsv),
            t(HwAccel::Amf, amf),
            t(HwAccel::Nvenc, nvenc),
        ],
        Platform::Linux => vec![
            t(HwAccel::Qsv, qsv),
            t(HwAccel::Vaapi, vaapi),
            t(HwAccel::Nvenc, nvenc),
        ],
    };
    if media_foundation && d.platform == Platform::Win32 {
        tests.push(t(HwAccel::Mf, mf));
    }
    tests
}

/// Backends whose encoders are worth probing: the detected one, the CPU, and VAAPI on QSV hosts.
/// [ts:backend/src/modules/streaming/transcoding/codec/encoder-probe.ts:88-105]
pub fn probeable(detected: HwAccel, hw: HwAccel) -> bool {
    hw == HwAccel::None || hw == detected || (detected == HwAccel::Qsv && hw == HwAccel::Vaapi)
}

/// VAAPI driver vendor string, logged at verbose level during device init.
/// [ts:backend/src/modules/streaming/transcoding/codec/encoder-probe.ts:51-80]
pub fn vaapi_driver_cmd(d: &Device) -> Cmd {
    cmd(
        cat(&[
            &strs(&["-hide_banner", "-loglevel", "verbose"]),
            &d.vaapi_init(),
            &strs(&["-f", "lavfi", "-i", "nullsrc=size=64x64:rate=1"]),
            &strs(ONE_FRAME_NULL),
        ]),
        10_000,
    )
}

/// One-frame encode of a descriptor through the device chain a session uses.
/// [ts:backend/src/modules/streaming/transcoding/codec/encoder-probe.ts:247-310]
pub fn encoder_cmd(e: &Encoder, d: &Device) -> Cmd {
    let pix = if e.ten_bit { "yuv420p10le" } else { "yuv420p" };
    let surface = if e.ten_bit { "p010le" } else { "nv12" };
    let lavfi = format!("nullsrc=size=320x180:rate=30,format={pix}");
    let lavfi_in = |dev: &str| strs(&["-filter_hw_device", dev, "-f", "lavfi", "-i", &lavfi]);
    let (input, filter) = match e.hw {
        HwAccel::Vaapi => (
            cat(&[&d.vaapi_init(), &lavfi_in("va")]),
            strs(&["-vf", &format!("format={surface},hwupload")]),
        ),
        HwAccel::Qsv => (
            cat(&[&d.qsv_init(), &lavfi_in("qs")]),
            strs(&["-vf", &format!("format={surface},hwupload,format=qsv")]),
        ),
        _ => (strs(&["-f", "lavfi", "-i", &lavfi]), vec![]),
    };
    cmd(
        cat(&[
            &strs(QUIET),
            &input,
            &strs(&["-frames:v", "1"]),
            &filter,
            &strs(e.args),
            &strs(&["-f", "null", "-"]),
        ]),
        10_000,
    )
}

/// Software encoder for the one-frame bitstream each decoder probe decodes.
fn sample_encoder(c: DecodeCodec) -> (&'static str, &'static str) {
    match c {
        DecodeCodec::H264 => ("libx264", "h264"),
        DecodeCodec::Hevc => ("libx265", "hevc"),
        DecodeCodec::Av1 => ("libsvtav1", "ivf"),
        DecodeCodec::Vp9 => ("libvpx-vp9", "ivf"),
        DecodeCodec::Mpeg2 => ("mpeg2video", "m2v"),
        // No ffmpeg encoder: `decoder_sample_file` supplies the bytes.
        DecodeCodec::Vc1 => ("", "vc1"),
    }
}

/// What a decoder probe's one-frame sample holds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sample {
    Eight,
    Ten,
    /// 8-bit 4:2:2.
    Half,
}

impl Sample {
    /// Name suffix, encoder pixel format, and the format a GPU surface downloads in.
    fn parts(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Eight => ("", "yuv420p", "nv12"),
            Self::Ten => ("-10bit", "yuv420p10le", "p010le"),
            Self::Half => ("-422", "yuv422p", "nv16"),
        }
    }
}

pub fn decoder_sample_name(c: DecodeCodec, sample: Sample, pid: u32) -> String {
    let suffix = sample.parts().0;
    format!(
        "fliks-decoder-probe-{}{suffix}-{pid}.{}",
        c.name(),
        sample_encoder(c).1
    )
}

/// A probe sample ffmpeg cannot encode: the bytes to write instead of running `decoder_sample_cmd`.
pub fn decoder_sample_file(c: DecodeCodec) -> Option<&'static [u8]> {
    (c == DecodeCodec::Vc1).then_some(include_bytes!("../../assets/probe.vc1"))
}

/// [ts:backend/src/modules/streaming/transcoding/codec/decoder-probe.ts:105-150]
pub fn decoder_sample_cmd(c: DecodeCodec, sample: Sample, path: &str) -> Cmd {
    cmd(
        strs(&[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "nullsrc=size=320x180:rate=30",
            "-frames:v",
            "1",
            "-c:v",
            sample_encoder(c).0,
            "-pix_fmt",
            sample.parts().1,
            path,
        ]),
        10_000,
    )
}

/// [ts:backend/src/modules/streaming/transcoding/codec/decoder-probe.ts:156-190]
/// Warnings stay on: a hwaccel that cannot set up falls back to the CPU and only says so there.
pub fn decoder_cmd(dec: &Decoder, d: &Device, kind: Sample, sample: &str) -> Cmd {
    let mut a = strs(&["-hide_banner", "-loglevel", "warning"]);
    a.extend(dec.input_args(d));
    if dec.codec == Some(DecodeCodec::Vc1) {
        a.extend(strs(&["-f", "vc1"]));
    }
    a.extend(strs(&["-i", sample, "-frames:v", "1"]));
    if dec.gpu_output() {
        let pix = kind.parts().2;
        a.extend(strs(&["-vf", &format!("hwdownload,format={pix}")]));
    }
    a.extend(strs(&["-f", "null", "-"]));
    cmd(a, 10_000)
}

/// Whether a `decoder_cmd` run decoded on its hwaccel: ffmpeg exits 0 after a silent CPU fallback.
pub fn hw_decoded(ok: bool, stderr: &str) -> bool {
    ok && !stderr.contains("Failed setup for format")
}

/// A picture asymmetric both ways, of a height no surface is aligned to (a wrong pad shows).
pub fn turn_sample_cmd(c: DecodeCodec, sample: Sample, path: &str) -> Cmd {
    cmd(
        strs(&[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=30",
            "-frames:v",
            "1",
            "-c:v",
            sample_encoder(c).0,
            "-pix_fmt",
            sample.parts().1,
            path,
        ]),
        10_000,
    )
}

pub fn turn_sample_name(c: DecodeCodec, pid: u32) -> String {
    format!(
        "fliks-turn-probe-{}-{pid}.{}",
        c.name(),
        sample_encoder(c).1
    )
}

/// Each of `turns` done by the card against the same done by ffmpeg: one PSNR line per turn.
pub fn turn_cmd(dec: &Decoder, d: &Device, kind: Sample, turns: &[Turn], sample: &str) -> Cmd {
    let (_, planar, surface) = kind.parts();
    let n = turns.len();
    let pads = |p: &str| (0..n).map(|k| format!("[{p}{k}]")).collect::<String>();
    let mut graph = format!("[0:v]split={n}{};[1:v]split={n}{}", pads("a"), pads("b"));
    for (k, t) in turns.iter().enumerate() {
        let hw = t.filter(dec.surface()).unwrap_or_default();
        graph += &format!(
            ";[a{k}]{hw},hwdownload,format={surface},format={planar}[h{k}];[b{k}]{}[s{k}];[h{k}][s{k}]psnr[o{k}]",
            t.software()
        );
    }
    let mut a = strs(&["-hide_banner", "-loglevel", "info", "-nostats"]);
    a.extend(dec.input_args(d));
    a.extend(strs(&["-i", sample, "-i", sample, "-lavfi", &graph]));
    for k in 0..n {
        a.extend(strs(&["-map", &format!("[o{k}]"), "-f", "null", "-"]));
    }
    cmd(a, 20_000)
}

/// Under this, the card's turned picture is not ffmpeg's: wrong way, colours or a padded edge.
const TURN_MIN_PSNR: f64 = 35.0;

/// Whether a `turn_cmd` run of `turns` turns gave every one right.
pub fn turned_right(ok: bool, stderr: &str, turns: usize) -> bool {
    let scores: Vec<f64> = stderr
        .lines()
        .filter_map(|l| l.split_once("PSNR ")?.1.split_once("min:"))
        .filter_map(|(_, v)| v.split_whitespace().next()?.parse().ok())
        .collect();
    hw_decoded(ok, stderr) && scores.len() == turns && scores.iter().all(|s| *s >= TURN_MIN_PSNR)
}

/// HEVC Main10 PQ/BT.2020 sample shared by the tone-map probes.
/// [ts:backend/src/modules/streaming/transcoding/codec/hdr-probe-sample.ts:9-45]
pub fn hdr_sample_cmd(path: &str) -> Cmd {
    cmd(
        strs(&[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "nullsrc=size=320x180:rate=30,format=yuv420p10le",
            "-frames:v",
            "8",
            "-c:v",
            "libx265",
            "-color_primaries",
            "bt2020",
            "-color_trc",
            "smpte2084",
            "-colorspace",
            "bt2020nc",
            "-x265-params",
            "hdr-opt=1:repeat-headers=1:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1):max-cll=1000,400",
            path,
        ]),
        15_000,
    )
}

pub fn hdr_sample_name(probe: &str, pid: u32) -> String {
    format!("fliks-{probe}-probe-{pid}.hevc")
}

pub fn qsv_native_decode_args(d: &Device) -> Vec<String> {
    decoders::qsv_native_hevc(d.platform).input_args(d)
}

pub fn vaapi_decode_args(d: &Device) -> Vec<String> {
    decoders::find("hevc_vaapi_decode").input_args(d)
}

fn tail_enc(enc: &[&str], frames: &str) -> Vec<String> {
    cat(&[
        &strs(&["-c:v"]),
        &strs(enc),
        &strs(&[
            "-preset",
            "veryfast",
            "-frames:v",
            frames,
            "-f",
            "null",
            "-",
        ]),
    ])
}

/// Is the iGPU's fixed-function tone-map LUT usable (`vpp_qsv=tonemap=1`).
/// [ts:backend/src/modules/streaming/transcoding/codec/vpp-qsv-probe.ts:30-54]
pub fn vpp_qsv_cmd(d: &Device, sample: &str) -> Cmd {
    cmd(
        cat(&[
            &strs(QUIET),
            &qsv_native_decode_args(d),
            &strs(&["-i", sample, "-vf"]),
            &strs(&["hwmap=derive_device=qsv,vpp_qsv=tonemap=1:w=320:h=176:format=nv12"]),
            &tail_enc(&["h264_qsv"], "1"),
        ]),
        15_000,
    )
}

/// `tonemap_opencl` on the VAAPI-derived bridge: plain, with a CPU crop prefix, HDR10 target.
/// [ts:backend/src/modules/streaming/transcoding/codec/tonemap-opencl-probe.ts:48-160]
pub fn tonemap_opencl_cmds(hw: HwAccel, d: &Device, sample: &str) -> [Cmd; 3] {
    let qsv = hw == HwAccel::Qsv;
    let decode = if qsv {
        qsv_native_decode_args(d)
    } else {
        vaapi_decode_args(d)
    };
    let base = cat(&[
        &strs(QUIET),
        &decode,
        &strs(&["-init_hw_device", "opencl=ocl:0.0", "-i", sample, "-vf"]),
    ]);
    let reverse = if qsv {
        "hwmap=derive_device=qsv:mode=write:reverse=1:extra_hw_frames=16,format=qsv"
    } else {
        "hwmap=derive_device=vaapi:mode=write:reverse=1,format=vaapi"
    };
    let (h264, hevc) = if qsv {
        ("h264_qsv", "hevc_qsv")
    } else {
        ("h264_vaapi", "hevc_vaapi")
    };
    let sdr = "tonemap_opencl=format=nv12:p=bt709:t=bt709:m=bt709:tonemap=reinhard:desat=0";
    let mk = |vf: String, enc: &[&str]| {
        let mut a = base.clone();
        a.push(vf);
        a.extend(tail_enc(enc, "1"));
        cmd(a, 20_000)
    };
    [
        mk(
            format!(
                "scale_vaapi=w=288:h=160:extra_hw_frames=24,hwmap=derive_device=opencl:mode=read,{sdr},{reverse}"
            ),
            &[h264],
        ),
        mk(
            format!(
                "hwdownload,format=p010le,crop=288:160:16:8,hwupload=derive_device=vaapi,scale_vaapi=w=288:h=160:extra_hw_frames=24,hwmap=derive_device=opencl:mode=read,{sdr},{reverse}"
            ),
            &[h264],
        ),
        mk(
            format!(
                "scale_vaapi=w=288:h=160:extra_hw_frames=24,hwmap=derive_device=opencl:mode=read,tonemap_opencl=format=p010:t=smpte2084:p=bt2020:m=bt2020:r=tv:apply_dovi=1,{reverse}"
            ),
            &[hevc, "-profile:v", "main10"],
        ),
    ]
}

/// Standalone `tonemap_opencl` for NVENC and AMF: `[sdr, hdr10]`.
/// [ts:backend/src/modules/streaming/transcoding/codec/opencl-tonemap-probe.ts:25-72]
pub fn opencl_tonemap_cmds(hw: HwAccel, d: &Device, sample: &str) -> [Cmd; 2] {
    let decode = match hw {
        HwAccel::Nvenc => d.cuda_hwaccel(true),
        HwAccel::Amf => strs(&["-hwaccel", "d3d11va"]),
        _ => vec![],
    };
    let download = if hw == HwAccel::Nvenc {
        "hwdownload,format=p010le,"
    } else {
        ""
    };
    let mk = |vf: String| {
        cmd(
            cat(&[
                &strs(QUIET),
                &decode,
                &d.opencl_tonemap_init(),
                &strs(&["-i", sample, "-vf", &vf]),
                &strs(ONE_FRAME_NULL),
            ]),
            20_000,
        )
    };
    [
        mk(format!(
            "{download}format=p010le,hwupload,tonemap_opencl=t=bt709:m=bt709:p=bt709:tonemap=hable:desat=0:format=nv12,hwdownload,format=nv12"
        )),
        mk(format!(
            "{download}format=p010le,hwupload,tonemap_opencl=format=p010:t=smpte2084:p=bt2020:m=bt2020:r=tv:apply_dovi=1,hwdownload,format=p010le"
        )),
    ]
}

/// Windows QSV D3D11 to OpenCL bridge: `[sdr, hdr10]`.
/// [ts:backend/src/modules/streaming/transcoding/codec/qsv-opencl-probe.ts:25-98]
pub fn qsv_opencl_cmds(sample: &str) -> [Cmd; 2] {
    let mk = |vf: &str, enc: &[&str]| {
        cmd(
            cat(&[
                &strs(QUIET),
                &strs(&[
                    "-init_hw_device",
                    "d3d11va=dx",
                    "-init_hw_device",
                    "qsv=qs@dx",
                    "-init_hw_device",
                    "opencl=ocl@dx",
                    "-filter_hw_device",
                    "ocl",
                    "-hwaccel",
                    "d3d11va",
                    "-hwaccel_output_format",
                    "d3d11",
                    "-hwaccel_device",
                    "dx",
                    "-i",
                    sample,
                    "-vf",
                    vf,
                ]),
                &tail_enc(enc, "1"),
            ]),
            15_000,
        )
    };
    [
        mk(
            "hwmap=derive_device=qsv,vpp_qsv=w=320:h=176:format=p010le,hwmap=derive_device=opencl,tonemap_opencl=tonemap=hable:t=bt709:m=bt709:p=bt709:format=nv12:desat=0,hwmap=derive_device=qsv:mode=write:reverse=1:extra_hw_frames=16,format=qsv",
            &["h264_qsv"],
        ),
        mk(
            "hwmap=derive_device=qsv,vpp_qsv=w=320:h=176:format=p010le,hwmap=derive_device=opencl,tonemap_opencl=format=p010:t=smpte2084:p=bt2020:m=bt2020:r=tv:apply_dovi=1,hwmap=derive_device=qsv:mode=write:reverse=1:extra_hw_frames=16,format=qsv",
            &["hevc_qsv", "-profile:v", "main10"],
        ),
    ]
}

/// libplacebo (Vulkan) tone-map chain of a no-base Dolby Vision session on VAAPI.
/// [ts:backend/src/modules/streaming/transcoding/codec/vulkan-tonemap-probe.ts:19-56]
pub fn vulkan_cmd(d: &Device, sample: &str) -> Cmd {
    cmd(
        cat(&[
            &strs(QUIET),
            &d.vulkan_init(),
            &strs(&[
                "-hwaccel",
                "vaapi",
                "-hwaccel_output_format",
                "vaapi",
                "-hwaccel_device",
                "va",
                "-i",
                sample,
                "-vf",
                "hwmap=derive_device=drm,format=drm_prime,libplacebo=w=320:h=-2:upscaler=none:downscaler=none:format=bgra:tonemapping=mobius:peak_detect=0:color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=pc:apply_dolbyvision=0,format=vulkan,hwmap=derive_device=vaapi,format=vaapi,scale_vaapi=format=nv12:out_range=tv",
            ]),
            &strs(ONE_FRAME_NULL),
        ]),
        20_000,
    )
}

/// `tonemap_cuda` zero-copy chain: `[sdr, hdr10]`.
/// [ts:backend/src/modules/streaming/transcoding/codec/cuda-tonemap-probe.ts:20-48]
pub fn cuda_cmds() -> [Cmd; 2] {
    let mk = |vf: &str| {
        cmd(
            strs(&[
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "nullsrc=size=320x180:rate=30",
                "-vf",
                vf,
                "-frames:v",
                "1",
                "-f",
                "null",
                "-",
            ]),
            15_000,
        )
    };
    [
        mk(
            "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc,format=p010le,hwupload_cuda,scale_cuda=w=160:h=-2:format=p010le,tonemap_cuda=format=nv12:p=bt709:t=bt709:m=bt709:tonemap=hable:desat=0:apply_dovi=0,hwdownload,format=nv12",
        ),
        mk(
            "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc,format=p010le,hwupload_cuda,scale_cuda=w=160:h=-2:format=p010le,tonemap_cuda=format=p010:t=smpte2084:p=bt2020:m=bt2020:r=tv:apply_dovi=1,hwdownload,format=p010le",
        ),
    ]
}

/// AMD D3D11 to OpenCL zero-copy chain: SDR tone-map then 10-bit scale; both must pass.
/// [ts:backend/src/modules/streaming/transcoding/codec/amf-opencl-probe.ts:32-91]
pub fn amf_opencl_cmds(sample: &str) -> [Cmd; 2] {
    let decode = decoders::find("hevc_d3d11va_native_decode").input_args(&Device {
        platform: Platform::Win32,
        render_node: None,
        opencl_device: None,
        cuda_index: None,
    });
    let mk = |vf: &str, enc: &[&str]| {
        cmd(
            cat(&[
                &strs(QUIET),
                &decode,
                &strs(&["-i", sample, "-vf", vf, "-c:v"]),
                &strs(enc),
                &strs(&["-frames:v", "2", "-f", "null", "-"]),
            ]),
            15_000,
        )
    };
    [
        mk(
            "hwmap=derive_device=opencl:mode=read,scale_opencl=w=320:h=180,tonemap_opencl=format=nv12:p=bt709:t=bt709:m=bt709:tonemap=mobius:desat=0:apply_dovi=0,hwmap=derive_device=d3d11va:mode=write:reverse=1,format=d3d11",
            &["h264_amf"],
        ),
        mk(
            "hwmap=derive_device=opencl:mode=read,scale_opencl=w=320:h=180:format=p010le,hwmap=derive_device=d3d11va:mode=write:reverse=1,format=d3d11",
            &["hevc_amf", "-profile:v", "main10"],
        ),
    ]
}

/// D3D11 decode, GPU scale or tone-map, Media Foundation encode: the zero-copy chains of a session.
pub fn mf_d3d11_cmds(d: &Device, sample: &str) -> [Cmd; 2] {
    let decode = decoders::find("hevc_d3d11va_mf_decode").input_args(d);
    let mk = |vf: &str| {
        cmd(
            cat(&[
                &strs(QUIET),
                &decode,
                &strs(&[
                    "-i",
                    sample,
                    "-vf",
                    vf,
                    "-c:v",
                    "h264_mf",
                    "-hw_encoding",
                    "1",
                ]),
                &strs(&["-frames:v", "2", "-f", "null", "-"]),
            ]),
            15_000,
        )
    };
    [
        mk("scale_d3d11=w=320:h=180:format=nv12"),
        mk(
            "scale_d3d11=w=320:h=180,tonemap_d3d11=format=nv12:p=bt709:t=bt709:m=bt709:tonemap=hable:apply_dovi=0",
        ),
    ]
}

/// One deinterlace of interlaced-flagged frames through each backend's filter, as a session runs it.
pub fn deinterlace_cmd(g: GpuDeint, d: &Device) -> Cmd {
    let lavfi = strs(&["-f", "lavfi", "-i", "nullsrc=size=320x180:rate=30"]);
    let up = "format=nv12,setfield=tff,";
    let down = "hwdownload,format=nv12";
    let (init, dev, vf) = match g {
        GpuDeint::Vaapi => (
            d.vaapi_init(),
            "va",
            format!("{up}hwupload,{},{down}", g.filter().unwrap()),
        ),
        GpuDeint::Qsv => (
            d.qsv_init(),
            "qs",
            format!(
                "{up}hwupload=extra_hw_frames=16,vpp_qsv={}format=nv12,{down}",
                g.vpp_opts()
            ),
        ),
        GpuDeint::Cuda => (
            vec![],
            "",
            format!("{up}hwupload_cuda,{},{down}", g.filter().unwrap()),
        ),
        GpuDeint::Videotoolbox => (
            strs(&["-init_hw_device", "videotoolbox=vt"]),
            "vt",
            format!("{up}hwupload,{},{down}", g.filter().unwrap()),
        ),
    };
    let filter_dev = if dev.is_empty() {
        vec![]
    } else {
        strs(&["-filter_hw_device", dev])
    };
    cmd(
        cat(&[
            &strs(QUIET),
            &init,
            &filter_dev,
            &lavfi,
            &strs(&["-frames:v", "2", "-vf", &vf, "-f", "null", "-"]),
        ]),
        10_000,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_that_turns_wrong_or_refuses_proves_no_turn() {
        let line = |min| format!("[Parsed_psnr_0 @ 0x1] PSNR y:40 average:40 min:{min} max:inf\n");
        let right = line("57.1").repeat(3);
        assert!(turned_right(true, &right, 3));
        assert!(!turned_right(
            true,
            &(line("57.1").repeat(2) + &line("6.3")),
            3
        ));
        assert!(!turned_right(false, "Function not implemented", 3));
    }
}
