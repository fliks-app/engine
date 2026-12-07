//! The `Optimize` job: one library file rewritten into `staged` (metadata edit, remux or
//! re-encode), checked against the source, hashed. Spec: `docs/spec/jobs.md` section 11.
use super::disk::free_bytes;
use super::run::{Ran, io_err, is_busy, pipeline_err, probe_file, run_ffmpeg};
use super::scan::{ffprobe, lines, scan_file};
use super::{Cmd, Ctx};
use crate::proc::Pipes;
use crate::runtime::Runtime;
use crate::safe_write;
use crate::slots::Lane;
use crate::worker::optimize_encoders;
use fliks_engine_core::api::{
    HwAccel, JobErrorClass as Class, JobResult, MediaInfo, OptimizeContainer, OptimizeLevel,
    OptimizeMeta, OptimizePayload, OptimizePlan, OptimizeQuality, OptimizeTooSlow,
};
use fliks_engine_core::args::{self, FileArgs, FileFormat};
use fliks_engine_core::hw::Detected;
use fliks_engine_core::jobs::cover;
use fliks_engine_core::jobs::optimize::{
    self as opt, CopyReason, Facts, FilePackets, OutputCheck, PacketStats,
};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub fn validate(rt: &Runtime, p: &OptimizePayload) -> Result<(), String> {
    opt::main_video(&p.info)?;
    let plan = &p.plan;
    match plan.level {
        OptimizeLevel::Metadata => {
            if !opt::is_matroska(&p.info) {
                return Err("the metadata level edits Matroska files only".into());
            }
            let rewrites = plan
                .streams
                .iter()
                .any(|s| !s.keep || s.encode.is_some() || s.keep_original);
            if rewrites || !plan.extra_subtitles.is_empty() || plan.crop.is_some() {
                return Err("the metadata level cannot remove, convert or add tracks".into());
            }
        }
        OptimizeLevel::Reencode => {
            if !matches!(plan.codec.as_deref(), Some("hevc" | "av1")) {
                return Err("a reencode needs codec hevc or av1".into());
            }
        }
        OptimizeLevel::Remux => {}
    }
    if let Some(x) = plan
        .extra_subtitles
        .iter()
        .find(|x| rt.map_absolute(&x.path).is_none())
    {
        return Err(format!("extra subtitle path is not absolute: {}", x.path));
    }
    Ok(())
}

/// Whether a failed hardware attempt is worth redoing in software.
fn software_may_help(e: &str) -> bool {
    !is_busy(e) && matches!(Class::from_message(e).0, Class::Engine | Class::Verify)
}

/// A failed attempt: a wrong track layout is the same on any encoder, so it is never redone.
struct Failure {
    message: String,
    layout: bool,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            layout: false,
        }
    }
}

impl Failure {
    fn software_may_help(&self) -> bool {
        !self.layout && software_may_help(&self.message)
    }
}

/// The error of the output's decode run: a real ffmpeg exit is `verify`, any other end
/// (a playback yield, a cancel, the watchdog) passes through.
fn decode_verdict(e: String) -> String {
    if e.contains("ffmpeg exited with") {
        Class::Verify.message(format!("the output does not decode: {e}"))
    } else {
        e
    }
}

pub async fn run(ctx: &Ctx, p: &OptimizePayload) -> Result<JobResult, String> {
    let mapped = with_mapped_paths(p, |s| ctx.rt.map_media_path(s));
    let p = &mapped;
    let remote = p.input_url.is_some();
    let src = match &p.input_url {
        Some(url) => PathBuf::from(url),
        None => PathBuf::from(ctx.media_path()),
    };
    let staged = match (&p.staged_path, remote) {
        (Some(s), _) => PathBuf::from(ctx.rt.map_media_path(s)),
        (None, true) => ctx.rt.cache.remote_staged(&ctx.job.id),
        (None, false) => src
            .parent()
            .unwrap_or(Path::new("."))
            .join(format!(".fliks-opt-{}-1.tmp", ctx.job.id)),
    };
    if !staged.is_absolute() || (!remote && !src.is_absolute()) {
        return Err(Class::Access.message("paths must be absolute on this host"));
    }
    if remote && p.plan.level == OptimizeLevel::Metadata {
        return Err(Class::Access.message("the metadata level edits a local file"));
    }
    if let Some(why) = opt::unreadable_stream(&p.info, &p.plan) {
        return Err(Class::Unsupported.message(why));
    }
    // A remote source has no size and time to hold still: the host's lease fences it instead.
    let before = if remote {
        (0, None)
    } else {
        fingerprint(&src).map_err(|e| io_err(&src, e))?
    };
    let mut w = Work {
        ctx,
        p,
        src: &src,
        staged: &staged,
        src_packets: None,
        measured: Measured::default(),
        created: false,
        remote,
        home: ctx.lane(),
    };
    let out = w.start(before.0).await;
    let out = match out {
        Ok(m) if !remote && fingerprint(&src).ok() != Some(before) => {
            drop(m);
            Err(Class::Stale.message("the source changed during the job"))
        }
        other => other,
    };
    // Only a file this job created is ever removed: a taken name belongs to someone else.
    if out.is_err() && w.created {
        w.cleanup().await;
    }
    out.map(|optimize| JobResult::Optimize {
        optimize: Box::new(optimize),
    })
}

