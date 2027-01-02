//! Background jobs (M5): `POST /v1/jobs` and the `BgJob*` events. Spec: `docs/spec/jobs.md`.
use super::{
    AlignLine, AlignMeta, Chapter, Fingerprint, HwAccel, MediaFamily, MediaInfo, MediaRef,
    MediaTags, MelodyMeta, MelodySpan, OptimizeLevel, OptimizePayload, SeparateMeta, SourceScan,
    VerifyPayload,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// What a job does; new kinds are additive variants.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type")]
pub enum JobKind {
    /// Seek-bar thumbnails: `sprite.jpg` + `sprite.json`, served by the data plane.
    #[schema(title = "SpriteJob")]
    Sprite { info: MediaInfo },
    /// Keyframe scan of the whole file; needs a video stream in `info`.
    #[schema(title = "ScanJob")]
    Scan { info: MediaInfo },
    /// Chromaprint of the head of the file (an intro) or of its tail (an outro).
    #[schema(title = "FingerprintJob")]
    Fingerprint {
        window: FingerprintWindow,
        /// `introMaxLookupMinutes`: minutes of audio read; absent or 0: 10.
        #[serde(
            default,
            rename = "maxLookupMinutes",
            skip_serializing_if = "Option::is_none"
        )]
        max_lookup_minutes: Option<f64>,
    },
    /// Every embedded text track of the file as WebVTT, stored in the engine cache and served by
    /// the subtitle routes (`info.subtitles` names the tracks; image-based ones are skipped).
    #[schema(title = "SubtitleExtractJob")]
    SubtitleExtract { info: MediaInfo },
    /// Image-based embedded track (PGS or VobSub) OCR'd to SRT text.
    #[schema(title = "SubtitleOcrJob")]
    SubtitleOcr {
        info: MediaInfo,
        #[serde(rename = "streamIndex")]
        stream_index: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
    },
    /// The speech of an audio stream written as SRT text by the speech recogniser. Needs
    /// `whisper-cli` and an installed `alignment` model that is not a CTC one.
    #[schema(title = "TranscribeJob")]
    Transcribe {
        info: MediaInfo,
        /// `streamIndex` of an entry of `info.audio`.
        #[serde(rename = "audioIndex")]
        audio_index: u32,
        /// Two-letter code of the speech; absent: detected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        /// An `alignment` model id of the speech recogniser; absent: the default one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// Sidecar subtitle re-timed against audio or a reference track.
    #[schema(title = "SubtitleSyncJob")]
    SubtitleSync {
        info: MediaInfo,
        subtitle: SubtitleText,
        reference: SyncReference,
        #[serde(
            default,
            rename = "maxOffsetSeconds",
            skip_serializing_if = "Option::is_none"
        )]
        max_offset_seconds: Option<f64>,
        #[serde(
            default,
            rename = "noFixFramerate",
            skip_serializing_if = "Option::is_none"
        )]
        no_fix_framerate: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gss: Option<bool>,
    },
    /// A non-SRT sidecar or an embedded text track, converted to SRT text.
    #[schema(title = "SubtitleToSrtJob")]
    SubtitleToSrt { info: MediaInfo, source: SrtSource },
    /// The embedded picture of an audio file (`info.cover`), kept in the engine cache and read
    /// with `GET /v1/covers/{mediaFileId}`.
    #[schema(title = "CoverJob")]
    Cover { info: MediaInfo },
    /// One JPEG frame of a video file, kept in the engine cache and read with
    /// `GET /v1/stills/{mediaFileId}/{jobId}`: the best of 24 frames from `atSeconds`, else from a tenth
    /// of `info.durationSeconds`.
    #[schema(title = "StillJob")]
    Still {
        info: MediaInfo,
        #[serde(default, rename = "atSeconds", skip_serializing_if = "Option::is_none")]
        at_seconds: Option<f64>,
    },
    /// The ordered audio files of one audiobook merged into one `.m4b` written at `output`, with a
    /// chapter per part (or the part's own chapters), the first cover and the parts' tags.
    /// `media` names the first part: it identifies the job (cancel, invalidate).
    #[schema(title = "MergeJob")]
    Merge {
        parts: Vec<MergePart>,
        /// Absolute `.m4b` path; the job fails when it exists. Written whole or not at all.
        output: String,
        /// Fields that win over what the parts carry (the book's own title, author...).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tags: Option<MediaTags>,
    },
    /// The parts of one live recording copied into one `.mkv` at `output`, teletext dropped.
    /// The host sends only parts whose streams match; `media` names the first one.
    #[schema(title = "RecordingRemuxJob")]
    RecordingRemux {
        parts: Vec<RemuxPart>,
        /// Absolute `.mkv` path; the job fails when it exists. Written whole or not at all.
        output: String,
    },
    /// The audio of `media` decoded to raw signed 16-bit little-endian PCM written at `output`,
    /// whole or not at all: `rate` Hz (absent: 24000), `channels` interleaved channels (absent: 1).
    #[schema(title = "PcmJob")]
    Pcm {
        /// Absolute path; the job fails when it exists.
        output: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rate: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channels: Option<u32>,
    },
    /// The vocals and the accompaniment of the audio file `media` names, as Opus files written at
    /// the absolute paths given (at least one). `guide` is the accompaniment with the vocals
    /// kept low, to sing along. Needs a separation model (`GET /v1/models`) and an ONNX runtime.
    #[schema(title = "SeparateJob")]
    Separate {
        info: MediaInfo,
        /// A `separation` model id; absent: the default one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vocals: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instrumental: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guide: Option<String>,
        /// Share of the vocals mixed into `guide`, 0 to 1; absent: 0.25.
        #[serde(
            default,
            rename = "guideVocalsGain",
            skip_serializing_if = "Option::is_none"
        )]
        guide_vocals_gain: Option<f64>,
        /// Opus bitrate of every output; absent: 96.
        #[serde(
            default,
            rename = "bitrateKbps",
            skip_serializing_if = "Option::is_none"
        )]
        bitrate_kbps: Option<u32>,
        /// Hardware providers the networks may run on (`cpu` always may); absent: every one the
        /// runtime lists but `openvino`; empty: the CPU only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        providers: Option<Vec<String>>,
        /// The version of `model` the stems must come from (a host that leases the job sets it): the engine
        /// installs or updates the model when its manifest has that version and its licence is clear,
        /// else fails `model`.
        #[serde(
            default,
            rename = "modelVersion",
            skip_serializing_if = "Option::is_none"
        )]
        model_version: Option<String>,
    },
    /// Times the words of `lines` on the vocal stem `media` names: a CTC network forces the known
    /// words onto the audio, else speech recognition gives word times they are matched onto.
    /// Lines with times keep within them. Needs an `alignment` model.
    #[schema(title = "AlignJob")]
    Align {
        lines: Vec<AlignLine>,
        /// ISO 639 code of the singing; absent: detected from the lyrics.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        /// An `alignment` model id; absent: the installed CTC model of the language, else the
        /// speech recogniser's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Hardware providers a CTC network may run on (`cpu` always may); absent or empty: the
        /// CPU only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        providers: Option<Vec<String>>,
        /// Absolute path on this host of the vocal stem when `media` is the mix: word ends and
        /// silences are read from it. Absent: from `media`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voicing: Option<String>,
    },
    /// The notes sung in each of `spans` of the vocal stem `media` names. Needs a `melody` model
    /// and an ONNX runtime.
    #[schema(title = "MelodyJob")]
    Melody {
        spans: Vec<MelodySpan>,
        /// A `melody` model id; absent: the default one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// Optimisation of one file by the plan (`docs/spec/jobs.md` section 11); the worker loop runs it
    /// from a lease (`PROTOCOL.md`), `/v1/jobs` accepts it too.
    #[schema(title = "OptimizeJob")]
    Optimize { payload: OptimizePayload },
    /// Integrity check of one file: full read, then a counted software decode.
    #[schema(title = "VerifyJob")]
    Verify { payload: VerifyPayload },
}

