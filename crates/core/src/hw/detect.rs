//! The boot probe chain: pick a backend, then probe decoders, encoders and tone-map paths.
//! [ts:backend/src/modules/streaming/transcoding/transcoding.service.ts:140-170,297-375]
use super::GpuDeint;
use super::decoders::{DECODERS, DecodeCodec, Decoder};
use super::device::Device;
use super::encoders::ENCODERS;
use super::parse;
use super::probe::{self, Cmd, Sample};
use super::turn::{MIRRORS, ROTATIONS};
use crate::api::{Capabilities, Gpu, GpuDevice, HostCaps, HwAccel, Platform};
use std::future::Future;
use std::path::Path;

/// What one ffmpeg run did: `ok` is exit status 0 within the deadline.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// IO the chain needs; the engine spawns ffmpeg and deletes sample files, tests replay fixtures.
pub trait Runner: Sync {
    fn run(&self, cmd: &Cmd) -> impl Future<Output = Outcome> + Send;
    fn remove(&self, path: &str) -> impl Future<Output = ()> + Send;
    /// Writes a bundled probe sample; false when it cannot.
    fn write(&self, path: &str, bytes: &[u8]) -> impl Future<Output = bool> + Send;
}

/// The probe results, as `HostCaps` reads them plus the lists `Capabilities` reports.
#[derive(Debug, Clone, PartialEq)]
pub struct Detected {
    pub hw_accel: HwAccel,
    pub platform: Platform,
    pub libfdk_aac: bool,
    pub vaapi_writes_hdr_metadata: bool,
    pub probes: Vec<String>,
    pub encoders: Vec<String>,
    pub decoders: Vec<String>,
    pub disabled_encoders: Vec<String>,
    pub disabled_decoders: Vec<String>,
    /// Each backend test that failed, as `backend: ffmpeg errors`.
    pub rejected: Vec<String>,
}

fn sample_path(tmp: &str, name: &str) -> String {
    Path::new(tmp).join(name).to_string_lossy().into_owned()
}

#[derive(Default)]
struct Flags {
    tonemap_opencl: bool,
    tonemap_opencl_crop: bool,
    tonemap_opencl_hdr10: bool,
    qsv_opencl: bool,
    qsv_opencl_hdr10: bool,
    vpp_qsv: bool,
    vulkan: bool,
    cuda: bool,
    cuda_hdr10: bool,
    opencl: bool,
    opencl_hdr10: bool,
    amf_opencl: bool,
    mf_d3d11: bool,
    mf_tonemap_d3d11: bool,
    deinterlace_vaapi: bool,
    deinterlace_qsv: bool,
    bwdif_cuda: bool,
    bwdif_videotoolbox: bool,
    turn: bool,
    turn_10bit: bool,
    mirror: bool,
    mirror_10bit: bool,
}

/// Runs the whole chain. Failures only turn a flag off; nothing here aborts. Serial where the TS
/// parallelises CPU probes (the result does not depend on it).
pub async fn detect<R: Runner>(dev: &Device, tmp_dir: &str, pid: u32, r: &R) -> Detected {
    detect_only(dev, tmp_dir, pid, r, None, false).await
}

