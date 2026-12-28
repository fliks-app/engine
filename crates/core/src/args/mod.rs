//! ffmpeg argv, pure: layer 1 `encode`, layer 2 `output`. Spec: `docs/spec/args.md`.
mod archive;
mod encode;
mod encoders;
mod filters;
mod output;

pub use archive::{
    ArchiveAudio, ArchiveAudioEnc, ArchiveFile, ArchivePipe, ArchiveTrack, PIPE_OFFSET_SECONDS,
};
pub(crate) use encode::{AudioEnc, ReportNeeds, audio_stream_args, stage_report};
pub use encode::{Encoded, encode, live_gpu_decode, live_h264_encoder, video_map};
pub use encoders::encoder_args;
pub use output::{LIVE_USER_AGENT, file, http_header_args, iframe, live, record, remux, vod};

use crate::api::{
    AudioPlan, CodecVariant, CropInfo, HdrMetadata, HwAccel, OptimizeQuality, TonemapAlgo,
    TonemapCurve,
};
use crate::decide::tonemap::TonemapPath;
use crate::hw::decoders::Surface;
use serde::Deserialize;

/// A ladder rung as the host's `TranscodeProfile`: bitrates are ffmpeg rates (`8M`, `192k`, bps).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub name: String,
    pub max_width: u32,
    pub max_height: u32,
    pub video_bitrate: String,
    pub audio_bitrate: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BurnInKind {
    Text,
    Image,
}

/// Archival rate control: quality-targeted, closed GOP, no live constraint (spec `args.md`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveRate {
    pub quality: OptimizeQuality,
    /// Bound SVT-AV1 `lp` to the encode threads: `-threads` alone leaves it on every core. Off for
    /// the existing archive vectors.
    #[serde(default)]
    pub cap_pools: bool,
}

/// `filter` is the libass `-vf` step (`subtitles='...'`) of a text track; images overlay `streamIndex`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BurnIn {
    pub filter: Option<String>,
    #[serde(default)]
    pub stream_index: Option<u32>,
    /// External image subtitle file, a second input.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(rename = "type")]
    pub kind: BurnInKind,
}

/// One source audio track (`MediaInfo.audio[]`) as the argv maps it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AudioStream {
    pub language: Option<String>,
    pub stream_index: Option<u32>,
    /// Its sound stops a little before the film: see `ends_in_tail`.
    #[serde(default)]
    pub short_tail: bool,
}

/// One transcode run: the host's `BuildFfmpegArgsOptions`, field for field.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodArgs {
    pub input_path: String,
    pub profile: Profile,
    pub output_dir: String,
    pub hw_accel: HwAccel,
    #[serde(default)]
    pub start_segment: u32,
    #[serde(default)]
    pub tonemap: bool,
    #[serde(default)]
    pub burn_in: Option<BurnIn>,
    #[serde(default)]
    pub audio_stream_index: Option<u32>,
    #[serde(default)]
    pub crop: Option<CropInfo>,
    /// The metadata turns the picture, which ffmpeg only does to software frames.
    #[serde(default)]
    pub turned: bool,
    /// How it turns it, when known: the card that decodes may then do it.
    #[serde(default)]
    pub turn: Option<crate::hw::Turn>,
    #[serde(default)]
    pub video_only: bool,
    #[serde(default)]
    pub audio_streams: Option<Vec<AudioStream>>,
    #[serde(default)]
    pub video_variant: Option<CodecVariant>,
    #[serde(default)]
    pub source_video_codec: Option<String>,
    #[serde(default)]
    pub source_bit_depth: Option<u32>,
    #[serde(default)]
    pub source_pixel_format: Option<String>,
    /// Interlaced source: deinterlaced on the CPU before scaling.
    #[serde(default)]
    pub source_interlaced: bool,
    #[serde(default)]
    pub source_width: Option<u32>,
    #[serde(default)]
    pub source_height: Option<u32>,
    #[serde(default)]
    pub source_video_bitrate_bps: Option<f64>,
    #[serde(default)]
    pub source_hdr_metadata: Option<HdrMetadata>,
    #[serde(default)]
    pub source_dv_profile: Option<u32>,
    #[serde(default)]
    pub source_dv_bl_signal_compat_id: Option<u32>,
    #[serde(default)]
    pub audio_plan: Option<AudioPlan>,
    #[serde(default)]
    pub audio_track_plans: Option<Vec<AudioPlan>>,
    #[serde(default)]
    pub source_start_pts: Option<f64>,
    #[serde(default)]
    pub source_format_start: Option<f64>,
    #[serde(default)]
    pub seek_keyframe_dts: Option<f64>,
    #[serde(default)]
    pub source_clock_break_seconds: Option<f64>,
    #[serde(default)]
    pub source_end_seconds: Option<f64>,
    #[serde(default)]
    pub video_stream_index: Option<u32>,
    #[serde(default)]
    pub encoder_preset: Option<String>,
    #[serde(default)]
    pub tonemap_algo: Option<TonemapAlgo>,
    #[serde(default)]
    pub tonemap_curve: Option<TonemapCurve>,
    #[serde(default)]
    pub source_fps: Option<f64>,
    #[serde(default)]
    pub source_color_space: Option<String>,
    #[serde(default)]
    pub source_color_primaries: Option<String>,
    #[serde(default)]
    pub source_color_transfer: Option<String>,
    #[serde(default)]
    pub source_color_range: Option<String>,
    #[serde(default)]
    pub segment_duration: Option<f64>,
    #[serde(default)]
    pub trusted_stream_info: bool,
    #[serde(default)]
    pub early: bool,
    #[serde(default)]
    pub use_ts: bool,
    /// Absent: 4. The engine passes the CPU quota; ffmpeg otherwise counts host cores.
    #[serde(default = "default_encode_threads")]
    pub encode_threads: u32,
    /// Archival encode: 5 s GOP, quality rate control, original timestamps.
    #[serde(default)]
    pub archive: Option<ArchiveRate>,
}