/// One `part-NNN.ts` of a recording, in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RemuxPart {
    pub path: String,
    pub duration_seconds: f64,
}

/// The `.mkv` a `RecordingRemux` wrote.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RemuxMeta {
    pub path: String,
    pub bytes: f64,
    /// The measured duration of the `.mkv`.
    pub duration_seconds: f64,
}

/// One audio file of a `Merge`, in listening order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MergePart {
    /// Absolute path, already authorised by the host.
    pub path: String,
    pub info: MediaInfo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SubtitleFormat {
    Srt,
    Sub,
    Ass,
    Ssa,
    Vtt,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleText {
    pub format: SubtitleFormat,
    pub text: String,
}

/// Where the SRT conversion reads. `file` is an absolute sidecar; `stream` is a text track of the job's media.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SrtSource {
    File { path: String },
    Stream { index: u32 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SyncReference {
    Auto,
    AudioStream { index: u32 },
    SubtitleStream { index: u32 },
    File { path: String },
}

/// Which audio the fingerprint reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum FingerprintWindow {
    /// The first lookup seconds, read by fpcalc itself (`baseOffsetSec` 0).
    Head,
    /// The last lookup seconds of a file of known duration.
    Outro {
        #[serde(rename = "durationSeconds")]
        duration_seconds: f64,
    },
}

impl JobKind {
    pub fn name(&self) -> &'static str {
        match self {
            JobKind::Sprite { .. } => "Sprite",
            JobKind::Scan { .. } => "Scan",
            JobKind::Fingerprint { .. } => "Fingerprint",
            JobKind::SubtitleExtract { .. } => "SubtitleExtract",
            JobKind::SubtitleOcr { .. } => "SubtitleOcr",
            JobKind::Transcribe { .. } => "Transcribe",
            JobKind::SubtitleSync { .. } => "SubtitleSync",
            JobKind::SubtitleToSrt { .. } => "SubtitleToSrt",
            JobKind::Cover { .. } => "Cover",
            JobKind::Still { .. } => "Still",
            JobKind::Merge { .. } => "Merge",
            JobKind::RecordingRemux { .. } => "RecordingRemux",
            JobKind::Pcm { .. } => "Pcm",
            JobKind::Separate { .. } => "Separate",
            JobKind::Align { .. } => "Align",
            JobKind::Melody { .. } => "Melody",
            JobKind::Optimize { .. } => "Optimize",
            JobKind::Verify { .. } => "Verify",
        }
    }

    /// The probe result the job is built from; `Fingerprint` reads the file alone.
    pub fn info(&self) -> Option<&MediaInfo> {
        match self {
            JobKind::Sprite { info }
            | JobKind::Scan { info }
            | JobKind::SubtitleExtract { info }
            | JobKind::SubtitleOcr { info, .. }
            | JobKind::Transcribe { info, .. }
            | JobKind::SubtitleSync { info, .. }
            | JobKind::SubtitleToSrt { info, .. }
            | JobKind::Separate { info, .. }
            | JobKind::Still { info, .. }
            | JobKind::Cover { info } => Some(info),
            JobKind::Fingerprint { .. }
            | JobKind::Merge { .. }
            | JobKind::RecordingRemux { .. }
            | JobKind::Pcm { .. }
            | JobKind::Align { .. }
            | JobKind::Melody { .. }
            | JobKind::Optimize { .. }
            | JobKind::Verify { .. } => None,
        }
    }

    /// The families of file the kind applies to.
    pub fn families(&self) -> &'static [MediaFamily] {
        match self {
            JobKind::Sprite { .. }
            | JobKind::Fingerprint { .. }
            | JobKind::SubtitleExtract { .. }
            | JobKind::SubtitleOcr { .. }
            | JobKind::Transcribe { .. }
            | JobKind::SubtitleToSrt { .. }
            | JobKind::Still { .. }
            | JobKind::Optimize { .. }
            | JobKind::Verify { .. } => VIDEO_ONLY,
            JobKind::Scan { .. }
            | JobKind::SubtitleSync { .. }
            | JobKind::Pcm { .. }
            | JobKind::Cover { .. }
            | JobKind::RecordingRemux { .. } => ANY,
            JobKind::Merge { .. }
            | JobKind::Separate { .. }
            | JobKind::Align { .. }
            | JobKind::Melody { .. } => AUDIO_ONLY,
        }
    }
}