/// The payload with each extra subtitle path on this host, like `stagedPath`.
fn with_mapped_paths(p: &OptimizePayload, map: impl Fn(&str) -> String) -> OptimizePayload {
    let mut p = p.clone();
    for x in &mut p.plan.extra_subtitles {
        x.path = map(&x.path);
    }
    p
}

/// Size and modification time: what must not move under a running job.
fn fingerprint(p: &Path) -> std::io::Result<(u64, Option<SystemTime>)> {
    let m = std::fs::metadata(p)?;
    // Reading one byte proves the file is readable, not only listed.
    std::fs::File::open(p)?;
    Ok((m.len(), m.modified().ok()))
}

/// The device advertises an optimize encoder of `codec`: what the host may lease it.
fn encodes(d: &Detected, codec: &str) -> bool {
    optimize_encoders(d).iter().any(|e| e.starts_with(codec))
}

struct Work<'a> {
    ctx: &'a Ctx,
    p: &'a OptimizePayload,
    src: &'a Path,
    staged: &'a Path,
    src_packets: Option<FilePackets>,
    measured: Measured,
    created: bool,
    /// `src` holds the `inputUrl`, read over HTTP.
    remote: bool,
    /// The lane the job was leased on.
    home: Option<Lane>,
}

/// Measures for the result: sampled and real savings, lowest output SSIM.
#[derive(Clone, Copy, Default)]
struct Measured {
    sampled_savings: Option<f64>,
    savings: Option<f64>,
    ssim: Option<f64>,
}

/// What the output turned out to be, for the result.
struct Produced {
    level: OptimizeLevel,
    copy_reason: Option<CopyReason>,
    /// Why the hardware encode was redone on the CPU.
    cpu_fallback: Option<String>,
    /// The copied video left nothing to change: no output is kept.
    nothing_to_do: bool,
}