fn default_encode_threads() -> u32 {
    4
}

/// Where a remux run starts (the session layer's `remuxRunStart`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemuxRun {
    pub audio_start_seconds: f64,
    pub seek_seconds: Option<f64>,
    pub start_number: u32,
}

/// One copy-video run: the host's `BuildRemuxArgsOptions`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemuxArgs {
    pub input_path: String,
    pub output_dir: String,
    pub run: RemuxRun,
    #[serde(default)]
    pub trusted_stream_info: bool,
    #[serde(default)]
    pub audio_stream_index: Option<u32>,
    #[serde(default)]
    pub source_video_codec: Option<String>,
    #[serde(default)]
    pub audio_streams: Option<Vec<AudioStream>>,
    /// Only its presence is read: ffmpeg then cuts on every keyframe.
    #[serde(default)]
    pub grid: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    pub segment_duration: Option<f64>,
    #[serde(default)]
    pub video_stream_index: Option<u32>,
    #[serde(default)]
    pub source_end_seconds: Option<f64>,
    #[serde(default)]
    pub source_clock_break_seconds: Option<f64>,
    #[serde(default)]
    pub audio_plan: Option<AudioPlan>,
    #[serde(default)]
    pub audio_track_plans: Option<Vec<AudioPlan>>,
    #[serde(default)]
    pub video_only: bool,
    #[serde(default)]
    pub dolby_vision: bool,
    #[serde(default)]
    pub source_dv_profile: Option<u32>,
    #[serde(default)]
    pub source_dv_bl_signal_compat_id: Option<u32>,
    #[serde(default)]
    pub hdr10_plus: bool,
    /// MPEG-TS GOP files instead of fMP4 ones (single audio only).
    #[serde(default)]
    pub use_ts: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LiveMode {
    Remux,
    Transcode,
}

/// One run of a live recording (`record`).
#[derive(Debug, Clone)]
pub struct RecordArgs {
    pub input_url: String,
    pub audio_url: Option<String>,
    /// The input is an HLS playlist.
    pub hls: bool,
    pub cookies: Option<String>,
    pub vet_proxy: Option<String>,
    pub loopback: bool,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    pub extra_headers: Vec<(String, String)>,
    pub probe_seconds: Option<f64>,
    /// Leave out an audio track without parameters instead of failing on it.
    pub usable_audio: bool,
    pub output: String,
}

