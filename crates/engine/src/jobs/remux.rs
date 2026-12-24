//! The `RecordingRemux` job: a recording's parts copied into one `.mkv`, written beside its final
//! name as a `Merge` is. Spec: `docs/spec/jobs.md` section 12.
use super::merge::{ffmpeg, path_text, through_temp};
use super::{Cmd, Ctx};
use crate::proc::Pipes;
use crate::safe_write::{exists, taken};
use fliks_engine_core::api::{JobResult, RemuxMeta, RemuxPart};
use fliks_engine_core::jobs::merge::timeout_ms;
use fliks_engine_core::jobs::recording::*;
use std::path::PathBuf;
use tokio::io::AsyncReadExt;

pub async fn run(ctx: &Ctx, parts: &[RemuxPart], output: &str) -> Result<JobResult, String> {
    let out = PathBuf::from(ctx.rt.map_media_path(output));
    let paths: Vec<String> = parts
        .iter()
        .map(|p| ctx.rt.map_media_path(&p.path))
        .collect();
    let dir = out.parent().ok_or("output has no directory")?;
    if !out.is_absolute() {
        return Err(format!(
            "not an absolute path on this host: {}",
            out.display()
        ));
    }
    if exists(&out).await {
        return Err(taken(&out));
    }
    let mut size = 0;
    for p in &paths {
        let meta = tokio::fs::metadata(p).await;
        size += meta.map_err(|e| format!("part {p}: {e}"))?.len();
    }
    ctx.rt.check_room(dir, size).await?;
    let streams = streams(ctx, &paths[0]).await?;
    let total = total_seconds(parts);
    through_temp(ctx, &out, |scratch, tmp| async move {
        let list = scratch.join("list.txt");
        tokio::fs::write(&list, concat_list(parts, &paths))
            .await
            .map_err(|e| format!("write job files: {e}"))?;
        ffmpeg(
            ctx,
            &args(&path_text(&list), &streams, &path_text(&tmp)),
            total,
        )
        .await?;
        let file = tokio::fs::File::options().write(true).open(&tmp).await;
        let synced = match file {
            Ok(f) => f.sync_all().await,
            Err(e) => Err(e),
        };
        synced.map_err(|e| format!("flush the mkv: {e}"))
    })
    .await?;
    let bytes = tokio::fs::metadata(&out).await.map_or(0, |m| m.len());
    Ok(JobResult::RecordingRemux {
        recording_remux: RemuxMeta {
            path: output.into(),
            bytes: bytes as f64,
            duration_seconds: total,
        },
    })
}

/// The stream indices of the first part that go into the output.
async fn streams(ctx: &Ctx, first: &str) -> Result<Vec<u32>, String> {
    let argv = stream_args(first);
    let cmd = Cmd::new("ffprobe", &ctx.rt.ffprobe, &argv, Pipes::stdout());
    let out = ctx
        .pipeline(timeout_ms(0.0), vec![cmd], |p| async move {
            let p = &p[0];
            let mut text = String::new();
            if let Some(mut out) = p.take_stdout() {
                let _ = out.read_to_string(&mut text).await;
            }
            match p.wait().await.code {
                Some(0) => Ok(text),
                _ => Err(p.failure("ffprobe", 2)),
            }
        })
        .await??;
    let kept = kept_streams(&out);
    if kept.is_empty() {
        return Err(format!("no stream to copy in {first}"));
    }
    Ok(kept)
}