impl Work<'_> {
    fn plan(&self) -> &OptimizePlan {
        &self.p.plan
    }

    fn info(&self) -> &MediaInfo {
        &self.p.info
    }

    fn duration(&self) -> f64 {
        self.info()
            .duration_seconds
            .filter(|d| *d > 0.0)
            .unwrap_or(0.0)
    }

    /// The HTTP input options on every input of `argv` when the source is remote.
    fn net(&self, argv: Vec<String>) -> Vec<String> {
        match &self.p.input_url {
            Some(url) => opt::http_input(argv, url, self.p.input_token.as_deref()),
            None => argv,
        }
    }

    /// A failed read of a remote source is the network's: its text says so, or the read itself broke.
    fn source_error(&self, e: String) -> String {
        let (class, text) = Class::from_message(&e);
        match class {
            // The worker URL does not serve the source: another worker may, so it hands the job back.
            Class::Engine | Class::Io
                if self.remote && text.to_ascii_lowercase().contains("server returned 404") =>
            {
                Class::Access.message(text)
            }
            Class::Engine | Class::Io
                if self.remote && (class == Class::Io || opt::is_network_error(text)) =>
            {
                Class::Network.message(text)
            }
            _ => e,
        }
    }

    /// `-threads` of a run: a software optimization's weight in the cores, else the playback split.
    fn threads(&self) -> u32 {
        let slots = &self.ctx.rt.slots;
        match self.ctx.lane() {
            Some(l) if !l.gpu() => slots.optimize_threads(),
            _ => slots.encode_threads(),
        }
    }

    /// A job leased on the GPU lane runs its software encodes on the CPU lane, weighed and
    /// paused like any CPU run; its hardware encodes go back to its own lane.
    fn enter_lane(&self, hardware: bool) {
        let Some(home) = self.home.as_ref().filter(|h| h.gpu()) else {
            return;
        };
        self.ctx
            .set_lane(if hardware { home.clone() } else { Lane::cpu() });
    }

    fn staged_text(&self) -> String {
        self.staged.to_string_lossy().into_owned()
    }

    async fn cleanup(&self) {
        let _ = tokio::fs::remove_file(self.staged).await;
        for k in 0..opt::SAMPLE_COUNT {
            let _ = tokio::fs::remove_file(self.sample(k)).await;
        }
    }

    /// Samples live in the engine cache, never beside the source.
    fn sample(&self, k: usize) -> PathBuf {
        self.ctx.rt.cache.optimize_sample(&self.ctx.job.id, k, "e")
    }

    async fn start(&mut self, src_len: u64) -> Result<OptimizeMeta, String> {
        let dir = self.staged.parent().ok_or("staged has no directory")?;
        // Only our own cache dir is created; a missing library folder fails `create_staged`.
        if self.remote {
            std::fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
        }
        self.ctx
            .check_disk_existing(dir)
            .await
            .map_err(|e| Class::Nospace.message(e))?;
        let metadata = self.plan().level == OptimizeLevel::Metadata;
        // The metadata level copies the source first: checked only if the reflink fails.
        if !metadata
            && let Some(free) = free_bytes(dir)
            && free < src_len
        {
            return Err(Class::Nospace.message(format!(
                "{free} bytes free beside the staged file, the source is {src_len}"
            )));
        }
        let (src, staged) = (self.src.to_owned(), self.staged.to_owned());
        let (copy, remote) = (metadata, self.remote);
        let dir = dir.to_owned();
        tokio::task::spawn_blocking(move || {
            if remote {
                std::fs::File::options()
                    .write(true)
                    .create_new(true)
                    .open(&staged)?;
                return Ok(());
            }
            let mut f = safe_write::create_staged(&src, &staged)?;
            if copy {
                safe_write::copy_file(&src, &mut f, || match free_bytes(&dir) {
                    Some(free) if free < src_len => Err(std::io::Error::new(
                        ErrorKind::StorageFull,
                        format!("{free} bytes free, the source is {src_len}"),
                    )),
                    _ => Ok(()),
                })?;
                f.sync_all()?;
            }
            Ok::<_, std::io::Error>(())
        })
        .await
        .map_err(|e| Class::Engine.message(e))?
        .map_err(|e| io_err(self.staged, e))?;
        self.created = true;
        let made = match self.plan().level {
            OptimizeLevel::Metadata => self.metadata().await?,
            OptimizeLevel::Remux => self.copy(None).await?,
            OptimizeLevel::Reencode => self.reencode().await?,
        };
        self.ctx.progress(95.0);
        self.finish(made).await
    }

    async fn metadata(&mut self) -> Result<Produced, String> {
        self.ctx.job.enter_cpu_lane();
        let argv = opt::mkvpropedit_args(self.info(), self.plan(), &self.staged_text());
        self.mkvpropedit(argv).await?;
        Ok(Produced {
            level: OptimizeLevel::Metadata,
            copy_reason: None,
            cpu_fallback: None,
            nothing_to_do: false,
        })
    }

    /// Statistics tags of a Matroska output: the muxer's (or the source's) are wrong after a rewrite.
    async fn statistics_tags(&self) -> Result<(), String> {
        if opt::container_of(self.info(), self.plan()) != OptimizeContainer::Mkv {
            return Ok(());
        }
        let staged = self.staged_text();
        let mut argv = opt::statistics_tags_args(&staged);
        // A Matroska output has no cover stream: the picture goes in as an attachment.
        let picture = match &self.info().cover {
            Some(c) => {
                let path = format!("{staged}.cover.{}", cover::extension(c));
                let extract = cover::extract_args(&self.src.to_string_lossy(), c, &path);
                if let Err(e) = self.ctx.ffmpeg(&extract).await {
                    let _ = tokio::fs::remove_file(&path).await;
                    return Err(Class::Engine.message(e));
                }
                argv.extend(opt::cover_attachment_args(&path));
                Some(path)
            }
            None => None,
        };
        let done = self.mkvpropedit(argv).await;
        if let Some(p) = picture {
            let _ = tokio::fs::remove_file(p).await;
        }
        done
    }

    async fn mkvpropedit(&self, argv: Vec<String>) -> Result<(), String> {
        let cmd = Cmd::new(
            "mkvpropedit",
            &self.ctx.rt.mkvpropedit,
            &argv,
            Pipes::default(),
        );
        self.ctx
            .pipeline(self.ctx.run_timeout_ms(), vec![cmd], |p| async move {
                let p = &p[0];
                match p.wait().await.code {
                    Some(0 | 1) => Ok(()),
                    _ => Err(Class::Engine.message(p.failure("mkvpropedit", 3))),
                }
            })
            .await
            .map_err(pipeline_err)?
    }

    /// The remux: video copied, the rest by the plan.
    async fn copy(&mut self, reason: Option<CopyReason>) -> Result<Produced, String> {
        if reason.is_some() && opt::is_noop_copy(self.info(), self.plan()) {
            return Ok(Produced {
                level: OptimizeLevel::Remux,
                copy_reason: reason,
                cpu_fallback: None,
                nothing_to_do: true,
            });
        }
        self.ctx.job.enter_cpu_lane();
        let argv = self.argv(true, HwAccel::None, self.staged_text(), |_| {})?;
        let total = self.duration();
        self.run(&argv, total, (5.0, 85.0))
            .await
            .and_then(|r| self.damage(&r))?;
        self.statistics_tags().await?;
        self.check(false, false, None)
            .await
            .map_err(|f| f.message)?;
        Ok(Produced {
            level: OptimizeLevel::Remux,
            copy_reason: reason,
            cpu_fallback: None,
            nothing_to_do: false,
        })
    }

    /// Capabilities and render node of the device the job was leased on.
    fn target(
        &self,
    ) -> Result<
        (
            fliks_engine_core::api::HostCaps,
            fliks_engine_core::hw::Device,
        ),
        String,
    > {
        let gpu = self.home.as_ref().filter(|l| l.gpu());
        self.ctx
            .rt
            .target(gpu.map(|l| l.device.as_str()))
            .map_err(|e| Class::Busy.message(e))
    }

    fn codec(&self) -> &str {
        self.plan().codec.as_deref().unwrap_or("hevc")
    }

    fn argv(
        &self,
        copy_video: bool,
        hw: HwAccel,
        out: String,
        tweak: impl FnOnce(&mut FileArgs),
    ) -> Result<Vec<String>, String> {
        let (caps, dev) = self.target()?;
        let mut file = opt::build_file_args(
            self.info(),
            self.plan(),
            &opt::Output {
                input_path: &self.src.to_string_lossy(),
                path: &out,
                codec: self.codec(),
                hw,
                threads: self.threads(),
                copy_video,
            },
        )
        .map_err(|e| Class::Engine.message(e))?;
        tweak(&mut file);
        args::file(&file, &caps, &dev).map_err(|e| Class::Engine.message(e))
    }

    /// A source that showed decoding errors is refused, the output discarded.
    fn damage(&self, r: &Ran) -> Result<(), String> {
        if r.errors == 0 {
            return Ok(());
        }
        Err(opt::decode_failure(r.errors, self.duration(), &r.excerpt))
    }

    async fn reencode(&mut self) -> Result<Produced, String> {
        let (caps, _) = self.target()?;
        let hw = caps.hw_accel;
        // A job leased on the CPU device never takes the GPU, whatever the plan says.
        let on_cpu = self.home.as_ref().is_some_and(|l| !l.gpu());
        let mut b = Backend::new(!self.plan().software && hw != HwAccel::None && !on_cpu);
        let v = opt::main_video(self.info())?;
        if let Some(r) = opt::copy_video_reason(v, self.plan(), b.hardware) {
            return self.copy(Some(r)).await;
        }
        let max_hours = self
            .plan()
            .max_software_hours
            .unwrap_or(opt::DEFAULT_MAX_SOFTWARE_HOURS);
        let sampled = self.sample_or_fallback(hw, &mut b).await?;
        // The CPU lane never takes the GPU: a too slow video is copied instead.
        let may_reselect =
            hw != HwAccel::None && !on_cpu && self.plan().too_slow != OptimizeTooSlow::Skip;
        if let Some(r) = after_samples(sampled, &mut b, max_hours, may_reselect) {
            return self.copy(Some(r)).await;
        }
        if let Encoded::LowSavings = self.encode_or_fallback(hw, &mut b).await? {
            return self.copy(Some(CopyReason::LowSavings)).await;
        }
        Ok(Produced::reencoded(&b))
    }

    /// Samples the video, retrying on the CPU when a hardware run fails.
    async fn sample_or_fallback(
        &mut self,
        hw: HwAccel,
        b: &mut Backend,
    ) -> Result<Sampled, String> {
        loop {
            self.enter_lane(b.hardware);
            match self.samples(b.accel(hw)).await {
                Err(e) if b.hardware && self.falls_back(&e) => {
                    self.hw_failed(&e)?;
                    b.fail(e);
                }
                other => return other,
            }
        }
    }

    /// Encodes the file, retrying on the CPU when a hardware run fails.
    async fn encode_or_fallback(
        &mut self,
        hw: HwAccel,
        b: &mut Backend,
    ) -> Result<Encoded, String> {
        let total = self.duration();
        loop {
            self.enter_lane(b.hardware);
            // An attempt that failed its check must not leave its SSIM to the one that replaces it.
            self.measured.ssim = None;
            let argv = match self.argv(false, b.accel(hw), self.staged_text(), |_| {}) {
                Ok(a) => a,
                Err(e) if b.hardware => {
                    tracing::warn!(job = self.ctx.job.id, "no hardware command line: {e}");
                    b.fail(e);
                    continue;
                }
                Err(e) => return Err(e),
            };
            let run = self.run(&argv, total, (5.0, 85.0)).await;
            let verdict: Result<Encoded, Failure> = match run {
                Ok(r) if r.errors > 0 => Err(self.damage(&r).unwrap_err().into()),
                // An output that misses the savings is dropped before the costly checks.
                Ok(_) => match self.output_packets().await {
                    Ok((_, true)) => Ok(Encoded::LowSavings),
                    Ok((out, false)) => {
                        self.statistics_tags().await?;
                        self.check(true, b.hardware, Some(out))
                            .await
                            .map(|()| Encoded::Kept)
                    }
                    Err(e) => Err(e.into()),
                },
                Err(e) => Err(e.into()),
            };
            match verdict {
                Ok(f) => {
                    if let Some(l) = self.home.as_ref().filter(|_| b.hardware) {
                        self.ctx.rt.slots.device_ok(&l.device);
                    }
                    return Ok(f);
                }
                Err(e) if b.hardware && !self.ctx.cancelled() && e.software_may_help() => {
                    self.hw_failed(&e.message)?;
                    b.fail(e.message);
                }
                Err(e) => return Err(e.message),
            }
        }
    }

    /// A hardware run failed on the job's device: it counts against the device, and the job goes
    /// back to the queue (`busy`) when another usable device can encode its codec.
    fn hw_failed(&self, e: &str) -> Result<(), String> {
        tracing::warn!(job = self.ctx.job.id, "hardware run failed: {e}");
        let Some(l) = self.home.as_ref().filter(|l| l.gpu()) else {
            return Ok(());
        };
        let rt = &self.ctx.rt;
        rt.slots.device_failed(&l.device);
        let codec = self.codec();
        let others = rt.gpu_candidates(None, Some(&l.device), |d| encodes(&d.detected, codec));
        if !others.is_empty() {
            return Err(
                Class::Busy.message(format!("{} failed, another device can take it", l.device))
            );
        }
        Ok(())
    }

    /// The output's video packets, and whether they save less than the plan requires.
    async fn output_packets(&mut self) -> Result<(FilePackets, bool), String> {
        self.ctx.job.enter_cpu_lane();
        let out = file_packets(self.ctx, opt::track_packet_args(&self.staged_text())).await?;
        let saved = opt::savings_pct(
            self.source_packets().await?.video().bytes,
            out.video().bytes,
        );
        self.measured.savings = Some(saved);
        Ok((
            out,
            self.plan().min_savings_pct.is_some_and(|min| saved < min),
        ))
    }

    async fn source_packets(&mut self) -> Result<FilePackets, String> {
        if let Some(p) = &self.src_packets {
            return Ok(p.clone());
        }
        let argv = self.net(opt::track_packet_args(&self.src.to_string_lossy()));
        let p = file_packets(self.ctx, argv)
            .await
            .map_err(|e| self.source_error(e))?;
        self.src_packets = Some(p.clone());
        Ok(p)
    }

    /// A failed hardware attempt is redone in software only when the encoder or the output is at
    /// fault: not a cancel, a playback yield, the network, the disk or a damaged source.
    fn falls_back(&self, e: &str) -> bool {
        !self.ctx.cancelled() && software_may_help(e)
    }

    /// Encodes the sample windows, sized against the source's packets in the same windows:
    /// savings and software speed.
    async fn samples(&mut self, hw: HwAccel) -> Result<Sampled, String> {
        let starts = opt::sample_starts(self.duration());
        if starts.is_empty() {
            return Ok(Sampled::None);
        }
        let dir = self.ctx.rt.cache.optimize_dir();
        std::fs::create_dir_all(&dir).map_err(|e| io_err(&dir, e))?;
        let (mut source, mut encoded) = (PacketStats::default(), PacketStats::default());
        let mut wall = 0.0;
        let input = self.src.to_string_lossy().into_owned();
        // `-ss` on an input seeks from the file's start time.
        let origin = self.info().format_start_seconds.unwrap_or(0.0);
        let step = 5.0 / starts.len() as f64;
        for (k, start) in starts.iter().enumerate() {
            let out = self.sample(k);
            let argv = self.argv(false, hw, out.to_string_lossy().into_owned(), |file| {
                file.format = FileFormat::Mp4;
                if let Some(a) = file.archive.as_mut() {
                    (a.audio, a.subtitles, a.extra_subtitles, a.hvc1_tag) =
                        (vec![], vec![], vec![], false);
                }
            })?;
            let argv = opt::windowed(argv, &input, *start, opt::SAMPLE_SECONDS);
            self.run(
                &argv,
                opt::SAMPLE_SECONDS,
                (k as f64 * step, (k + 1) as f64 * step),
            )
            .await?;
            wall += self.ctx.last_active_ms() as f64 / 1000.0;
            let out_text = out.to_string_lossy().into_owned();
            let made = packets(self.ctx, opt::packet_args(&out_text), &[]).await;
            let _ = tokio::fs::remove_file(&out).await;
            encoded.add(made?);
        }
        // One ffprobe for every window of the source.
        let windows: Vec<(f64, f64)> = starts
            .iter()
            .map(|s| (origin + s, origin + s + opt::SAMPLE_SECONDS))
            .collect();
        let argv = self.net(opt::window_packet_args(&input, &windows));
        source.add(
            packets(self.ctx, argv, &windows)
                .await
                .map_err(|e| self.source_error(e))?,
        );
        // Per packet: a seek mid-GOP or a B-frame past the window end shifts a few frames.
        let saved = opt::savings_pct(source.mean(), encoded.mean());
        self.measured.sampled_savings = Some(saved);
        if let Some(min) = self.plan().min_savings_pct
            && saved < min
        {
            return Ok(Sampled::Copy(CopyReason::LowSavings));
        }
        let sampled = opt::SAMPLE_SECONDS * starts.len() as f64;
        Ok(Sampled::Hours(opt::estimated_hours(
            wall,
            sampled,
            self.duration(),
        )))
    }

    /// One ffmpeg run with its progress mapped onto `pct`; its decoding errors and stderr tail.
    async fn run(&self, argv: &[String], total: f64, pct: (f64, f64)) -> Result<Ran, String> {
        let argv = self.net(argv.to_vec());
        run_ffmpeg(self.ctx, &opt::runnable(argv), total, pct)
            .await
            .map_err(|e| self.source_error(e))
    }

    /// Verifies the staged output; `out` is its video packet stats when already read.
    async fn check(
        &mut self,
        reencoded: bool,
        hardware: bool,
        out: Option<FilePackets>,
    ) -> Result<(), Failure> {
        let ctx = self.ctx;
        // The output checks are software runs, whatever encoded the file.
        ctx.job.enter_cpu_lane();
        let path = self.staged_text();
        let _ = safe_write::sync_file(self.staged);
        let probed = probe_file(ctx, &path).await?;
        let out_packets = match out {
            Some(p) => p,
            None => file_packets(ctx, opt::track_packet_args(&path)).await?,
        };
        let src_packets = self.source_packets().await?;
        let gap = if reencoded {
            keyframe_gap(ctx, &probed, &path).await?
        } else {
            None
        };
        let out_facts = Facts {
            packets: Some(out_packets.video()),
            max_keyframe_gap: gap,
        };
        let bad = opt::verify_output(&OutputCheck {
            src: self.info(),
            out: &probed,
            plan: self.plan(),
            src_facts: Facts {
                packets: Some(src_packets.video()),
                max_keyframe_gap: None,
            },
            out_facts,
            tracks: Some((&src_packets, &out_packets)),
            reencoded,
        });
        if !bad.is_empty() {
            return Err(Failure {
                message: Class::Verify.message(bad.messages().join("; ")),
                layout: !bad.layout.is_empty(),
            });
        }
        let r = run_ffmpeg(
            ctx,
            &opt::decode_args(&path, true),
            self.duration(),
            (85.0, 95.0),
        )
        .await;
        if let Err(e) = r {
            // Only a real ffmpeg exit is a verdict; a busy, cancel or watchdog end is not.
            return Err(decode_verdict(e).into());
        }
        let faithful = self.plan().quality == Some(OptimizeQuality::Faithful);
        let wanted = self.plan().quality_check.unwrap_or(hardware || faithful);
        if reencoded && wanted && self.plan().crop.is_none() {
            self.ssim(&probed, &path).await?;
        }
        Ok(())
    }

    /// Mean SSIM of three windows against the source: green or black frames score far below.
    async fn ssim(&mut self, out: &MediaInfo, path: &str) -> Result<(), String> {
        let v = opt::main_video(out)?;
        let (Some(w), Some(h)) = (v.width, v.height) else {
            return Ok(());
        };
        let input = self.src.to_string_lossy().into_owned();
        for start in opt::sample_starts(self.duration()) {
            let argv = self.net(opt::ssim_args(&input, path, start, 5.0, w, h));
            let r = run_ffmpeg(self.ctx, &argv, 5.0, (95.0, 95.0))
                .await
                .map_err(|e| self.source_error(e))?;
            let measured = opt::parse_ssim(&r.lines);
            if let Some(s) = measured {
                let m = &mut self.measured.ssim;
                *m = Some(m.map_or(s, |m: f64| m.min(s)));
            }
            match measured {
                Some(s) if s >= opt::MIN_SSIM => {}
                other => {
                    return Err(Class::Verify.message(format!(
                        "SSIM {other:?} at {start:.0}s, at least {} expected",
                        opt::MIN_SSIM
                    )));
                }
            }
        }
        Ok(())
    }

    async fn finish(&self, made: Produced) -> Result<OptimizeMeta, String> {
        let out = if made.nothing_to_do {
            let _ = tokio::fs::remove_file(self.staged).await;
            (0.0, String::new(), self.info().clone())
        } else {
            let _ = safe_write::sync_file(self.staged);
            let path = self.staged.to_owned();
            let ctx = self.ctx.clone();
            let sha =
                tokio::task::spawn_blocking(move || safe_write::sha256_file(&path, || ctx.pulse()))
                    .await
                    .map_err(|e| Class::Engine.message(e))?
                    .map_err(|e| io_err(self.staged, e))?;
            let out_size = tokio::fs::metadata(self.staged)
                .await
                .map_err(|e| io_err(self.staged, e))?
                .len();
            let out_info = probe_file(self.ctx, &self.staged_text()).await?;
            (out_size as f64, sha, out_info)
        };
        Ok(made.meta(self.staged_text(), out, self.measured))
    }
}