const VIDEO_ONLY: &[MediaFamily] = &[MediaFamily::Video];
const AUDIO_ONLY: &[MediaFamily] = &[MediaFamily::Audio];
// Sync aligns cues on the audio track, so a probe without video is enough.
const ANY: &[MediaFamily] = &[MediaFamily::Video, MediaFamily::Audio];

/// Which families of file each job kind applies to (`hello.jobFamilies`); `families` is the
/// per-request form, a test keeps the two equal. `Optimize` and `Verify` are leased by workers
/// (accepted on the cpu lane through `/v1/jobs`, tests only), so they are not listed.
pub const JOB_FAMILIES: &[(&str, &[MediaFamily])] = &[
    ("Sprite", VIDEO_ONLY),
    ("Scan", ANY),
    ("Fingerprint", VIDEO_ONLY),
    ("SubtitleExtract", VIDEO_ONLY),
    ("SubtitleOcr", VIDEO_ONLY),
    ("Transcribe", VIDEO_ONLY),
    ("SubtitleSync", ANY),
    ("SubtitleToSrt", VIDEO_ONLY),
    ("Cover", ANY),
    ("Still", VIDEO_ONLY),
    ("Merge", AUDIO_ONLY),
    ("RecordingRemux", ANY),
    ("Pcm", ANY),
    ("Separate", AUDIO_ONLY),
    ("Align", AUDIO_ONLY),
    ("Melody", AUDIO_ONLY),
];

