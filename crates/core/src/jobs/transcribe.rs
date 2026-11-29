//! `Transcribe` validation. Spec: `docs/spec/subtitle-jobs.md` section 7.
use super::ocr::{TESSERACT_PACKS, two_letter};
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

/// The track's language as two letters: its tag (`fr`, `fra`, `fr-CA`), `None` when undetermined.
pub fn track_language(track: &AudioStreamInfo) -> Option<String> {
    [Some(track.language.as_str()), track.language_tag.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|t| {
            let t = t.trim().to_ascii_lowercase();
            let base = t.split(['-', '_']).next().unwrap_or("");
            two_letter(base).or_else(|| {
                TESSERACT_PACKS
                    .iter()
                    .find(|(_, pack)| *pack == base)
                    .map(|(code, _)| (*code).to_string())
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(language: &str, tag: Option<&str>) -> AudioStreamInfo {
        AudioStreamInfo {
            language: language.into(),
            language_tag: tag.map(String::from),
            ..Default::default()
        }
    }

    #[test]
    fn the_track_tag_maps_to_two_letters() {
        assert_eq!(track_language(&track("fra", None)).as_deref(), Some("fr"));
        assert_eq!(
            track_language(&track("und", Some("de-AT"))).as_deref(),
            Some("de")
        );
        assert_eq!(track_language(&track("en", None)).as_deref(), Some("en"));
        assert_eq!(track_language(&track("und", None)), None);
    }
}