/// One live channel run: the host's `LiveFfmpegArgsOptions`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveArgs {
    /// Tallest picture a transcode outputs.
    #[serde(default)]
    pub max_height: Option<u32>,
    pub input_url: String,
    /// A demuxed audio rendition of the HLS variant `input_url` names, read as a second input.
    #[serde(default)]
    pub audio_url: Option<String>,
    /// What the HLS playlist's answer set, for every request of the run (`live::cookie_args`).
    #[serde(default)]
    pub cookies: Option<String>,
    /// The vetting proxy every request of a vetted input goes through.
    #[serde(default)]
    pub vet_proxy: Option<String>,
    /// `input_url` is the engine's loopback feed, which reconnects and times out by itself.
    #[serde(default)]
    pub loopback: bool,
    pub output_dir: String,
    pub segment_seconds: f64,
    pub window_minutes: f64,
    pub mode: LiveMode,
    pub use_ts: bool,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    /// More request headers, after `Referer` in `-headers`. [new]
    #[serde(default)]
    pub extra_headers: Vec<(String, String)>,
    pub hw_accel: HwAccel,
    #[serde(default)]
    pub video_bitrate_bps: Option<f64>,
    #[serde(default)]
    pub audio_codec: Option<String>,
    /// The upstream's probed container (ffprobe `format_name`); `None` when unknown.
    #[serde(default)]
    pub container: Option<String>,
    #[serde(default)]
    pub append: bool,
    /// The ordinal of this run in its session: names its fMP4 init (`live::init_name`).
    #[serde(default)]
    pub run: u32,
    /// What the session's earlier runs listed (`live::Timeline`): this run continues it. [new]
    #[serde(default)]
    pub timeline: crate::live::Timeline,
    #[serde(default)]
    pub probe_seconds: Option<f64>,
    /// The source's `field_order`: interlaced, progressive, or `None` when unknown.
    #[serde(default)]
    pub interlaced: Option<bool>,
    /// The source's probed video codec (ffprobe name); `None` when the probe could not tell.
    #[serde(default)]
    pub video_codec: Option<String>,
    /// A radio (`live::audio_only`): only its audio is mapped.
    #[serde(default)]
    pub audio_only: bool,
    /// The source's probed video bit depth; `None` when unknown, taken for 8.
    #[serde(default)]
    pub video_bit_depth: Option<u32>,
    /// Decode on the CPU even where the GPU could: a GPU decode of this channel failed.
    #[serde(default)]
    pub cpu_decode: bool,
    /// Absent: 4. The engine passes the CPU quota; ffmpeg otherwise counts host cores.
    #[serde(default = "default_encode_threads")]
    pub encode_threads: u32,
}

/// One trick-play keyframe.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IframeArgs {
    pub input_path: String,
    pub seek_seconds: f64,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub crop: Option<CropInfo>,
    #[serde(default)]
    pub timeline_offset_seconds: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileFormat {
    Mp4,
    Mkv,
}

/// A whole-file conversion: layer 1 of a VOD request written to one file.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileArgs {
    pub encode: VodArgs,
    pub path: String,
    pub format: FileFormat,
    /// Every audio track instead of the picked one.
    #[serde(default)]
    pub all_audio: bool,
    /// Archival output: explicit stream mapping instead of the VOD one.
    #[serde(default)]
    pub archive: Option<ArchiveFile>,
}

/// Output frame and rate of one encode. [ts:backend/src/modules/streaming/transcoding/codec/types.ts:49-59]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub width: f64,
    pub height: f64,
    pub video_bitrate_bps: f64,
    pub gop_size: f64,
    pub frame_rate: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QsvTuning {
    pub extra: Vec<String>,
    pub rc_init_occupancy: f64,
    pub bufsize: f64,
}

/// `-vf` pieces each encoder splices into its own chain; each is empty or ready to concatenate.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Filters {
    pub crop_str: String,
    pub cpu_crop_prefix: String,
    pub hw_crop_prefix: String,
    pub burn_in_filter: String,
    pub tonemap_vaapi: String,
    pub tonemap_vulkan: String,
    pub tonemap_opencl: String,
    pub tonemap_cuda: String,
    pub tonemap_cpu: String,
    /// The GPU deinterlacer's own filter, trailing comma, for a chain that stays on that surface.
    #[serde(default)]
    pub deint_gpu: String,
    /// `vpp_qsv` options that deinterlace (trailing colon).
    #[serde(default)]
    pub qsv_deint: String,
    /// The frames are deinterlaced on the CPU (already in `cpu_crop_prefix`).
    #[serde(default)]
    pub cpu_deinterlace: bool,
}

/// Per-spawn inputs of an encoder descriptor. [ts:backend/src/modules/streaming/transcoding/codec/types.ts:62-137]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncoderInput {
    /// CUDA ordinal of the NVENC card (`-gpu`); `None` leaves the encoder's default.
    #[serde(default)]
    pub cuda_index: Option<u32>,
    pub variant: CodecVariant,
    pub target: Target,
    pub preset: String,
    pub nvenc_preset: String,
    pub early: bool,
    pub force_keyframes_expr: String,
    pub qsv: QsvTuning,
    pub libx264_bufsize_mb: String,
    pub filters: Filters,
    pub tonemap: bool,
    pub tonemap_path: TonemapPath,
    #[serde(default)]
    pub tonemap_curve: Option<TonemapCurve>,
    pub dv_apply_rpu: bool,
    pub has_burn_in: bool,
    /// A bitmap subtitle is overlaid after this chain.
    #[serde(default)]
    pub has_image_burn_in: bool,
    pub has_crop: bool,
    pub input_surface: Surface,
    #[serde(default)]
    pub qsv_native: Option<bool>,
    #[serde(default)]
    pub hdr_metadata: Option<HdrMetadata>,
    #[serde(default = "default_encode_threads")]
    pub threads: u32,
    #[serde(default)]
    pub archive: Option<ArchiveRate>,
}
