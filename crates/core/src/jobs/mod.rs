//! The pure half of the background jobs: argv, output parsers and result assembly.
//! Specs: `docs/spec/jobs.md` (framework, sprite), `docs/spec/jobs-pure.md`.
/// Slowest storage a read still waits out.
pub const READ_MIN_BYTES_PER_SECOND: f64 = 10.0 * 1024.0 * 1024.0;
/// Never less: a spin-up, competing readers, a busy NAS. Hung runs are the watchdog's.
pub const READ_MIN_TIMEOUT_MS: u64 = 900_000;

/// Time limit of a run that reads `bytes` of a file.
pub fn read_limit_ms(bytes: u64) -> u64 {
    let ms = bytes as f64 / READ_MIN_BYTES_PER_SECOND * 1000.0;
    ms.max(READ_MIN_TIMEOUT_MS as f64) as u64
}

pub mod align;
pub mod cover;
pub mod ctc;
pub mod cues;
pub mod fbank;
pub mod fingerprint;
pub mod key;
pub mod melody;
pub mod merge;
pub mod ocr;
pub mod optimize;
pub mod pcm;
pub mod recording;
pub mod scan;
pub mod separate;
pub mod sprite;
pub mod srt;
pub mod still;
pub mod subtitles;
pub mod sync;
pub mod transcribe;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_file_raises_the_read_limit_above_the_floor() {
        assert_eq!(read_limit_ms(0), READ_MIN_TIMEOUT_MS);
        assert_eq!(read_limit_ms(80 << 30), 8_192_000);
    }
}
