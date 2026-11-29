//! `Transcribe` validation. Spec: `docs/spec/subtitle-jobs.md` section 7.
use super::ocr::two_letter;
use super::subtitles::MAX_STREAM_INDEX;
use crate::api::{AudioStreamInfo, MediaInfo};

pub fn validate<'a>(
    info: &'a MediaInfo,
    audio_index: u32,
    language: Option<&str>,
) -> Result<&'a AudioStreamInfo, String> {
    if audio_index > MAX_STREAM_INDEX {
        return Err(format!("Invalid stream index: above {MAX_STREAM_INDEX}"));
    }
    if let Some(lang) = language.filter(|s| !s.is_empty())
        && two_letter(lang).is_none()
    {
        return Err("Transcribe language must be two ASCII letters".into());
    }
    info.audio
        .iter()
        .find(|a| a.stream_index == audio_index)
        .ok_or_else(|| "Transcribe needs audioIndex in info.audio".to_string())
}
