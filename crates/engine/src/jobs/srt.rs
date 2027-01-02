//! The `SubtitleToSrt` job: one ffmpeg run, SRT text on stdout.
use super::{CANCELLED, Cmd, Ctx, read_limit_ms, subtitles};
use crate::proc::Pipes;
use crate::runtime::Runtime;
use fliks_engine_core::api::{JobKind, JobResult, MediaInfo, SrtSource};
use fliks_engine_core::jobs::srt as pure;
use std::path::Path;
use tokio::io::AsyncReadExt;

pub fn validate(rt: &Runtime, info: &MediaInfo, source: &SrtSource) -> Result<(), String> {
    pure::validate_srt(info, source)?;
    input(rt, 0, source).map(drop)
}

/// The ffmpeg input of a source: a sidecar on this host, or the cached extract of a stream.
fn input(rt: &Runtime, media_file_id: u32, source: &SrtSource) -> Result<String, String> {
    match source {
        SrtSource::File { path } => rt
            .map_absolute(path)
            .ok_or_else(|| "SubtitleToSrt file path must be absolute".into()),
        SrtSource::Stream { index } => {
            let dir = rt.cache.subtitles_dir(media_file_id);
            Ok(subtitles::ass_path(&dir, *index)
                .to_string_lossy()
                .into_owned())
        }
    }
}

pub async fn run(ctx: &Ctx, info: &MediaInfo, source: &SrtSource) -> Result<JobResult, String> {
    pure::validate_srt(info, source)?;
    let input = input(&ctx.rt, ctx.job.req.media.media_file_id, source)?;
    if matches!(source, SrtSource::Stream { .. }) && !Path::new(&input).exists() {
        let extracted = extract(ctx, info).await;
        // Another track failing leaves this one served.
        if !Path::new(&input).exists() {
            extracted?;
        }
    }
    let argv = pure::to_srt_argv(&input, None);
    let cmd = Cmd::new("ffmpeg", &ctx.rt.ffmpeg, &argv, Pipes::stdout());
    let srt = ctx
        .pipeline(
            read_limit_ms(&input, 1.0).await,
            vec![cmd],
            |p| async move {
                let ff = &p[0];
                let mut out = ff.take_stdout().ok_or("ffmpeg produced no stdout")?;
                let mut buf = Vec::new();
                out.read_to_end(&mut buf).await.map_err(|e| e.to_string())?;
                match ff.wait().await.code {
                    Some(0) => String::from_utf8(buf).map_err(|_| "ffmpeg SRT is not UTF-8".into()),
                    _ => Err(ff.failure("ffmpeg", 2)),
                }
            },
        )
        .await??;
    Ok(JobResult::SubtitleToSrt { srt })
}

/// Joins or starts the file's `SubtitleExtract` at this job's priority and awaits it, on no slot.
async fn extract(ctx: &Ctx, info: &MediaInfo) -> Result<(), String> {
    let mut req = ctx.job.req.clone();
    req.kind = JobKind::SubtitleExtract { info: info.clone() };
    req.priority = Some(ctx.job.priority());
    let mut events = ctx.rt.events.subscribe();
    let child = super::submit_child(&ctx.rt, req)?;
    let _ = ctx.job.child.set(child.clone());
    super::raise_by_id(&ctx.rt, &child.id, ctx.job.priority());
    let mut cancel = ctx.job.cancel.subscribe();
    tokio::select! {
        _ = ctx.rt.job_result(&mut events, &child.id) => {}
        _ = cancel.wait_for(|c| *c) => return Err(CANCELLED.into()),
    }
    child.snapshot().error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::FOREIGN;

    #[test]
    fn a_sidecar_is_opened_at_its_mapped_path() {
        let (from, to, path) = FOREIGN;
        let rt = Runtime::with_mapping(from, to);
        let file = SrtSource::File { path: path.into() };
        assert_eq!(input(&rt, 1, &file).unwrap(), format!("{to}/x.mkv"));
        let rel = SrtSource::File {
            path: "x.srt".into(),
        };
        assert!(input(&rt, 1, &rel).is_err());
        let cached = rt.cache.subtitles_dir(1).join("2.ass");
        assert_eq!(
            input(&rt, 1, &SrtSource::Stream { index: 2 }).unwrap(),
            cached.to_string_lossy()
        );
    }
}