impl Produced {
    /// A re-encode kept from its last run on `b`.
    fn reencoded(b: &Backend) -> Self {
        Produced {
            level: OptimizeLevel::Reencode,
            copy_reason: None,
            cpu_fallback: b.cpu_fallback(),
            nothing_to_do: false,
        }
    }

    /// The result of this output; `out` is its size, SHA-256 and probe.
    fn meta(self, staged_path: String, out: (f64, String, MediaInfo), m: Measured) -> OptimizeMeta {
        let (out_size, out_sha256, out_info) = out;
        OptimizeMeta {
            staged_path,
            out_size,
            out_sha256,
            out_info,
            level: self.level,
            copy_reason: self.copy_reason.map(|r| r.as_str().into()),
            cpu_fallback: self.cpu_fallback.is_some(),
            cpu_fallback_reason: self.cpu_fallback,
            nothing_to_do: self.nothing_to_do,
            sampled_savings_pct: m.sampled_savings,
            savings_pct: m.savings,
            ssim: m.ssim,
        }
    }
}

/// Where the next run of a re-encode goes, and the last hardware failure.
struct Backend {
    hardware: bool,
    failure: Option<String>,
}

impl Backend {
    fn new(hardware: bool) -> Self {
        Backend {
            hardware,
            failure: None,
        }
    }