/// [`detect`] limited to one backend's test (`only`), for a card that must not fall through to another.
pub async fn detect_only<R: Runner>(
    dev: &Device,
    tmp_dir: &str,
    pid: u32,
    r: &R,
    only: Option<HwAccel>,
    media_foundation: bool,
) -> Detected {
    let platform = dev.platform;
    let mut hw_accel = HwAccel::None;
    let mut rejected = vec![];
    for (hw, cmd) in probe::hw_tests(dev, media_foundation) {
        if only.is_some_and(|o| o != hw) {
            continue;
        }
        let o = r.run(&cmd).await;
        if o.ok {
            hw_accel = hw;
            break;
        }
        let why: Vec<&str> = o
            .stderr
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let why = if why.is_empty() {
            "no output".into()
        } else {
            why.join("; ")
        };
        rejected.push(format!("{}: {why}", hw.as_str()));
    }

    let libfdk_aac = has_libfdk(r).await;
    let decoders = probe_decoders(dev, hw_accel, tmp_dir, pid, r).await;
    let (encoders, ihd) = probe_encoders(dev, hw_accel, r).await;
    let mut f = probe_tonemap(dev, hw_accel, tmp_dir, pid, r).await;
    probe_deinterlace(dev, hw_accel, &mut f, r).await;
    probe_turn(dev, hw_accel, &decoders, tmp_dir, pid, &mut f, r).await;

    let ok_encoders: Vec<&str> = ENCODERS
        .iter()
        .zip(&encoders)
        .filter(|(_, ok)| **ok)
        .map(|(e, _)| e.id)
        .collect();
    let split = |ids: Vec<&str>, all: Vec<&str>| -> (Vec<String>, Vec<String>) {
        let on = ids.iter().map(|s| s.to_string()).collect();
        let off = all
            .into_iter()
            .filter(|i| !ids.contains(i))
            .map(String::from)
            .collect();
        (on, off)
    };
    let (enc_on, enc_off) = split(ok_encoders, ENCODERS.iter().map(|e| e.id).collect());
    let (dec_on, dec_off): (Vec<_>, Vec<_>) = decoders.into_iter().partition(|(_, ok)| *ok);
    let ids = |v: Vec<(String, bool)>| v.into_iter().map(|(id, _)| id).collect();
    let (dec_on, dec_off) = (ids(dec_on), ids(dec_off));
    let names = [
        ("turn", f.turn),
        ("turn10bit", f.turn_10bit),
        ("mirror", f.mirror),
        ("mirror10bit", f.mirror_10bit),
        ("tonemapOpencl", f.tonemap_opencl),
        ("tonemapOpenclCrop", f.tonemap_opencl_crop),
        ("tonemapOpenclHdr10", f.tonemap_opencl_hdr10),
        ("qsvOpencl", f.qsv_opencl),
        ("qsvOpenclHdr10", f.qsv_opencl_hdr10),
        ("vppQsv", f.vpp_qsv),
        ("vulkan", f.vulkan),
        ("cuda", f.cuda),
        ("cudaHdr10", f.cuda_hdr10),
        ("opencl", f.opencl),
        ("openclHdr10", f.opencl_hdr10),
        ("amfOpencl", f.amf_opencl),
        ("mfD3d11", f.mf_d3d11),
        ("tonemapD3d11", f.mf_tonemap_d3d11),
        (GpuDeint::Vaapi.probe_name(), f.deinterlace_vaapi),
        (GpuDeint::Qsv.probe_name(), f.deinterlace_qsv),
        (GpuDeint::Cuda.probe_name(), f.bwdif_cuda),
        (GpuDeint::Videotoolbox.probe_name(), f.bwdif_videotoolbox),
    ];
    Detected {
        hw_accel,
        platform,
        libfdk_aac,
        vaapi_writes_hdr_metadata: ihd,
        probes: names
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(n, _)| n.to_string())
            .collect(),
        encoders: enc_on,
        decoders: dec_on,
        disabled_encoders: enc_off,
        disabled_decoders: dec_off,
        rejected,
    }
}

async fn has_libfdk<R: Runner>(r: &R) -> bool {
    let o = r.run(&probe::encoders_listing()).await;
    o.ok && parse::has_libfdk_aac(&o.stdout)
}

/// Each decoder id, then its `_10bit` id (codecs with a 10-bit profile) and `_422` id (H.264), with whether it
/// decoded the sample. [ts:backend/src/modules/streaming/transcoding/codec/decoder-probe.ts:33-100]
async fn probe_decoders<R: Runner>(
    dev: &Device,
    hw: HwAccel,
    tmp: &str,
    pid: u32,
    r: &R,
) -> Vec<(String, bool)> {
    let mut samples = Samples {
        tmp: tmp.into(),
        pid,
        made: vec![],
    };
    let mut out = vec![];
    for d in DECODERS {
        let codec = d.codec.unwrap_or(DecodeCodec::H264);
        // The Media Foundation chain is only ever built for its own backend.
        let ok = d.supported(dev.platform)
            && (d.hw() != HwAccel::Mf || hw == HwAccel::Mf)
            && probe_decoder(d, codec, Sample::Eight, dev, &mut samples, r).await;
        out.push((d.id.to_string(), ok));
        if let Some(id) = d.id_10bit() {
            let deep = ok && probe_decoder(d, codec, Sample::Ten, dev, &mut samples, r).await;
            out.push((id, deep));
        }
        if let Some(id) = d.id_422() {
            let half = ok && probe_decoder(d, codec, Sample::Half, dev, &mut samples, r).await;
            out.push((id, half));
        }
    }
    for p in samples.made.iter().filter_map(|(_, _, p)| p.as_ref()) {
        r.remove(p).await;
    }
    out
}

