//! The `Merge` job: the parts of an audiobook into one `.m4b`, one ffmpeg run, written beside its
//! final name and published without overwriting. Spec: `docs/spec/jobs.md` section 10.
use super::{Cmd, Ctx};
use crate::cache::{MERGE_JOURNAL, file_id};
use crate::proc::{Ffmpeg, Pipes};
use crate::safe_write::{exists, publish, taken};
use fliks_engine_core::api::{Chapter, JobResult, MediaTags, MergeMeta, MergePart};
use fliks_engine_core::jobs::merge::*;
use fliks_engine_core::jobs::read_limit_ms;
use fliks_engine_core::mp4::{add_freeform_items, read_box_header};
use std::future::Future;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, BufReader};

pub async fn run(
    ctx: &Ctx,
    parts: &[MergePart],
    output: &str,
    over: Option<&MediaTags>,
) -> Result<JobResult, String> {
    let out = PathBuf::from(ctx.rt.map_media_path(output));
    // The core accepts any platform's absolute form; the mapped paths must be this host's.
    let paths: Vec<String> = parts
        .iter()
        .map(|p| ctx.rt.map_media_path(&p.path))
        .collect();
    if let Some(bad) = std::iter::once(&*out)
        .chain(paths.iter().map(Path::new))
        .find(|p| !p.is_absolute())
    {
        return Err(format!(
            "not an absolute path on this host: {}",
            bad.display()
        ));
    }
    let dir = out.parent().ok_or("output has no directory")?;
    if exists(&out).await {
        return Err(taken(&out));
    }
    ctx.check_disk(dir).await?;
    let (chapters, reencoded) = through_temp(ctx, &out, |scratch, tmp| async move {
        build(ctx, parts, &paths, over, &scratch, &tmp).await
    })
    .await?;
    let bytes = tokio::fs::metadata(&out).await.map_or(0, |m| m.len());
    Ok(JobResult::Merge {
        merge: MergeMeta {
            path: output.into(),
            bytes: bytes as f64,
            duration_seconds: total_seconds(parts),
            chapters,
            reencoded,
        },
    })
}

/// `build` writes `out`'s temporary file, published without overwriting once it succeeds. `out`
/// has a directory and a name, which the callers check.
pub(super) async fn through_temp<T, F, Fut>(ctx: &Ctx, out: &Path, build: F) -> Result<T, String>
where
    F: FnOnce(PathBuf, PathBuf) -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let (dir, name) = out
        .parent()
        .zip(out.file_name())
        .ok_or("output has no directory")?;
    let tmp = dir.join(format!(
        ".{}.merge-{}.tmp",
        name.to_string_lossy(),
        crate::random_hex(4)
    ));
    let scratch = ctx.rt.cache.merge_dir(&ctx.job.id);
    // The temporary file is created here, exclusively, and journaled with its identity: only
    // that file is ever removed, by this job or by a boot after a crash.
    let claimed = async {
        tokio::fs::create_dir_all(&scratch).await?;
        tokio::fs::File::options()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .await?;
        let id = file_id(&tmp).unwrap_or_default();
        let text = format!("{}\n{}\n{id}\n", path_text(out), path_text(&tmp));
        tokio::fs::write(scratch.join(MERGE_JOURNAL), text).await?;
        Ok::<_, std::io::Error>(id)
    };
    let (claimed, built) = match claimed.await {
        Ok(id) => (Some(id), build(scratch.clone(), tmp.clone()).await),
        Err(e) => (None, Err(format!("write job files: {e}"))),
    };
    let published = match built {
        Ok(r) => publish(&tmp, out).await.map(|()| r),
        Err(e) => Err(e),
    };
    if claimed.is_some_and(|id| file_id(&tmp).as_deref() == Some(id.as_str())) {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    let _ = tokio::fs::remove_dir_all(&scratch).await;
    published
}

