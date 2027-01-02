//! The `Scan` job: ffprobe over every packet of the video stream (keyframes, end, clock break) or,
//! with no video, of the first audio stream (end, clock break); on MPEG-TS with AAC, the ADTS
//! headers a `Demuxer` reads from the same bytes. Spec: `docs/spec/jobs.md` section 6.
use super::{Cmd, Ctx};
use crate::lock::Locked;
use crate::proc::{Ffmpeg, Pipes};
use fliks_engine_core::api::{JobResult, MediaInfo, SOURCE_SCAN_SCHEMA_VERSION, SourceScan};
use fliks_engine_core::jobs::scan::*;
use fliks_engine_core::mpegts::Demuxer;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const CHUNK: usize = 1 << 20;

pub async fn run(ctx: &Ctx, info: &MediaInfo) -> Result<JobResult, String> {
    let scan = scan_file(ctx, info, &ctx.media_path()).await?;
    Ok(JobResult::Scan { scan })
}

/// Bytes the file holds on disk; `None` when the platform does not say.
#[cfg(unix)]
fn stored_len(_: &Path, m: &std::fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(m.blocks().saturating_mul(512))
}

#[cfg(windows)]
fn stored_len(p: &Path, _: &std::fs::Metadata) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{GetLastError, NO_ERROR, SetLastError};
    use windows_sys::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};
    let w: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    let mut high = 0u32;
    // SAFETY: a NUL-terminated path and a live out-parameter.
    let low = unsafe {
        SetLastError(NO_ERROR);
        GetCompressedFileSizeW(w.as_ptr(), &mut high)
    };
    if low == INVALID_FILE_SIZE && unsafe { GetLastError() } != NO_ERROR {
        return None;
    }
    Some(u64::from(high) << 32 | u64::from(low))
}

#[cfg(not(any(unix, windows)))]
fn stored_len(_: &Path, _: &std::fs::Metadata) -> Option<u64> {
    None
}

/// The logical length and the bytes on disk of `path`.
async fn sizes(path: &str) -> Result<(u64, Option<u64>), String> {
    let p = std::path::PathBuf::from(path);
    tokio::task::spawn_blocking(move || {
        let m = std::fs::metadata(&p).map_err(|e| format!("stat {}: {e}", p.display()))?;
        Ok((m.len(), stored_len(&p, &m)))
    })
    .await
    .map_err(|e| format!("stat {path}: {e}"))?
}

/// The scan of the file at `path` (the job's own, or an output being checked).
pub async fn scan_file(ctx: &Ctx, info: &MediaInfo, path: &str) -> Result<SourceScan, String> {
    let path = path.to_string();
    let plan = ScanPlan::new(info, &path)?;
    let lead = match &plan.video {
        None => 0.0,
        Some(v) => match known_lead(v) {
            Some(l) => l,
            None => reorder_lead(ctx, v, &path).await?,
        },
    };
    let (len, stored) = sizes(&path).await?;
    let mut reader = PacketReader::new(lead, plan.mpeg_ts);
    if plan.video.is_none() {
        reader = reader.audio_only();
    }
    let timeout = scan_timeout_ms(len, stored);
    let duration = info.duration_seconds.filter(|d| *d > 0.0);
    let (reader, changes) = if plan.piped() {
        piped(ctx, &plan, &path, reader, duration, timeout).await?
    } else {
        let cmd = ffprobe(ctx, &packet_args(&plan, &path));
        let c = ctx.clone();
        let reader = ctx
            .pipeline(timeout, vec![cmd], |p| async move {
                packets(&c, &p[0], reader, duration).await.map(|(r, _)| r)
            })
            .await??;
        (reader, Default::default())
    };
    let mut scan = reader.finish(changes)?;
    scan.schema_version = Some(SOURCE_SCAN_SCHEMA_VERSION);
    Ok(scan)
}

pub(super) fn ffprobe(ctx: &Ctx, argv: &[String]) -> Cmd {
    Cmd::new("ffprobe", &ctx.rt.ffprobe, argv, Pipes::stdout())
}

/// ffprobe's stdout by line until `on_line` says stop (true, the run is stopped); an exit not asked for fails.
pub(super) async fn lines(
    ctx: &Ctx,
    p: &Ffmpeg,
    mut on_line: impl FnMut(&str) -> bool,
) -> Result<bool, String> {
    let out = p.take_stdout().ok_or("ffprobe has no stdout")?;
    let mut lines = BufReader::new(out).lines();
    while let Ok(Some(l)) = lines.next_line().await {
        ctx.pulse();
        if !l.is_empty() && !on_line(&l) {
            p.stop().await;
            return Ok(true);
        }
    }
    match p.wait().await.code {
        Some(0) => Ok(false),
        code => Err(format!(
            "ffprobe exited {}: {}",
            code.map_or("null".into(), |c| c.to_string()),
            p.stderr_tail().join("\n").trim()
        )),
    }
}

async fn packets(
    ctx: &Ctx,
    p: &Ffmpeg,
    mut reader: PacketReader,
    duration: Option<f64>,
) -> Result<(PacketReader, bool), String> {
    let stopped = lines(ctx, p, |l| {
        let go = reader.feed_line(l);
        if let Some(d) = duration {
            ctx.progress((reader.end_seconds() / d * 100.0).clamp(0.0, 99.0));
        }
        go
    })
    .await?;
    Ok((reader, stopped))
}