/// Probe samples made so far, per codec and format; `None` when ffmpeg could not make one.
struct Samples {
    tmp: String,
    pid: u32,
    made: Vec<(DecodeCodec, Sample, Option<String>)>,
}

impl Samples {
    async fn get<R: Runner>(&mut self, c: DecodeCodec, kind: Sample, r: &R) -> Option<String> {
        if let Some((_, _, p)) = self.made.iter().find(|(k, s, _)| *k == c && *s == kind) {
            return p.clone();
        }
        let path = sample_path(&self.tmp, &probe::decoder_sample_name(c, kind, self.pid));
        let made = match probe::decoder_sample_file(c) {
            Some(bytes) => r.write(&path, bytes).await,
            None => r.run(&probe::decoder_sample_cmd(c, kind, &path)).await.ok,
        };
        if !made {
            r.remove(&path).await;
        }
        let p = made.then_some(path);
        self.made.push((c, kind, p.clone()));
        p
    }
}

async fn probe_decoder<R: Runner>(
    d: &Decoder,
    codec: DecodeCodec,
    kind: Sample,
    dev: &Device,
    samples: &mut Samples,
    r: &R,
) -> bool {
    let Some(sample) = samples.get(codec, kind, r).await else {
        return false;
    };
    let o = r.run(&probe::decoder_cmd(d, dev, kind, &sample)).await;
    probe::hw_decoded(o.ok, &o.stderr)
}

/// One flag per encoder, plus whether VAAPI runs Intel's iHD driver.
/// [ts:backend/src/modules/streaming/transcoding/codec/encoder-probe.ts:112-185]
async fn probe_encoders<R: Runner>(dev: &Device, hw: HwAccel, r: &R) -> (Vec<bool>, bool) {
    let todo = |e: &super::Encoder| probe::probeable(hw, e.hw);
    let want_ihd = ENCODERS
        .iter()
        .any(|e| todo(e) && e.hw == HwAccel::Vaapi && e.ten_bit);
    let ihd = want_ihd && {
        let o = r.run(&probe::vaapi_driver_cmd(dev)).await;
        o.ok && parse::vaapi_driver_is_intel_ihd(&o.stderr)
    };
    let mut out = vec![];
    for e in ENCODERS {
        let ok =
            todo(e) && e.supported(dev.platform) && r.run(&probe::encoder_cmd(e, dev)).await.ok;
        out.push(ok);
    }
    (out, ihd)
}