/// The finished temporary file: chapters of the merged timeline and whether the audio was encoded.
async fn build(
    ctx: &Ctx,
    parts: &[MergePart],
    paths: &[String],
    over: Option<&MediaTags>,
    scratch: &Path,
    tmp: &Path,
) -> Result<(Vec<Chapter>, bool), String> {
    let (tags, chapters, encoding) = (merged_tags(parts, over), chapters(parts), encoding(parts));
    let files = MergeFiles {
        list: path_text(&scratch.join("list.txt")),
        meta: path_text(&scratch.join("meta.txt")),
        graph: path_text(&scratch.join("graph.txt")),
    };
    let graph = match encoding {
        Encoding::Copy => String::new(),
        Encoding::Aac {
            sample_rate,
            channels,
            ..
        } => filter_graph(parts.len(), sample_rate, channels),
    };
    let write = async {
        tokio::fs::create_dir_all(scratch).await?;
        tokio::fs::write(&files.list, concat_list(paths)).await?;
        tokio::fs::write(&files.meta, ffmetadata(&tags, &chapters)).await?;
        tokio::fs::write(&files.graph, graph).await
    };
    write.await.map_err(|e| format!("write merge files: {e}"))?;
    let argv = merge_args(parts, paths, &encoding, &files, &path_text(tmp));
    let chars = argv_chars(&argv);
    if cfg!(windows) && chars > WINDOWS_ARGV_LIMIT {
        return Err(format!(
            "{} parts need a command line of {chars} characters, past the {WINDOWS_ARGV_LIMIT} Windows allows",
            parts.len()
        ));
    }
    let mut bytes = 0;
    for p in paths {
        bytes += tokio::fs::metadata(p).await.map_or(0, |m| m.len());
    }
    ffmpeg(ctx, &argv, total_seconds(parts), bytes).await?;
    let items = freeform_tags(&tags);
    let file = tmp.to_owned();
    tokio::task::spawn_blocking(move || finish_file(&file, &items))
        .await
        .map_err(|e| e.to_string())??;
    Ok((chapters, encoding != Encoding::Copy))
}

/// The run, its `-progress` lines on stdout as progress.
pub(super) async fn ffmpeg(
    ctx: &Ctx,
    argv: &[String],
    total: f64,
    bytes: u64,
) -> Result<(), String> {
    let cmd = Cmd::new("ffmpeg", &ctx.rt.ffmpeg, argv, Pipes::stdout());
    let c = ctx.clone();
    // A slow disk reads `bytes` for longer than a short programme lasts.
    let limit = timeout_ms(total).max(read_limit_ms(bytes));
    ctx.pipeline(limit, vec![cmd], |p| async move {
        let p = &p[0];
        let (_, exit) = tokio::join!(report(&c, p, total), p.wait());
        match exit.code {
            Some(0) => Ok(()),
            _ => Err(p.failure("ffmpeg", 2)),
        }
    })
    .await?
}

async fn report(ctx: &Ctx, p: &Ffmpeg, total: f64) {
    let Some(out) = p.take_stdout() else {
        return;
    };
    let mut lines = BufReader::new(out).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        ctx.pulse();
        if let Some(s) = progress_seconds(&line) {
            ctx.progress((s / total * 100.0).clamp(0.0, 99.0));
        }
    }
}

pub(super) fn path_text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Adds free-form atoms to the `moov` of `path`, which the muxer wrote last (no faststart), in
/// place (nothing before it moves), then flushes the file to disk before it is published.
fn finish_file(path: &Path, items: &[(&str, String)]) -> Result<(), String> {
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(io)?;
    if !items.is_empty() {
        add_freeform(&mut f, items)?;
    }
    f.sync_all().map_err(io)
}

fn io(e: std::io::Error) -> String {
    format!("finish the m4b: {e}")
}

fn add_freeform(f: &mut std::fs::File, items: &[(&str, String)]) -> Result<(), String> {
    let len = f.metadata().map_err(io)?.len() as usize;
    let mut at = 0;
    let moov = loop {
        let mut head = [0u8; 16];
        f.seek(SeekFrom::Start(at as u64)).map_err(io)?;
        let n = f.read(&mut head).map_err(io)?;
        let b = read_box_header(&head[..n], 0, at, len).ok_or("malformed mp4")?;
        if &b.kind == b"moov" {
            break b;
        }
        at = b.end();
    };
    if moov.end() != len {
        return Err("moov is not the last box".into());
    }
    let mut buf = vec![0u8; moov.size];
    f.seek(SeekFrom::Start(at as u64)).map_err(io)?;
    f.read_exact(&mut buf).map_err(io)?;
    let grown = add_freeform_items(&buf, items).map_err(|e| e.to_string())?;
    f.seek(SeekFrom::Start(at as u64)).map_err(io)?;
    f.write_all(&grown).map_err(io)
}