/// The staged file of an `Optimize`, verified and hashed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OptimizeMeta {
    /// Where the output is.
    pub staged_path: String,
    /// f64: no 64-bit integers on the wire.
    pub out_size: f64,
    pub out_sha256: String,
    /// Probe of the output.
    pub out_info: MediaInfo,
    /// What was really done: a `reencode` whose video was copied reports `remux`.
    pub level: OptimizeLevel,
    /// Why a planned re-encode copied the video (`unsupported_source`, `low_savings`, `too_slow`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_reason: Option<String>,
    /// A copied video left nothing to change: no output was staged (`stagedPath` is not a file).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nothing_to_do: bool,
    /// Video savings the samples predicted, in percent (negative: bigger).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_savings_pct: Option<f64>,
    /// Video savings of the encode, kept or dropped for `low_savings`, in percent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub savings_pct: Option<f64>,
    /// Lowest mean SSIM of the output's check windows, when they were measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssim: Option<f64>,
}

/// A source that read and decoded cleanly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct VerifyMeta {
    pub bytes: f64,
    pub duration_seconds: f64,
}

/// A job kind and the families of file it applies to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobFamilies {
    /// `JobKind` `type`.
    pub kind: String,
    pub families: Vec<MediaFamily>,
}

/// The `.m4b` a `Merge` wrote.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MergeMeta {
    /// The `output` of the request.
    pub path: String,
    /// f64: no 64-bit integers on the wire.
    pub bytes: f64,
    pub duration_seconds: f64,
    /// On the merged timeline, in listening order.
    pub chapters: Vec<Chapter>,
    /// The audio was encoded again to AAC; false when the parts' AAC was copied.
    pub reencoded: bool,
}

/// The PCM file a `Pcm` wrote.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PcmMeta {
    /// The `output` of the request.
    pub path: String,
    /// f64: no 64-bit integers on the wire.
    pub bytes: f64,
    pub rate: u32,
    pub channels: u32,
}

/// The stored cover of `GET /v1/covers/{mediaFileId}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CoverMeta {
    /// `image/jpeg` or `image/png`.
    pub mime: String,
    pub bytes: u32,
}