/// The card's turns of what it decodes, H.264 at 8 bits and HEVC at 10, checked pixel by pixel.
async fn probe_turn<R: Runner>(
    dev: &Device,
    hw: HwAccel,
    decoders: &[(String, bool)],
    tmp: &str,
    pid: u32,
    f: &mut Flags,
    r: &R,
) {
    let backend = match hw {
        HwAccel::Vaapi => "vaapi",
        // Windows QSV decodes to D3D11 surfaces, which no transpose here takes.
        HwAccel::Qsv if dev.platform != Platform::Win32 => "qsv",
        HwAccel::Nvenc => "cuda",
        _ => return,
    };
    let depths = [
        (DecodeCodec::H264, Sample::Eight, &mut f.turn, &mut f.mirror),
        (
            DecodeCodec::Hevc,
            Sample::Ten,
            &mut f.turn_10bit,
            &mut f.mirror_10bit,
        ),
    ];
    for (codec, kind, turn, mirror) in depths {
        // As a session picks it: a QSV run falls back to the card's VAAPI decoder.
        let fallback = (hw == HwAccel::Qsv).then_some("vaapi");
        let Some(id) = std::iter::once(backend)
            .chain(fallback)
            .map(|b| format!("{}_{b}_decode", codec.name()))
            .find(|id| {
                let proven = match kind {
                    Sample::Ten => format!("{id}_10bit"),
                    _ => id.clone(),
                };
                decoders.iter().any(|(i, ok)| *i == proven && *ok)
            })
        else {
            continue;
        };
        let sample = sample_path(tmp, &probe::turn_sample_name(codec, pid));
        if r.run(&probe::turn_sample_cmd(codec, kind, &sample))
            .await
            .ok
        {
            let dec = super::decoders::find(&id);
            for (turns, right) in [(&ROTATIONS[..], turn), (&MIRRORS[..], mirror)] {
                let o = r
                    .run(&probe::turn_cmd(dec, dev, kind, turns, &sample))
                    .await;
                *right = probe::turned_right(o.ok, &o.stderr, turns.len());
            }
        }
        r.remove(&sample).await;
    }
}

/// Tone-map probes by detected backend. Each probe that needs the HDR sample makes it first and
/// fails closed with it; the sample is deleted whatever happens.
/// [ts:backend/src/modules/streaming/transcoding/transcoding.service.ts:323-375]
async fn probe_tonemap<R: Runner>(dev: &Device, hw: HwAccel, tmp: &str, pid: u32, r: &R) -> Flags {
    let mut f = Flags::default();
    let win = dev.platform == Platform::Win32;
    let sample = |name: &str| sample_path(tmp, &probe::hdr_sample_name(name, pid));
    // Makes the sample; the caller removes it.
    let synth = |p: String| async move { r.run(&probe::hdr_sample_cmd(&p)).await.ok };

    if hw == HwAccel::Qsv {
        let p = sample("vpp-qsv-tonemap");
        f.vpp_qsv = synth(p.clone()).await && r.run(&probe::vpp_qsv_cmd(dev, &p)).await.ok;
        r.remove(&p).await;
        if win {
            let p = sample("qsv-opencl");
            let [sdr, hdr10] = probe::qsv_opencl_cmds(&p);
            if synth(p.clone()).await && r.run(&sdr).await.ok {
                f.qsv_opencl = true;
                f.qsv_opencl_hdr10 = r.run(&hdr10).await.ok;
            }
            r.remove(&p).await;
        }
    }
    if matches!(hw, HwAccel::Qsv | HwAccel::Vaapi) && !win {
        let p = sample("tonemap-opencl");
        if synth(p.clone()).await {
            let [plain, crop, hdr10] = probe::tonemap_opencl_cmds(hw, dev, &p);
            if r.run(&plain).await.ok {
                f.tonemap_opencl = true;
                f.tonemap_opencl_crop = r.run(&crop).await.ok;
                f.tonemap_opencl_hdr10 = r.run(&hdr10).await.ok;
            }
        }
        r.remove(&p).await;
    }
    if matches!(hw, HwAccel::Nvenc | HwAccel::Amf) {
        let p = sample("opencl-tonemap");
        if synth(p.clone()).await {
            let [sdr, hdr10] = probe::opencl_tonemap_cmds(hw, dev, &p);
            if r.run(&sdr).await.ok {
                f.opencl = true;
                f.opencl_hdr10 = r.run(&hdr10).await.ok;
            }
        }
        r.remove(&p).await;
    }
    if hw == HwAccel::Vaapi && dev.platform == Platform::Linux {
        let p = sample("vulkan-tonemap");
        f.vulkan = synth(p.clone()).await && r.run(&probe::vulkan_cmd(dev, &p)).await.ok;
        r.remove(&p).await;
    }
    if hw == HwAccel::Nvenc {
        let [sdr, hdr10] = probe::cuda_cmds();
        if r.run(&sdr).await.ok {
            f.cuda = true;
            f.cuda_hdr10 = r.run(&hdr10).await.ok;
        }
    }
    if hw == HwAccel::Amf {
        let p = sample("amf-opencl");
        if synth(p.clone()).await {
            let [sdr, hdr10] = probe::amf_opencl_cmds(&p);
            f.amf_opencl = r.run(&sdr).await.ok && r.run(&hdr10).await.ok;
        }
        r.remove(&p).await;
    }
    if hw == HwAccel::Mf {
        let p = sample("mf-d3d11");
        if synth(p.clone()).await {
            let [scale, tonemap] = probe::mf_d3d11_cmds(dev, &p);
            f.mf_d3d11 = r.run(&scale).await.ok;
            f.mf_tonemap_d3d11 = f.mf_d3d11 && r.run(&tonemap).await.ok;
        }
        r.remove(&p).await;
    }
    f
}

