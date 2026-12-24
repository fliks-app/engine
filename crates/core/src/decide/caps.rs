//! Host capabilities as the decision reads them.
use super::qualities::source_total_bps;
use crate::api::{HostCaps, MediaInfo, Platform, PlaybackSource, QualityCaps, StreamingConfig};
use crate::ladder::{Rung, bucket_resolution_height};

impl HostCaps {
    pub fn probe(&self, name: &str) -> bool {
        self.probes.iter().any(|p| p == name)
    }

    /// QSV derives from a VAAPI device, which only Linux has.
    pub fn has_vaapi(&self) -> bool {
        self.platform == Platform::Linux
    }
}

impl StreamingConfig {
    /// The conversion limit a file meets: none without a video stream, whose sound stays free.
    pub fn conversion_limit(&self, info: &MediaInfo) -> Option<u32> {
        self.video_conversion_max_height
            .filter(|_| !info.video.is_empty())
    }
}

impl QualityCaps {
    pub fn is_none(&self) -> bool {
        self.max_height.is_none()
            && self.max_bitrate_bps.is_none()
            && self.max_converted_height.is_none()
    }

    pub fn conversion_off(&self) -> bool {
        self.max_converted_height == Some(0)
    }

    /// Whether a conversion may keep the size of a `width`x`height` source.
    pub fn converts_source_size(&self, width: Option<u32>, height: Option<u32>) -> bool {
        self.max_converted_height
            .is_none_or(|h| h >= bucket_resolution_height(width, height))
    }

    /// A source taller or heavier than a cap is neither direct play nor remux.
    pub fn exceeded_by(&self, source: &PlaybackSource) -> bool {
        self.max_height
            .is_some_and(|h| source.height.is_some_and(|sh| sh > h))
            || self
                .max_bitrate_bps
                .is_some_and(|b| source_total_bps(source) > b as f64)
    }

    fn allows(&self, r: &Rung) -> bool {
        self.max_height.is_none_or(|h| r.max_height <= h)
            && self.max_converted_height.is_none_or(|h| r.max_height <= h)
            && self
                .max_bitrate_bps
                .is_none_or(|b| r.video_bps + r.audio_bps <= b as f64)
    }

    /// The rungs within the caps; when none is, the cheapest one, so a session can always play.
    pub fn rungs<'a>(&self, ladder: impl IntoIterator<Item = &'a Rung>) -> Vec<&'a Rung> {
        let all: Vec<&Rung> = ladder.into_iter().collect();
        let kept: Vec<&Rung> = all.iter().copied().filter(|r| self.allows(r)).collect();
        if !kept.is_empty() || self.is_none() {
            return kept;
        }
        all.into_iter()
            .min_by(|a, b| a.video_bps.total_cmp(&b.video_bps))
            .into_iter()
            .collect()
    }

    /// Whether the rung named `quality` (either ladder) is served under these caps.
    pub fn allows_quality(&self, quality: &str) -> bool {
        if self.conversion_off() {
            return false;
        }
        let ladder = crate::ladder::ladder(quality.ends_with("-hdr"));
        self.rungs(ladder).iter().any(|r| r.name == quality)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ladder::SDR_LADDER;

    fn names(c: &QualityCaps) -> Vec<&'static str> {
        c.rungs(SDR_LADDER).iter().map(|r| r.name).collect()
    }

    #[test]
    fn height_and_bitrate_trim_the_ladder() {
        let none = QualityCaps::default();
        assert_eq!(names(&none).len(), SDR_LADDER.len());
        let h = QualityCaps {
            max_height: Some(720),
            ..none
        };
        assert_eq!(names(&h)[0], "720p");
        assert!(!names(&h).contains(&"1080p"));
        assert!(names(&h).contains(&"eco-720p"));
        let b = QualityCaps {
            max_bitrate_bps: Some(2_200_000),
            ..none
        };
        assert_eq!(names(&b)[0], "480p");
        assert!(h.allows_quality("480p") && !h.allows_quality("1080p"));
    }

    #[test]
    fn an_impossible_cap_keeps_the_cheapest_rung() {
        let c = QualityCaps {
            max_height: Some(100),
            ..QualityCaps::default()
        };
        assert_eq!(names(&c), ["144p"]);
        assert!(c.allows_quality("144p") && !c.allows_quality("240p"));
    }

    #[test]
    fn the_conversion_limit_trims_rungs_and_leaves_the_source_alone() {
        let limit = |h| QualityCaps {
            max_converted_height: Some(h),
            ..QualityCaps::default()
        };
        assert_eq!(names(&limit(480))[0], "480p");
        assert!(limit(480).allows_quality("480p") && !limit(480).allows_quality("720p"));
        assert!(!limit(480).converts_source_size(Some(1920), Some(1080)));
        assert!(limit(1080).converts_source_size(Some(1920), Some(800)));
        // Off still names a rung, so ladder readers never index an empty list.
        assert_eq!(names(&limit(0)), ["144p"]);
        assert!(!limit(0).allows_quality("144p"));
        let source = PlaybackSource {
            height: Some(2160),
            ..serde_json::from_str(SOURCE).unwrap()
        };
        assert!(!limit(0).exceeded_by(&source));
    }

    const SOURCE: &str = r#"{"container":"mkv","videoCodec":"h264","audioCodec":"aac"}"#;
}