    fn accel(&self, hw: HwAccel) -> HwAccel {
        if self.hardware { hw } else { HwAccel::None }
    }

    /// A hardware run failed: the next one is on the CPU.
    fn fail(&mut self, e: String) {
        (self.hardware, self.failure) = (false, Some(e));
    }

    /// Why an output of the last run is on the CPU; none when the hardware made it, even after
    /// a failed sample.
    fn cpu_fallback(&self) -> Option<String> {
        self.failure.clone().filter(|_| !self.hardware)
    }
}

/// After the samples: why the video is copied, else the encode runs on `b`, back on the
/// hardware when a software encode would take more than `max_hours` and `may_reselect`.
fn after_samples(
    sampled: Sampled,
    b: &mut Backend,
    max_hours: f64,
    may_reselect: bool,
) -> Option<CopyReason> {
    match sampled {
        Sampled::Copy(r) => Some(r),
        Sampled::Hours(h) if !b.hardware && h > max_hours => {
            if !may_reselect {
                return Some(CopyReason::TooSlow);
            }
            b.hardware = true;
            None
        }
        Sampled::Hours(_) | Sampled::None => None,
    }
}

enum Encoded {
    Kept,
    LowSavings,
}

enum Sampled {
    /// The video is copied, for this reason.
    Copy(CopyReason),
    /// Hours a software encode of the file would take.
    Hours(f64),
    None,
}