/// The stored frame of `GET /v1/stills/{mediaFileId}/{jobId}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct StillMeta {
    /// `image/jpeg`.
    pub mime: String,
    pub bytes: u32,
    /// The content position the capture started at.
    pub at_seconds: f64,
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum JobPriority {
    High,
    #[default]
    Normal,
    Low,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobRequest {
    pub kind: JobKind,
    pub media: MediaRef,
    /// Order among queued jobs; playback always comes first. Absent: `normal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<JobPriority>,
    /// Redo the work even when its output exists.
    #[serde(default)]
    pub force: bool,
}

/// `POST /v1/jobs/{id}/priority`: raises the job, never lowers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct JobPriorityRequest {
    pub priority: JobPriority,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobAccepted {
    /// The in-flight job of an identical request, else a new one.
    pub job_id: String,
}

/// Why a job or device does not progress; the first cause that applies, in declaration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    /// A live video session holds background work, GPU lanes included.
    Session,
    /// Restart mode: waiting out the cooldown after a hold.
    Cooldown,
    /// The device's hardware playback reads reached its `gpuPlaybackBeforePause`.
    GpuPlayback,
    /// Playback runs leave less than the run's weight in the CPU budget.
    CpuPlayback,
    /// Higher-ranked background work holds the CPU budget.
    Background,
    /// The lane's device runs its limit.
    DeviceLimit,
    /// The device is in failure cool-off; device state only.
    CoolOff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum BgJobState {
    Queued,
    Running,
    /// Running, every ffmpeg run it holds preempted by playback.
    Paused,
    Done,
    Failed,
    Cancelled,
}

impl BgJobState {
    pub fn ended(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    Cpu,
    Gpu,
}

/// What a job's runs use now; it can change during a job (a sprite falling back to software).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct JobDevice {
    pub kind: DeviceKind,
    /// The hardware backend of a `gpu` run, when the engine knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accel: Option<HwAccel>,
}

impl JobDevice {
    pub const CPU: Self = Self {
        kind: DeviceKind::Cpu,
        accel: None,
    };

    /// `accel` of `None` is the CPU.
    pub fn of(accel: HwAccel) -> Self {
        match accel {
            HwAccel::None => Self::CPU,
            a => Self {
                kind: DeviceKind::Gpu,
                accel: Some(a),
            },
        }
    }
}

/// `sprite.json`: tile `i` covers `[i * interval, (i + 1) * interval)` seconds of content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SpriteMeta {
    pub interval: u32,
    pub columns: u32,
    pub thumb_width: u32,
    pub thumb_height: u32,
    pub count: u32,
}

/// `PUT /v1/sprites/{mediaFileId}`: a sheet another engine made, at an absolute path on this host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SpriteImport {
    pub path: String,
    pub sprite: SpriteMeta,
}