async fn reorder_lead(ctx: &Ctx, video: &VideoRef, path: &str) -> Result<f64, String> {
    let cmd = ffprobe(ctx, &reorder_args(video, path));
    let c = ctx.clone();
    ctx.pipeline(REORDER_TIMEOUT_MS, vec![cmd], |p| async move {
        let mut lead = 0.0;
        lines(&c, &p[0], |l| {
            lead = lead_from_probe(l);
            false
        })
        .await
        .map(|_| lead)
    })
    .await?
}

/// The PID of each AAC track from ffprobe; a track it names none for is read as possibly changing.
async fn aac_pids_of(ctx: &Ctx, plan: &ScanPlan, path: &str) -> Result<Vec<Option<u16>>, String> {
    let cmd = ffprobe(ctx, &pid_args(path));
    let c = ctx.clone();
    let out = ctx
        .pipeline(REORDER_TIMEOUT_MS, vec![cmd], |p| async move {
            let mut out = vec![];
            let r = lines(&c, &p[0], |l| {
                out.push(l.to_string());
                true
            })
            .await;
            r.map(|_| out)
        })
        .await?;
    Ok(aac_pids(plan, out.iter().flatten().map(String::as_str)))
}

/// The file's bytes into ffprobe and the demuxer; ffprobe stopping (clock break) stops the read.
async fn piped(
    ctx: &Ctx,
    plan: &ScanPlan,
    path: &str,
    reader: PacketReader,
    duration: Option<f64>,
    timeout: u64,
) -> Result<(PacketReader, std::collections::BTreeMap<u32, bool>), String> {
    let pids = aac_pids_of(ctx, plan, path).await?;
    let demux = Arc::new(Mutex::new(Demuxer::new(&pids)));
    let cmds = vec![ffprobe(ctx, &packet_args(plan, "pipe:0"))];
    let (c, file, d) = (ctx.clone(), path.to_string(), demux.clone());
    let (reader, walkers) = ctx
        .pipeline(timeout, cmds, |p| async move {
            let feeder = tokio::spawn(feed(c.clone(), file, p[0].clone(), d.clone()));
            let out = packets(&c, &p[0], reader, duration).await;
            match &out {
                Ok((_, true)) | Err(_) => feeder.abort(),
                Ok(_) => {
                    let _ = feeder.await;
                }
            }
            out.map(|(r, _)| (r, d.locked().finish()))
        })
        .await??;
    Ok((reader, audio_config_changes(&plan.aac, &walkers)))
}

async fn feed(ctx: Ctx, file: String, ffprobe: Arc<Ffmpeg>, demux: Arc<Mutex<Demuxer>>) {
    let (Ok(mut f), Some(mut sink)) = (
        tokio::fs::File::open(&file).await,
        ffprobe.take_stdin().await,
    ) else {
        return;
    };
    let mut buf = vec![0u8; CHUNK];
    while let Ok(n @ 1..) = f.read(&mut buf).await {
        demux.locked().push(&buf[..n]);
        if sink.write_all(&buf[..n]).await.is_err() {
            return;
        }
        ctx.pulse();
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;
    use std::io::Write;

    const LEN: u64 = 8 << 20;

    /// An empty file the file system stores sparse.
    fn sparse(p: &Path) -> std::fs::File {
        let f = std::fs::File::create(p).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::System::IO::DeviceIoControl;
            use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
            let mut out = 0u32;
            // SAFETY: an open handle, no buffers, a live out-parameter.
            let ok = unsafe {
                DeviceIoControl(
                    f.as_raw_handle(),
                    FSCTL_SET_SPARSE,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    &mut out,
                    std::ptr::null_mut(),
                )
            };
            assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
        }
        f
    }

    fn sizes_of(p: &Path) -> (u64, u64) {
        let m = std::fs::metadata(p).unwrap();
        (m.len(), stored_len(p, &m).expect("bytes on disk"))
    }

    #[test]
    fn a_sparse_file_counts_only_its_data_a_written_one_more() {
        let d = std::env::temp_dir().join(format!("fliks-sparse-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (holes, full, huge) = (d.join("holes"), d.join("full"), d.join("huge"));
        sparse(&holes).set_len(LEN).unwrap();
        let mut written = std::fs::File::create(&full).unwrap();
        written.write_all(&vec![1u8; LEN as usize]).unwrap();
        // A file system may count blocks only once they are on disk, and compress them.
        written.sync_all().unwrap();
        sparse(&huge).set_len(1 << 40).unwrap();
        let (holes, full, huge) = (sizes_of(&holes), sizes_of(&full), sizes_of(&huge));
        std::fs::remove_dir_all(&d).unwrap();
        assert_eq!((holes.0, full.0), (LEN, LEN));
        assert!(holes.1 < LEN / 8, "{holes:?}");
        assert!(full.1 > holes.1, "{full:?} {holes:?}");
        assert!(huge.1 < 1 << 20, "{huge:?}");
        let floor = fliks_engine_core::jobs::READ_MIN_TIMEOUT_MS;
        assert_eq!(scan_timeout_ms(huge.0, Some(huge.1)), floor);
        assert_eq!(
            scan_timeout_ms(full.0, Some(full.1)),
            scan_timeout_ms(LEN, Some(LEN))
        );
    }
}
