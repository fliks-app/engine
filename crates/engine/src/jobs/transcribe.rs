//! The `Transcribe` job: the speech of an audio stream as SRT text. Spec: `docs/spec/subtitle-jobs.md` section 7.
use super::Ctx;
use crate::karaoke::{base_argv, recognise_audio};
use fliks_engine_core::api::{JobResult, MediaInfo, ModelKind, job_errors};
use fliks_engine_core::jobs::transcribe as pure;

pub fn validate(info: &MediaInfo, audio_index: u32, language: Option<&str>) -> Result<(), String> {
    pure::validate(info, audio_index, language)?;
    Ok(())
}

pub async fn run(
    ctx: &Ctx,
    info: &MediaInfo,
    audio_index: u32,
    language: Option<&str>,
    model: Option<&str>,
) -> Result<JobResult, String> {
    let track = pure::validate(info, audio_index, language)?;
    let k = &ctx.rt.karaoke;
    let tools = k.tools(&ctx.rt.ffmpeg).await;
    let whisper = tools.whisper.clone().ok_or_else(|| {
        job_errors::message(
            job_errors::UNSUPPORTED,
            "no speech recogniser (whisper-cli) is installed",
        )
    })?;
    let picked = k.models().pick(model, ModelKind::Alignment)?;
    if picked.ctc.is_some() {
        return Err(format!("{} is not a speech recogniser model", picked.id));
    }
    let language = language
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_ascii_lowercase)
        .or_else(|| pure::track_language(track));
    let scratch = ctx.rt.cache.merge_dir(&ctx.job.id);
    tokio::fs::create_dir_all(&scratch)
        .await
        .map_err(|e| format!("create scratch: {e}"))?;
    let model_file = picked.file("model.bin");
    let ran = recognise_audio(
        ctx,
        &whisper,
        &scratch,
        &format!("0:{}", track.stream_index),
        tools.whisper_backend,
        |wav, prefix, gpu| {
            let mut argv = base_argv(&model_file, wav, prefix, language.as_deref(), gpu);
            argv.extend(["-osrt", "-oj", "-ml", "42", "-sow"].map(String::from));
            argv
        },
    )
    .await;
    let out = match ran {
        Ok((_, duration_ms, prefix)) => read(&prefix, language, duration_ms).await,
        Err(e) => Err(e),
    };
    let _ = tokio::fs::remove_dir_all(&scratch).await;
    out
}

async fn read(
    prefix: &std::path::Path,
    language: Option<String>,
    duration_ms: u32,
) -> Result<JobResult, String> {
    let srt = tokio::fs::read_to_string(prefix.with_extension("srt"))
        .await
        .map_err(|e| format!("whisper wrote no subtitles: {e}"))?;
    let language = match language {
        Some(l) => l,
        None => {
            let json = tokio::fs::read_to_string(prefix.with_extension("json"))
                .await
                .map_err(|e| format!("whisper wrote no result: {e}"))?;
            serde_json::from_str::<serde_json::Value>(&json)
                .ok()
                .and_then(|v| v["result"]["language"].as_str().map(String::from))
                .filter(|l| !l.is_empty())
                .ok_or("whisper reported no language")?
        }
    };
    Ok(JobResult::Transcribe {
        srt,
        language,
        duration_seconds: f64::from(duration_ms) / 1000.0,
    })
}
