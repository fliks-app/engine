//! `Transcribe` validation. Spec: `docs/spec/subtitle-jobs.md` section 7.
use super::ocr::two_letter;
use super::subtitles::MAX_STREAM_INDEX;
use crate::api::{AudioStreamInfo, MediaInfo};
use crate::probe::iso639_1;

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

/// The track's language as Whisper names it (ISO 639-1) from its tag (`fre`, `fra`, `fr-CA`);
/// `None` when undetermined or unknown, Whisper then detects it.
pub fn track_language(track: &AudioStreamInfo) -> Option<String> {
    [Some(track.language.as_str()), track.language_tag.as_deref()]
        .into_iter()
        .flatten()
        .find_map(iso639_1)
        .map(String::from)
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
    fn the_track_tag_maps_to_whispers_code() {
        for (language, tag, want) in [
            ("fre", None, "fr"),
            ("fra", None, "fr"),
            ("fr", None, "fr"),
            ("ger", None, "de"),
            ("deu", None, "de"),
            ("de", None, "de"),
            ("chi", None, "zh"),
            ("zho", None, "zh"),
            ("zh", None, "zh"),
            ("und", Some("pt-BR"), "pt"),
            ("und", Some("zh-Hant"), "zh"),
            ("und", Some("de-AT"), "de"),
            ("qaa", Some("fr-CA"), "fr"),
        ] {
            assert_eq!(
                track_language(&track(language, tag)).as_deref(),
                Some(want),
                "{language} {tag:?}"
            );
        }
        for (language, tag) in [
            ("und", None),
            ("", None),
            ("xx", None),
            ("und", Some("mul")),
        ] {
            assert_eq!(
                track_language(&track(language, tag)),
                None,
                "{language} {tag:?}"
            );
        }
    }
}