/// Video packets of the first video stream; only those in `windows` when any are given.
async fn packets(
    ctx: &Ctx,
    argv: Vec<String>,
    windows: &[(f64, f64)],
) -> Result<PacketStats, String> {
    let cmd = ffprobe(ctx, &argv);
    let c = ctx.clone();
    let windows = windows.to_vec();
    ctx.pipeline(ctx.run_timeout_ms(), vec![cmd], |p| async move {
        let mut s = PacketStats::default();
        let mut last_dts = f64::NEG_INFINITY;
        lines(&c, &p[0], |l| {
            if windows.is_empty() {
                s.add_line(l);
            } else {
                s.add_window_line(l, &windows, &mut last_dts);
            }
            true
        })
        .await
        .map(|_| s)
    })
    .await
    .map_err(pipeline_err)?
    .map_err(|e| opt::classify_stderr(std::slice::from_ref(&e)).message(e))
}

/// Every packet of the file, one ffprobe pass.
async fn file_packets(ctx: &Ctx, argv: Vec<String>) -> Result<FilePackets, String> {
    let cmd = ffprobe(ctx, &argv);
    let c = ctx.clone();
    ctx.pipeline(ctx.run_timeout_ms(), vec![cmd], |p| async move {
        let mut s = FilePackets::default();
        lines(&c, &p[0], |l| {
            s.add_line(l);
            true
        })
        .await
        .map(|_| s)
    })
    .await
    .map_err(pipeline_err)?
    .map_err(|e| opt::classify_stderr(std::slice::from_ref(&e)).message(e))
}