/// The hardware deinterlacer of the detected backend, each one filter run on interlaced frames.
async fn probe_deinterlace<R: Runner>(dev: &Device, hw: HwAccel, f: &mut Flags, r: &R) {
    let run = async |g: GpuDeint| r.run(&probe::deinterlace_cmd(g, dev)).await.ok;
    if hw == HwAccel::Vaapi || (hw == HwAccel::Qsv && dev.platform != Platform::Win32) {
        f.deinterlace_vaapi = run(GpuDeint::Vaapi).await;
    }
    if hw == HwAccel::Qsv {
        f.deinterlace_qsv = run(GpuDeint::Qsv).await;
    }
    if hw == HwAccel::Nvenc {
        f.bwdif_cuda = run(GpuDeint::Cuda).await;
    }
    if hw == HwAccel::Videotoolbox {
        f.bwdif_videotoolbox = run(GpuDeint::Videotoolbox).await;
    }
}

impl Detected {
    pub fn host_caps(&self) -> HostCaps {
        HostCaps {
            hw_accel: self.hw_accel,
            platform: self.platform,
            libfdk_aac: self.libfdk_aac,
            vaapi_writes_hdr_metadata: self.vaapi_writes_hdr_metadata,
            probes: self.probes.clone(),
            disabled_encoders: self.disabled_encoders.clone(),
            disabled_decoders: self.disabled_decoders.clone(),
        }
    }

    /// This detection as the hardware device `id` on `render_node`.
    pub fn device_caps(
        &self,
        id: &str,
        render_node: &str,
        name: Option<String>,
        kind: Option<crate::api::GpuKind>,
    ) -> GpuDevice {
        GpuDevice {
            id: id.into(),
            render_node: render_node.into(),
            name,
            kind,
            hw_accel: self.hw_accel.as_str().into(),
            encoders: self.encoders.clone(),
            decoders: self.decoders.clone(),
            tonemap_algos: self.tonemap_algos(),
        }
    }

    /// Tone-map algorithms this host can run; `auto` is always there.
    /// [ts:backend/src/modules/streaming/transcoding/transcoding.service.ts:377-395]
    pub fn tonemap_algos(&self) -> Vec<String> {
        let has = |p: &str| self.probes.iter().any(|x| x == p);
        let mut out = vec!["auto".to_string()];
        if matches!(self.hw_accel, HwAccel::Qsv | HwAccel::Vaapi) {
            out.push("vaapi".into());
        }
        if self.hw_accel == HwAccel::Qsv && has("vppQsv") {
            out.push("qsv".into());
        }
        if has("tonemapOpencl") {
            out.push("opencl".into());
        }
        out
    }

    /// `gpus` and `pause_capability` come from outside the ffmpeg chain; `default_gpu` is the
    /// node `auto` resolves to, only meaningful when there is a node to pick.
    pub fn capabilities(
        &self,
        gpus: &[super::GpuInfo],
        render_node: &str,
        pause_capability: &str,
    ) -> Capabilities {
        Capabilities {
            hw_accel: self.hw_accel.as_str().into(),
            encoders: self.encoders.clone(),
            decoders: self.decoders.clone(),
            tonemap_algos: self.tonemap_algos(),
            gpus: gpus.iter().map(Gpu::from).collect(),
            default_gpu: (!gpus.is_empty()).then(|| render_node.to_string()),
            devices: vec![],
            platform: self.platform.as_str().into(),
            pause_capability: pause_capability.into(),
        }
    }
}