/// What a finished job hands back, as data (files stay in the engine and are served by it).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type")]
pub enum JobResult {
    /// Served at `/api/stream/{mediaFileId}/thumbnails/sprite.{jpg,json}`.
    Sprite {
        sprite: SpriteMeta,
    },
    /// `schemaVersion` stamped; the decide input's `scan`.
    Scan {
        scan: SourceScan,
    },
    Fingerprint {
        fingerprint: Fingerprint,
    },
    /// Stream indices whose VTT is now cached, served at `/api/stream/{id}/subtitles/embedded/{idx}`.
    SubtitleExtract {
        streams: Vec<u32>,
    },
    SubtitleOcr {
        srt: String,
    },
    /// `language` is the one spoken (the request's, else detected).
    Transcribe {
        srt: String,
        language: String,
        #[serde(rename = "durationSeconds")]
        duration_seconds: f64,
    },
    SubtitleSync {
        subtitle: SubtitleText,
    },
    SubtitleToSrt {
        srt: String,
    },
    /// The file is read with `GET /v1/covers/{mediaFileId}`.
    Cover {
        cover: CoverMeta,
    },
    /// The file is read with `GET /v1/stills/{mediaFileId}/{jobId}`.
    Still {
        still: StillMeta,
    },
    /// The file is at the request's `output`.
    Merge {
        merge: MergeMeta,
    },
    /// The file is at the request's `output`.
    RecordingRemux {
        #[serde(rename = "recordingRemux")]
        recording_remux: RemuxMeta,
    },
    /// The file is at the request's `output`.
    Pcm {
        pcm: PcmMeta,
    },
    /// The stems are at the request's paths.
    Separate {
        separate: SeparateMeta,
    },
    Align {
        align: AlignMeta,
    },
    Melody {
        melody: MelodyMeta,
    },
    Optimize {
        optimize: Box<OptimizeMeta>,
    },
    /// A faulty file fails the job with class `damaged` or `corrupt`.
    Verify {
        verify: VerifyMeta,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobSnapshot {
    pub job_id: String,
    /// The request's `kind.type`.
    pub kind: String,
    pub media_file_id: u32,
    pub priority: JobPriority,
    pub state: BgJobState,
    /// 0 to 100.
    pub pct: f64,
    pub created_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<JobResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The device of the run now; absent until a run starts and for work with no device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<JobDevice>,
    /// Present exactly when `state` is `paused`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<PauseReason>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn device_names_the_backend_only_for_a_gpu() {
        assert_eq!(JobDevice::of(HwAccel::None), JobDevice::CPU);
        assert_eq!(
            serde_json::to_value(JobDevice::of(HwAccel::Vaapi)).unwrap(),
            json!({ "kind": "gpu", "accel": "vaapi" })
        );
        assert_eq!(
            serde_json::to_value(JobDevice::CPU).unwrap(),
            json!({ "kind": "cpu" })
        );
    }

    #[test]
    fn request_reads_with_defaults_and_unknown_fields() {
        let r: JobRequest = serde_json::from_value(json!({
            "kind": { "type": "Sprite", "info": { "video": [], "audio": [], "subtitles": [] } },
            "media": { "mediaFileId": 7, "path": "/m.mkv" }, "future": 1
        }))
        .unwrap();
        assert_eq!(
            (r.priority, r.force, r.kind.name()),
            (None, false, "Sprite")
        );
        assert!(JobPriority::High < JobPriority::Normal && JobPriority::Normal < JobPriority::Low);
    }

    #[test]
    fn the_families_table_matches_every_kind() {
        let info = || json!({ "video": [], "audio": [], "subtitles": [] });
        let kinds = [
            json!({ "type": "Sprite", "info": info() }),
            json!({ "type": "Scan", "info": info() }),
            json!({ "type": "Fingerprint", "window": { "type": "head" } }),
            json!({ "type": "SubtitleExtract", "info": info() }),
            json!({ "type": "SubtitleOcr", "info": info(), "streamIndex": 0 }),
            json!({ "type": "Transcribe", "info": info(), "audioIndex": 1 }),
            json!({ "type": "SubtitleSync", "info": info(), "subtitle": { "format": "srt",
                "text": "" }, "reference": { "type": "auto" } }),
            json!({ "type": "SubtitleToSrt", "info": info(), "source": { "type": "stream",
                "index": 0 } }),
            json!({ "type": "Cover", "info": info() }),
            json!({ "type": "Still", "info": info(), "atSeconds": 5.0 }),
            json!({ "type": "Merge", "parts": [], "output": "/a.m4b" }),
            json!({ "type": "RecordingRemux", "parts": [], "output": "/a.mkv" }),
            json!({ "type": "Pcm", "output": "/a.pcm" }),
            json!({ "type": "Separate", "info": info(), "vocals": "/v.opus",
                "modelVersion": "2", "inputToken": "t" }),
            json!({ "type": "Align", "lines": [] }),
            json!({ "type": "Melody", "spans": [] }),
        ];
        assert_eq!(kinds.len(), JOB_FAMILIES.len());
        for k in kinds {
            let kind: JobKind = serde_json::from_value(k.clone()).unwrap();
            assert_eq!(serde_json::to_value(&kind).unwrap()["type"], k["type"]);
            let row = JOB_FAMILIES.iter().find(|(n, _)| *n == kind.name());
            assert_eq!(row.map(|r| r.1), Some(kind.families()), "{}", kind.name());
        }
    }

    #[test]
    fn a_future_family_reads_as_unknown() {
        let f: JobFamilies =
            serde_json::from_value(json!({ "kind": "Lyrics", "families": ["text", "audio"] }))
                .unwrap();
        assert_eq!(f.families, [MediaFamily::Unknown, MediaFamily::Audio]);
    }

    #[test]
    fn a_separate_job_still_reads_the_removed_input_token_and_ignores_it() {
        let j: JobKind = serde_json::from_value(json!({
            "type": "Separate", "info": { "video": [], "audio": [], "subtitles": [] },
            "vocals": "/o/v.opus", "inputToken": "secret"
        }))
        .unwrap();
        assert!(matches!(
            j,
            JobKind::Separate {
                vocals: Some(_),
                ..
            }
        ));
        assert!(!serde_json::to_string(&j).unwrap().contains("secret"));
    }
}