/// Longest stretch between two keyframes of the output.
async fn keyframe_gap(ctx: &Ctx, info: &MediaInfo, path: &str) -> Result<Option<f64>, String> {
    let scan = scan_file(ctx, info, path).await.map_err(pipeline_err)?;
    let mut at: Vec<f64> = scan.keyframes.iter().map(|k| k.pts).collect();
    at.push(scan.end);
    Ok(at.windows(2).map(|w| w[1] - w[0]).reduce(f64::max))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_engine_or_verify_failure_falls_back_to_software() {
        assert!(software_may_help(
            &Class::Engine.message("ffmpeg exited with Some(1)")
        ));
        assert!(software_may_help(
            &Class::Verify.message("duration differs")
        ));
        assert!(software_may_help(
            &Class::Engine.message("ffmpeg was killed by SIGKILL (out of memory?)")
        ));
        for c in [Class::Network, Class::Nospace, Class::Access, Class::Busy] {
            assert!(!software_may_help(&c.message("x")), "{c:?}");
        }
        assert!(!software_may_help(
            &Class::Busy.message("stopped for playback")
        ));
    }

    #[test]
    fn a_layout_failure_never_goes_back_to_the_cpu() {
        let verify =
            Class::Verify.message("subtitle 4 differs from the plan; keyframes 9.0s apart");
        let layout = Failure {
            message: verify.clone(),
            layout: true,
        };
        assert!(!layout.software_may_help());
        assert!(Failure::from(verify).software_may_help());
        assert!(
            Failure::from(Class::Engine.message("ffmpeg exited with Some(1)")).software_may_help()
        );
        assert!(!Failure::from(Class::Network.message("x")).software_may_help());
    }

    #[test]
    fn a_ten_bit_only_device_is_not_a_capable_other_device() {
        use fliks_engine_core::api::{HwAccel, Platform};
        let detected = |encoders: &[&str], disabled: &[&str]| Detected {
            hw_accel: HwAccel::Nvenc,
            platform: Platform::Linux,
            libfdk_aac: false,
            vaapi_writes_hdr_metadata: false,
            probes: vec![],
            encoders: encoders.iter().map(|s| s.to_string()).collect(),
            decoders: vec![],
            disabled_encoders: disabled.iter().map(|s| s.to_string()).collect(),
            disabled_decoders: vec![],
            rejected: vec![],
        };
        let d = detected(&["hevc_nvenc_main10"], &["hevc_nvenc"]);
        assert!(optimize_encoders(&d).is_empty());
        assert!(!encodes(&d, "hevc"));
        let ok = detected(&["hevc_nvenc", "hevc_nvenc_main10"], &[]);
        assert_eq!(optimize_encoders(&ok), ["hevc_nvenc"]);
        assert!(encodes(&ok, "hevc") && !encodes(&ok, "av1"));
        assert!(!encodes(
            &detected(&["hevc_nvenc"], &["hevc_nvenc"]),
            "hevc"
        ));
    }

    /// The flat result the host stores; its speed history files `cpuFallback: true` under the CPU.
    fn host_view(made: Produced) -> serde_json::Value {
        let out = (1.0, "ab".into(), MediaInfo::default());
        let meta = made.meta("/m/.s".into(), out, Measured::default());
        serde_json::to_value(crate::worker::optimize_result("w", 1, &meta)).unwrap()
    }

    #[test]
    fn a_hardware_encode_after_a_failed_hardware_sample_is_not_a_cpu_fallback() {
        let sample = Class::Engine.message("hevc_nvenc sample failed");
        let (slow, fast, max) = (Sampled::Hours(30.0), Sampled::Hours(1.0), 12.0);
        // The hardware sample fails (`sample_or_fallback`), the software one is too slow: the
        // encode goes back to the hardware and is kept there (`encode_or_fallback` leaves `b`).
        let mut b = Backend::new(true);
        b.fail(sample.clone());
        assert_eq!(after_samples(slow, &mut b, max, true), None);
        assert!(b.hardware);
        let v = host_view(Produced::reencoded(&b));
        assert_eq!(v["cpuFallback"], false);
        assert!(v.get("cpuFallbackReason").is_none(), "{v}");

        // A software sample within the limit: the CPU encode is the sample's fallback.
        let mut b = Backend::new(true);
        b.fail(sample.clone());
        assert_eq!(after_samples(fast, &mut b, max, true), None);
        let v = host_view(Produced::reencoded(&b));
        assert_eq!(
            (&v["cpuFallback"], &v["cpuFallbackReason"]),
            (&true.into(), &sample.into())
        );

        // The reselected hardware encode fails as well: its own failure is the reason.
        let encode = Class::Verify.message("SSIM 0.5");
        let mut b = Backend::new(true);
        b.fail(Class::Engine.message("hevc_nvenc sample failed"));
        assert_eq!(after_samples(Sampled::Hours(30.0), &mut b, max, true), None);
        b.fail(encode.clone());
        let v = host_view(Produced::reencoded(&b));
        assert_eq!(
            (&v["cpuFallback"], &v["cpuFallbackReason"]),
            (&true.into(), &encode.into())
        );

        // Not allowed back on the hardware: the too slow video is copied.
        let mut b = Backend::new(true);
        b.fail(Class::Engine.message("hevc_nvenc sample failed"));
        let r = after_samples(Sampled::Hours(30.0), &mut b, max, false);
        assert_eq!(r, Some(CopyReason::TooSlow));
    }

    #[test]
    fn a_decode_run_cut_short_is_not_a_verify_failure() {
        let exit = Class::Engine.message("ffmpeg exited with Some(1): bad");
        assert!(decode_verdict(exit).starts_with("verify: the output does not decode"));
        let busy = Class::Busy.message("stopped for playback, the job starts over");
        assert_eq!(decode_verdict(busy.clone()), busy);
        assert_eq!(
            decode_verdict(super::super::CANCELLED.into()),
            super::super::CANCELLED
        );
        let stalled = Class::Engine.message("ffmpeg stalled");
        assert_eq!(decode_verdict(stalled.clone()), stalled);
        let oom = Class::Engine.message("ffmpeg was killed by SIGKILL (out of memory?): x");
        assert_eq!(decode_verdict(oom.clone()), oom);
    }

    #[test]
    fn extra_subtitle_paths_go_through_the_path_mappings() {
        let p: OptimizePayload = serde_json::from_value(serde_json::json!({
            "info": { "video": [], "audio": [], "subtitles": [] },
            "plan": { "level": "remux", "extraSubtitles": [{ "path": "/lib/a.srt" }] }
        }))
        .unwrap();
        let m = with_mapped_paths(&p, |s| s.replace("/lib", "/mnt/lib"));
        assert_eq!(m.plan.extra_subtitles[0].path, "/mnt/lib/a.srt");
    }

    #[test]
    fn validate_maps_extra_subtitle_paths_before_the_absolute_check() {
        let (from, to, _) = crate::runtime::FOREIGN;
        let rt = crate::runtime::Runtime::with_mapping(from, to);
        let payload = |path: String| {
            let mut p: OptimizePayload = serde_json::from_value(serde_json::json!({
                "info": { "video": [], "audio": [], "subtitles": [] },
                "plan": { "level": "remux", "extraSubtitles": [{ "path": path }] }
            }))
            .unwrap();
            p.info.video.push(Default::default());
            p
        };
        assert_eq!(validate(&rt, &payload(format!("{from}/a.srt"))), Ok(()));
        assert!(validate(&rt, &payload("a.srt".into())).is_err());
    }
}
