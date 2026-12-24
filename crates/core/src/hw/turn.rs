//! A video its metadata turns, turned by the card that decodes it.
use super::decoders::{Surface, caps_for_source, source_decoder};
use crate::api::{HostCaps, HwAccel, Platform};
use serde::Deserialize;

/// What ffmpeg does to the stored picture of a turned file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Turn {
    Clock,
    Cclock,
    Reversal,
    Hflip,
    Vflip,
    ClockFlip,
    CclockFlip,
}

pub(crate) const ROTATIONS: [Turn; 3] = [Turn::Clock, Turn::Cclock, Turn::Reversal];
pub(crate) const MIRRORS: [Turn; 4] = [Turn::Hflip, Turn::Vflip, Turn::ClockFlip, Turn::CclockFlip];

impl Turn {
    /// From ffprobe's `rotation` and the matrix's handedness, as ffmpeg's autorotate reads them;
    /// `None` when upright or off a quarter turn.
    pub fn of(degrees: i32, mirrored: bool) -> Option<Self> {
        Some(match (degrees.rem_euclid(360), mirrored) {
            (270, false) => Self::Clock,
            (90, false) => Self::Cclock,
            (180, false) => Self::Reversal,
            (180, true) => Self::Hflip,
            (0, true) => Self::Vflip,
            (90, true) => Self::ClockFlip,
            (270, true) => Self::CclockFlip,
            _ => return None,
        })
    }

    /// The `dir` of `transpose_vaapi` and `transpose_cuda`.
    fn dir(self) -> &'static str {
        match self {
            Self::Clock => "clock",
            Self::Cclock => "cclock",
            Self::Reversal => "reversal",
            Self::Hflip => "hflip",
            Self::Vflip => "vflip",
            Self::ClockFlip => "clock_flip",
            Self::CclockFlip => "cclock_flip",
        }
    }

    /// The same turn on software frames: what the boot probe holds the card to.
    pub(crate) fn software(self) -> &'static str {
        match self {
            Self::Clock => "transpose=clock",
            Self::Cclock => "transpose=cclock",
            Self::Reversal => "hflip,vflip",
            Self::Hflip => "hflip",
            Self::Vflip => "vflip",
            Self::ClockFlip => "transpose=clock_flip",
            Self::CclockFlip => "transpose=cclock_flip",
        }
    }

    /// The filter on frames of `surface`; `None` where no card turns them.
    pub(crate) fn filter(self, surface: Surface) -> Option<String> {
        let name = match surface {
            Surface::Vaapi => "transpose_vaapi",
            Surface::Cuda => "transpose_cuda",
            _ => return None,
        };
        Some(format!("{name}=dir={}", self.dir()))
    }

    /// The flag the boot probe sets when this turn's group came out right at this depth.
    pub(crate) fn probe_name(self, ten_bit: bool) -> &'static str {
        match (ROTATIONS.contains(&self), ten_bit) {
            (true, false) => "turn",
            (true, true) => "turn10bit",
            (false, false) => "mirror",
            (false, true) => "mirror10bit",
        }
    }
}

/// Whether the run's own card decodes this source and turns it, as the boot probe saw it do.
pub(crate) fn on_gpu(
    caps: &HostCaps,
    codec: Option<&str>,
    pixel_format: Option<&str>,
    depth: u32,
    interlaced: bool,
    turn: Option<Turn>,
) -> bool {
    let Some(turn) = turn else {
        return false;
    };
    // The probe proved progressive 4:2:0 only.
    if interlaced
        || !matches!(pixel_format, Some("yuv420p" | "yuv420p10le"))
        || !caps.probe(turn.probe_name(depth > 8))
    {
        return false;
    }
    let caps_of = caps_for_source(caps, codec, pixel_format, false);
    let d = source_decoder(codec, depth, caps.hw_accel, &caps_of);
    // A QSV run reads through VAAPI what its own decoder cannot: the same card's surfaces.
    let vaapi_for_qsv = caps.hw_accel == HwAccel::Qsv
        && d.hw() == HwAccel::Vaapi
        && caps.platform != Platform::Win32;
    let own = d.hw() == caps.hw_accel || vaapi_for_qsv;
    own && turn.filter(d.surface()).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_is_read_as_autorotate_reads_it() {
        use Turn::*;
        for (degrees, mirrored, want) in [
            (0, false, None),
            (-90, false, Some(Clock)),
            (90, false, Some(Cclock)),
            (-180, false, Some(Reversal)),
            (-180, true, Some(Hflip)),
            (0, true, Some(Vflip)),
            (90, true, Some(ClockFlip)),
            (-90, true, Some(CclockFlip)),
            (45, false, None),
        ] {
            assert_eq!(Turn::of(degrees, mirrored), want, "{degrees} {mirrored}");
        }
    }
}
