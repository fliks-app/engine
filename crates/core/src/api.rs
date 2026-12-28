//! Wire types: one serde struct is the JSON format, the persisted blob and the OpenAPI schema.
//! Readers ignore unknown fields; no 64-bit integers in JSON.
use crate::hw::Turn;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::ToSchema;

mod decide;
mod fingerprint;
mod intro;
mod jobs;
mod karaoke;
mod lifetime;
mod live;
mod probe;
mod runtime;
mod worker;
pub use decide::*;
pub use fingerprint::*;
pub use intro::*;
pub use jobs::*;
pub use karaoke::*;
pub use lifetime::*;
pub use live::*;
pub use probe::*;
pub use runtime::*;
pub use worker::*;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MEDIA_INFO_SCHEMA_VERSION: u32 = 13;
pub const SOURCE_SCAN_SCHEMA_VERSION: u32 = 1;

/// Distinguishes an absent key (None) from an explicit `null` (Some(None)).
mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<f64>>, D::Error> {
        Option::<f64>::deserialize(d).map(Some)
    }

    pub fn serialize<S: Serializer>(v: &Option<Option<f64>>, s: S) -> Result<S::Ok, S::Error> {
        v.serialize(s)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    pub engine_version: String,
    pub protocol_version: u32,
    pub features: Vec<String>,
    pub instance_id: String,
    /// Job kinds and the families of file they apply to; a host queues only matching work.
    #[serde(default)]
    pub job_families: Vec<JobFamilies>,
}

/// What a GPU is, as its vendor and `boot_vga` tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum GpuKind {
    Igpu,
    Dgpu,
    Nvidia,
    Amd,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Gpu {
    pub render_node: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<GpuKind>,
}

/// One hardware device the engine encodes on (`gpu0`, `gpu1`, ...), probed on its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GpuDevice {
    pub id: String,
    pub render_node: String,
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<GpuKind>,
    /// `vaapi` | `nvenc` | `qsv` | `amf` | `mf` | `videotoolbox`
    pub hw_accel: String,
    pub encoders: Vec<String>,
    pub decoders: Vec<String>,
    pub tonemap_algos: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    /// `vaapi` | `nvenc` | `qsv` | `amf` | `mf` | `videotoolbox` | `none`
    pub hw_accel: String,
    pub encoders: Vec<String>,
    pub decoders: Vec<String>,
    pub tonemap_algos: Vec<String>,
    pub gpus: Vec<Gpu>,
    pub default_gpu: Option<String>,
    /// Hardware devices, each probed on its own; the fields above describe `devices[0]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<GpuDevice>,
    pub platform: String,
    /// `signal` | `stdin` | `none`
    pub pause_capability: String,
}

/// `GET /v1/capabilities`: the summary plus the exact host state the decision reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitiesResponse {
    #[serde(flatten)]
    pub capabilities: Capabilities,
    pub host_caps: HostCaps,
    /// The ffmpeg budget `streaming.ffmpegSlots` falls back to when unset: this machine's cores - 1, less when its memory is short.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffmpeg_slots_auto: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum QsvPreset {
    Veryfast,
    Faster,
    Fast,
    Medium,
    Slow,
    Slower,
    Veryslow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TonemapAlgo {
    Auto,
    Opencl,
    Vaapi,
    Qsv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TonemapCurve {
    Hable,
    Mobius,
    Reinhard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum AutoQualityMode {
    Directplay,
    Abr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SubtitlePrewarm {
    Off,
    Playback,
    Import,
}

/// How the sprite job extracts its frames: `auto` keeps keyframes alone when three samples of the
/// file show at least one per tile interval, else decodes every frame, or seeks each tile when
/// that decodes less (GOPs shorter than the interval on average). `keyframes` skips the samples,
/// except for HEVC: with keyframes 128 frames apart or more, or an unknown frame rate, its
/// keyframes alone come out of order, and it goes the `auto` way in both modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SpriteDecode {
    #[default]
    Auto,
    /// Keyframes only: fastest; a tile repeats when keyframes sit further apart than the interval.
    Keyframes,
    /// Every frame in one pass: each tile is the frame on screen at its mark.
    Full,
}

/// The `streaming_*` settings, already resolved by the host. Defaults match the host's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct StreamingConfig {
    pub segment_duration: f64,
    pub qsv_preset: QsvPreset,
    pub tonemap_algo: TonemapAlgo,
    pub tonemap_curve: TonemapCurve,
    /// Absent: the engine default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_max_bytes: Option<f64>,
    /// Absent: the engine default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_ttl_ms: Option<f64>,
    /// Absent: derived from cgroup/CPU budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ffmpeg_slots: Option<u32>,
    /// A job that writes files fails below this much free disk under the cache root; absent: 1 GiB, 0
    /// disables.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_min_free_bytes: Option<f64>,
    pub auto_quality_mode: AutoQualityMode,
    pub auto_crop_enabled: bool,
    /// Tallest output a video conversion may produce; 0 turns conversion off; absent: no limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_conversion_max_height: Option<u32>,
    /// `auto` or a `/dev/dri/renderD*` path.
    pub gpu_render_node: String,
    pub subtitle_prewarm: SubtitlePrewarm,
    pub throttle_enabled: bool,
    pub throttle_threshold_seconds: f64,
    /// Absent: `auto`.
    pub sprite_decode: SpriteDecode,
    /// The OpenCL device (`platform.device`) ffmpeg's tone mapping and probes use; absent: its default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opencl_device: Option<String>,
    /// Threads of an ONNX model run; absent: half the cores within 2 and 8.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ort_threads: Option<u32>,
    /// An optimization yields to playback by being killed and requeued, never suspended (a GPU
    /// short of memory).
    pub optimize_pause_restart: bool,
}

impl Default for StreamingConfig {
    fn default() -> Self {
        Self {
            segment_duration: 3.0,
            qsv_preset: QsvPreset::Faster,
            tonemap_algo: TonemapAlgo::Auto,
            tonemap_curve: TonemapCurve::Mobius,
            cache_max_bytes: None,
            cache_ttl_ms: None,
            ffmpeg_slots: None,
            job_min_free_bytes: None,
            auto_quality_mode: AutoQualityMode::Directplay,
            auto_crop_enabled: true,
            video_conversion_max_height: None,
            gpu_render_node: "auto".into(),
            subtitle_prewarm: SubtitlePrewarm::Playback,
            throttle_enabled: true,
            throttle_threshold_seconds: 90.0,
            sprite_decode: SpriteDecode::Auto,
            opencl_device: None,
            ort_threads: None,
            optimize_pause_restart: false,
        }
    }
}

/// One prefix of a host media path rewritten to the path this engine opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PathMapping {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct EngineConfig {
    pub revision: u32,
    /// Resolver callback base URL of the host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_token: Option<String>,
    pub streaming: StreamingConfig,
    #[serde(default)]
    pub lifetime: LifetimeConfig,
    #[serde(default)]
    pub livetv: LiveTvConfig,
    /// Absent: the host path is the path this engine opens.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_mappings: Vec<PathMapping>,
    /// The host serves the worker protocol (`PROTOCOL.md`): this engine pulls optimize and verify
    /// jobs from it. Absent or false: it never calls `/engine/workers/*`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worker: bool,
    /// The host reads `Log` events: the engine sends its `warn` and `error` log lines on `/v1/events`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub log_events: bool,
    /// Bytes per second all downloads (pinned sessions and raw `download=1`) share. Absent or 0:
    /// no global cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downloads_total_rate_bps: Option<u64>,
    /// Remote engines that run playback sessions for this one (`docs/spec/nodes.md`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nodes: Option<NodesConfig>,
}

/// Where a playback session may run (`docs/spec/nodes.md` P5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum NodePolicy {
    #[default]
    Local,
    Spill,
    Prefer,
    Only,
}

/// How a node reads the media: the same paths (mapped), or over the front's data plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PathAccess {
    Shared,
    None,
}

/// Host-local fields of a node, admin-set per token; absent: the node's engine defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct NodeSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ffmpeg_slots: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_render_node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opencl_device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ort_threads: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_max_bytes: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_ttl_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub optimize_pause_restart: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_min_free_bytes: Option<f64>,
}

/// One playback node the front may place sessions on.
#[derive(Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeMember {
    /// `t<tokenId>`.
    pub id: String,
    pub name: String,
    /// The URL the front dials (the node's listener).
    pub url: String,
    /// The node token: authenticates the front to the node. Redacted in `Debug`.
    pub token: String,
    pub path_access: PathAccess,
    #[serde(default)]
    pub path_mappings: Vec<PathMapping>,
    /// Admission caps counted by the front; absent: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sessions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_transcodes: Option<u32>,
    #[serde(default)]
    pub settings: NodeSettings,
}

impl std::fmt::Debug for NodeMember {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeMember")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("url", &self.url)
            .field("token", &"<redacted>")
            .field("path_access", &self.path_access)
            .field("path_mappings", &self.path_mappings)
            .field("max_sessions", &self.max_sessions)
            .field("max_transcodes", &self.max_transcodes)
            .field("settings", &self.settings)
            .finish()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct NodesConfig {
    pub policy: NodePolicy,
    /// Public URL of the front's data plane, for `none` nodes reading the media.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    pub members: Vec<NodeMember>,
}

/// State of a node as the front sees it (`GET /v1/nodes`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum NodeState {
    Connecting,
    Up,
    Updating,
    Down,
    Unauthorized,
    Incompatible,
    Misconfigured,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum NodeUpdateState {
    Downloading,
    Off,
    Failed,
    Unavailable,
}

/// Self-update progress of a node (`docs/spec/nodes.md` P18).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeUpdate {
    pub target: String,
    pub state: NodeUpdateState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A GPU of a node, as the node reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeDeviceLoad {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<GpuKind>,
    pub hw_accel: HwAccel,
    pub host_caps: HostCaps,
    pub playback_reads: u32,
    /// Optimizations running on this device, paused ones excluded.
    #[serde(default)]
    pub optimize_runs: u32,
    pub saturated: bool,
    pub usable: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeCpuLoad {
    pub host_caps: HostCaps,
    pub playback_runs: u32,
    pub ffmpeg_slots: u32,
    /// Slots in use: software playback plus the weight of the background runs not paused.
    #[serde(default)]
    pub slots_used: u32,
    pub saturated: bool,
}

/// `GET /v1/node` (any engine): identity, update state and playback load. No session count:
/// the front's counts are the only ones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeLoad {
    pub instance_id: String,
    pub engine_version: String,
    pub protocol_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<NodeUpdate>,
    pub devices: Vec<NodeDeviceLoad>,
    pub cpu: NodeCpuLoad,
    pub cache_used_bytes: f64,
    /// Response body bytes the data plane has sent since the engine started. Absent: an engine
    /// that predates the counter; `0` is a real zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_bytes: Option<f64>,
    /// `ffmpeg -version` of the engine's ffmpeg; absent when the probe failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffmpeg_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeDeviceStatus {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<GpuKind>,
    pub hw_accel: HwAccel,
    pub encoders: Vec<String>,
    pub playback_reads: u32,
    pub saturated: bool,
    pub usable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeCpuStatus {
    pub playback_runs: u32,
    pub ffmpeg_slots: u32,
    pub saturated: bool,
}

/// One entry of `GET /v1/nodes` (front only). `sessions` and `transcodes` are the front's counts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeStatus {
    pub id: String,
    pub name: String,
    pub url: String,
    pub state: NodeState,
    /// `version_mismatch`, an update reason, or the last connection error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Unix epoch (UTC) in milliseconds of the last successful contact, like `lastBeatMs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_contact_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<NodeUpdate>,
    pub sessions: u32,
    pub transcodes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sessions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_transcodes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_used_bytes: Option<f64>,
    pub devices: Vec<NodeDeviceStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<NodeCpuStatus>,
}

/// Longest `from` that ends on a path boundary. `/mnt/a` does not rewrite `/mnt/ab`.
/// A Windows `from` (`X:` or leading `\`) reads `/` and `\` alike and the tail takes this host's
/// separator; a Unix `from` matches byte for byte and keeps the tail verbatim.
pub fn apply_path_mappings(mappings: &[PathMapping], path: &str) -> String {
    let fold = |s: &str| s.replace('\\', "/");
    let folded = fold(path);
    let best = mappings
        .iter()
        .filter_map(|m| {
            let from = m.from.trim_end_matches(['/', '\\']);
            let to = m.to.trim_end_matches(['/', '\\']);
            if from.is_empty() || to.is_empty() {
                return None;
            }
            let b = from.as_bytes();
            let windows =
                b[0] == b'\\' || (b.len() > 1 && b[0].is_ascii_alphabetic() && b[1] == b':');
            let (rest, host) = if windows {
                let rest = folded.strip_prefix(&fold(from))?;
                (rest, rest.replace('/', std::path::MAIN_SEPARATOR_STR))
            } else {
                let rest = path.strip_prefix(from)?;
                (rest, rest.to_string())
            };
            if !(rest.is_empty() || rest.starts_with('/')) {
                return None;
            }
            Some((from.len(), to, host))
        })
        .max_by_key(|(n, _, _)| *n);
    match best {
        Some((_, to, rest)) => format!("{to}{rest}"),
        None => path.to_string(),
    }
}

// MediaInfo mirrors `MediaFileInfo` (ffprobe.service.ts). JSON integers stay u32/i32 so the
// persisted jsonb round-trips; seconds are f64.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum HdrFormat {
    #[serde(rename = "HDR10")]
    Hdr10,
    #[serde(rename = "HLG")]
    Hlg,
}

/// Enhancement layer of a profile 7 stream: minimal (no residual) or full.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum DvElType {
    Mel,
    Fel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct CropInfo {
    pub width: u32,
    pub height: u32,
    pub x: u32,
    pub y: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HdrMetadata {
    pub mastering_display: String,
    pub max_cll: u32,
    pub max_fall: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct VideoStreamInfo {
    pub stream_index: u32,
    pub codec: String,
    /// The container's sample entry (`avc1`, `hev1`, `dvh1`...), absent when the container has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Degrees the metadata turns the picture by, 0 for none. Absent in info probed before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation: Option<i32>,
    /// Whether the metadata also mirrors the picture; absent on an upright file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirrored: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_aspect_ratio: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pixel_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_rate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reorder_frames: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_frame_rate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_frame_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_space: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_transfer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_primaries: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_range: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdr_format: Option<HdrFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dv_profile: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dv_bl_signal_compat_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dv_level: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dv_rpu_present: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dv_bl_present: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dv_el_present: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dv_el_type: Option<DvElType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdr_metadata: Option<HdrMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdr10_plus: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crop: Option<CropInfo>,
    /// Set when `cropdetect` ran: its samples all gave the same frame. A moving box is not a crop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crop_stable: Option<bool>,
    /// Matroska only: `true` when `BPS`, `DURATION`, `NUMBER_OF_FRAMES` and `NUMBER_OF_BYTES` are all
    /// present and consistent, `false` when missing or stale. Absent in other containers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_statistics_tags: Option<bool>,
    /// ffprobe `field_order` (`tt`, `bb`, `tb`, `bt`), set only when the stream is interlaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_order: Option<String>,
}

impl VideoStreamInfo {
    /// `None`: the info does not say.
    pub fn turned(&self) -> Option<bool> {
        self.rotation
            .map(|r| r % 360 != 0 || self.mirrored == Some(true))
    }

    pub fn turn(&self) -> Option<Turn> {
        Turn::of(self.rotation?, self.mirrored?)
    }

    /// Saved without a rotation, or turned by one whose handedness nobody noted.
    pub fn needs_rotation(&self) -> bool {
        self.rotation
            .is_none_or(|r| r % 360 != 0 && self.mirrored.is_none())
    }

    /// `degrees` read from the file: info saved without any was scanned unturned.
    pub fn learn_rotation(&mut self, (degrees, mirrored): (i32, bool)) {
        let scanned_unturned = self.rotation.is_none();
        self.rotation = Some(degrees);
        self.mirrored = (mirrored || degrees % 360 != 0).then_some(mirrored);
        if scanned_unturned && self.turned() == Some(true) {
            (self.crop, self.crop_stable) = (None, None);
        }
    }

    pub fn drop_outside_crop(&mut self) {
        let (width, height) = (self.width, self.height);
        self.crop = self.crop.take().filter(|c| c.fits(width, height));
    }
}

impl CropInfo {
    /// Whether the box lies inside a `width` x `height` picture; an unknown side passes.
    pub fn fits(&self, width: Option<u32>, height: Option<u32>) -> bool {
        let inside =
            |full: Option<u32>, at: u32, len: u32| full.is_none_or(|f| at.saturating_add(len) <= f);
        inside(width, self.x, self.width) && inside(height, self.y, self.height)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AudioStreamInfo {
    pub stream_index: u32,
    pub codec: String,
    pub language: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_layout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commentary: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_description: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hearing_impaired: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dub: Option<bool>,
    /// Music and effects only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clean_effects: Option<bool>,
    /// The `karaoke` or `lyrics` disposition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub karaoke: Option<bool>,
    /// See `VideoStreamInfo::has_statistics_tags`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_statistics_tags: Option<bool>,
    /// `language` was deduced from the title: the file's tag is absent or `und`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language_from_title: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleStreamInfo {
    pub stream_index: u32,
    pub codec: String,
    pub language: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub forced: bool,
    pub hearing_impaired: bool,
    /// The default disposition; absent on blobs probed before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
    /// `forced` is true from the title only: the disposition is not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forced_from_title: Option<bool>,
    /// `hearingImpaired` is true from the title only: neither disposition is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hearing_impaired_from_title: Option<bool>,
    /// Bitmap subtitles (PGS, VOBSUB, DVB) need burn-in.
    pub is_image_based: bool,
    /// Where the track ends (Matroska `DURATION` tag, else its own duration), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commentary: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descriptions: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lyrics: Option<bool>,
    /// See `VideoStreamInfo::has_statistics_tags`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_statistics_tags: Option<bool>,
    /// See `AudioStreamInfo::language_from_title`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language_from_title: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Chapter {
    pub start_seconds: f64,
    pub end_seconds: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// An embedded picture (`attached_pic`): not a video stream, never played.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CoverArt {
    pub stream_index: u32,
    pub codec: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

/// The descriptive tags of an audio file, normalised across ID3, MP4 and Vorbis comments.
/// A credited performer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Performer {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument: Option<String>,
}

/// Absent keys stay absent; text is trimmed and never empty.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MediaTags {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub narrator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// As tagged, e.g. `fra` or `fr`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<String>,
    /// Text, a part can be `1.5`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_part: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isbn: Option<String>,
    /// First four-digit run of the date tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_total: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_total: Option<u32>,
    /// One entry per credited artist.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artists: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub album_artists: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub genres: Vec<String>,
    /// Vorbis `MUSICBRAINZ_TRACKID` is the recording; the release track is `musicbrainz_track_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub musicbrainz_recording_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub musicbrainz_track_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub musicbrainz_release_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub musicbrainz_release_group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub musicbrainz_work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub musicbrainz_artist_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub musicbrainz_album_artist_ids: Vec<String>,
    /// Classical work title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
    /// Movement name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub movement: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub movement_number: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub movement_total: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conductor: Option<String>,
    /// Credited performers, with the instrument when the tag names one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub performers: Vec<Performer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// As tagged, `2021`, `2021-03` or `2021-03-04`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compilation: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barcode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// dB against the -18 LUFS reference; Opus `R128_*` is converted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_gain_track_gain: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_gain_track_peak: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_gain_album_gain: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_gain_album_peak: Option<f64>,
    /// Raw unsynchronised lyrics (USLT, Vorbis `LYRICS`/`UNSYNCEDLYRICS`, MP4 `©lyr`), opaque.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lyrics: Option<String>,
    /// ID3 SYLT in millisecond units as LRC lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_lyrics: Option<String>,
}

/// What a file is, from its streams. Video-only work (sprites, keyframe scan, subtitles) never
/// applies to an audio file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum MediaFamily {
    Video,
    Audio,
    /// A family a newer engine added; never produced by this one.
    #[serde(other)]
    Unknown,
}

impl MediaFamily {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MediaInfo {
    pub video: Vec<VideoStreamInfo>,
    pub audio: Vec<AudioStreamInfo>,
    pub subtitles: Vec<SubtitleStreamInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format_bit_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format_start_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format_name: Option<String>,
    /// The container's `title` tag (every family), absent when empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Absent until the background scan ran; `null` when there is no break.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    #[schema(value_type = Option<f64>, nullable)]
    pub timestamp_break_seconds: Option<Option<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    /// `durationSeconds` is ffprobe's guess from the bitrate: it proves nothing about the file's end.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub duration_estimated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapters: Option<Vec<Chapter>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Bumped when probing changes what it records; absent on blobs persisted before the engine existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u32>,
    /// Only for a file without programme video: the embedded picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<CoverArt>,
    /// Attached files (fonts...), counted; absent on blobs probed before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<u32>,
    /// Only for a file without programme video, and only when it carries a descriptive tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<MediaTags>,
}

impl MediaInfo {
    /// Video when it has a video stream, else audio when it has an audio one; `None` for neither.
    pub fn family(&self) -> Option<MediaFamily> {
        if !self.video.is_empty() {
            Some(MediaFamily::Video)
        } else if !self.audio.is_empty() {
            Some(MediaFamily::Audio)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DirectPlayProfile {
    pub containers: Vec<String>,
    pub video_codecs: Vec<String>,
    pub audio_codecs: Vec<String>,
}

impl DirectPlayProfile {
    /// An entry of audio-only files lists no video codec; its audio codecs say nothing about video.
    pub fn is_video(&self) -> bool {
        !self.video_codecs.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CodecCondition {
    pub codec: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_level: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bit_depth: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum DeviceType {
    Mobile,
    Desktop,
}

/// Mirrors `DeviceProfileDto`; bitrates and counts are f64 (JS numbers).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeviceProfile {
    /// Stable client device id, the key of the server's `client_codecs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    pub direct_play_profiles: Vec<DirectPlayProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec_conditions: Option<Vec<CodecCondition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_streaming_bitrate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_audio_channels: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_channels_by_codec: Option<BTreeMap<String, f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_hdr: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tonemaps_hdr_locally: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crops_black_bars_locally: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_dolby_vision: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dolby_vision_profiles: Option<Vec<i32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_direct_play: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switches_direct_play_audio: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_hls_subtitles: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedupes_audio_by_language: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_muxed_audio_rendition: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_i_frame_trick_play: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_image_subtitles: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probes_seg_zero: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_type: Option<DeviceType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_ts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_ts_on_single_audio: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_abr: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject_copy: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_hls_subtitles: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Keyframe {
    pub pts: f64,
    pub dts: f64,
}

/// Mirrors `SourceScan` (source-scan.ts); `audioConfigChanges` is keyed by audio stream index.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SourceScan {
    pub keyframes: Vec<Keyframe>,
    pub end: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub break_seconds: Option<f64>,
    #[serde(deserialize_with = "u32_keys")]
    pub audio_config_changes: BTreeMap<u32, bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u32>,
}

/// Map keys read as text: an internally tagged enum (`JobResult`) buffers them as strings.
fn u32_keys<'de, D: serde::Deserializer<'de>>(d: D) -> Result<BTreeMap<u32, bool>, D::Error> {
    BTreeMap::<String, bool>::deserialize(d)?
        .into_iter()
        .map(|(k, v)| k.parse().map(|k| (k, v)).map_err(serde::de::Error::custom))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn roundtrip<T: Serialize + for<'a> Deserialize<'a>>(v: &Value) -> Value {
        serde_json::to_value(serde_json::from_value::<T>(v.clone()).unwrap()).unwrap()
    }

    #[test]
    fn a_turn_saved_without_its_handedness_is_read_again_and_keeps_its_crop() {
        let saved = |json| serde_json::from_value::<VideoStreamInfo>(json).unwrap();
        let mut v = saved(
            serde_json::json!({ "streamIndex": 0, "codec": "h264", "rotation": -90,
            "crop": { "width": 720, "height": 960, "x": 0, "y": 160 } }),
        );
        assert!(v.needs_rotation() && v.turn().is_none());
        v.learn_rotation((-90, false));
        assert_eq!(v.turn(), Some(Turn::Clock));
        assert!(!v.needs_rotation() && v.crop.is_some());
        let upright =
            saved(serde_json::json!({ "streamIndex": 0, "codec": "h264", "rotation": 0 }));
        assert!(!upright.needs_rotation());
    }

    #[test]
    fn media_info_roundtrips() {
        let v = json!({
            "video": [{
                "streamIndex": 0, "codec": "hevc", "profile": "Main 10", "level": 153,
                "width": 3840, "height": 2160, "displayAspectRatio": "16:9",
                "pixelFormat": "yuv420p10le", "frameRate": "24000/1001", "reorderFrames": 2,
                "avgFrameRate": "24000/1001", "startTimeSeconds": 0.0416, "firstFrameSeconds": 0.0416,
                "endSeconds": 7265.5, "bitRate": 42000000, "bitDepth": 10,
                "colorSpace": "bt2020nc", "colorTransfer": "smpte2084", "colorPrimaries": "bt2020",
                "colorRange": "tv", "hdrFormat": "HDR10",
                "hdrMetadata": { "masteringDisplay": "G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1)", "maxCll": 1000, "maxFall": 400 },
                "hdr10Plus": false,
                "crop": { "width": 3840, "height": 1608, "x": 0, "y": 276 }
            }],
            "audio": [
                { "streamIndex": 1, "codec": "eac3", "language": "eng", "languageTag": "en", "title": "English 5.1",
                  "channels": 6, "channelLayout": "5.1(side)", "sampleRate": 48000, "bitRate": 640000,
                  "profile": "Dolby Digital Plus + Dolby Atmos", "isDefault": true, "startTimeSeconds": 0.0416 },
                { "streamIndex": 2, "codec": "aac", "language": "fra", "channels": 2, "commentary": true, "audioDescription": false }
            ],
            "subtitles": [
                { "streamIndex": 3, "codec": "subrip", "language": "eng", "forced": false, "hearingImpaired": true, "isImageBased": false },
                { "streamIndex": 4, "codec": "hdmv_pgs_subtitle", "language": "fra", "title": "Forced", "forced": true, "hearingImpaired": false, "isImageBased": true }
            ],
            "formatBitRate": 45000000, "formatStartSeconds": 0.0, "formatName": "matroska,webm",
            "timestampBreakSeconds": null, "durationSeconds": 7265.5,
            "chapters": [
                { "startSeconds": 0.0, "endSeconds": 600.5, "title": "Opening" },
                { "startSeconds": 600.5, "endSeconds": 7265.5 }
            ],
            "schemaVersion": 1
        });
        assert_eq!(roundtrip::<MediaInfo>(&v), v);
    }

    #[test]
    fn media_info_absent_stays_absent_and_unknown_ignored() {
        let v = json!({ "video": [], "audio": [], "subtitles": [], "future": 1 });
        let out = roundtrip::<MediaInfo>(&v);
        assert_eq!(out, json!({ "video": [], "audio": [], "subtitles": [] }));
    }

    #[test]
    fn device_profile_and_scan_roundtrip() {
        let d = json!({
            "directPlayProfiles": [{ "containers": ["mp4"], "videoCodecs": ["h264"], "audioCodecs": ["aac"] }],
            "codecConditions": [{ "codec": "h264", "maxLevel": 41.0, "profiles": ["high"] }],
            "audioChannelsByCodec": { "aac": 8.0 }, "dolbyVisionProfiles": [5, 8],
            "deviceType": "mobile", "supportsAbr": false, "deviceId": "dev-1"
        });
        assert_eq!(roundtrip::<DeviceProfile>(&d), d);
        let s = json!({
            "keyframes": [{ "pts": 0.0, "dts": -0.04 }], "end": 12.5,
            "audioConfigChanges": { "1": false, "2": true }, "schemaVersion": 1
        });
        assert_eq!(roundtrip::<SourceScan>(&s), s);
    }

    #[test]
    fn path_mappings_use_the_longest_boundary() {
        let maps = [
            PathMapping {
                from: "/mnt/nas".into(),
                to: "/data".into(),
            },
            PathMapping {
                from: "/mnt/nas/films/".into(),
                to: "/films".into(),
            },
        ];
        assert_eq!(
            apply_path_mappings(&maps, "/mnt/nas/films/a.mkv"),
            "/films/a.mkv"
        );
        assert_eq!(
            apply_path_mappings(&maps, "/mnt/nas/tv/a.mkv"),
            "/data/tv/a.mkv"
        );
        assert_eq!(
            apply_path_mappings(&maps, "/mnt/nas2/a.mkv"),
            "/mnt/nas2/a.mkv"
        );
        assert_eq!(apply_path_mappings(&maps, "/mnt/nas"), "/data");
        assert_eq!(
            apply_path_mappings(&maps, r"/mnt/nas/tv/Face\Off.mkv"),
            r"/data/tv/Face\Off.mkv"
        );
        assert_eq!(
            apply_path_mappings(&maps, r"/mnt/nas\x.mkv"),
            r"/mnt/nas\x.mkv"
        );
        let win = [PathMapping {
            from: r"C:\Media".into(),
            to: "/data/media".into(),
        }];
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(
            apply_path_mappings(&win, r"C:\Media\Films\x.mkv"),
            format!("/data/media{sep}Films{sep}x.mkv")
        );
        assert_eq!(
            apply_path_mappings(&win, "C:/media/x.mkv"),
            "C:/media/x.mkv"
        );
        assert_eq!(
            apply_path_mappings(&win, r"C:\Media2\x.mkv"),
            r"C:\Media2\x.mkv"
        );
        assert_eq!(apply_path_mappings(&[], "/mnt/nas/a.mkv"), "/mnt/nas/a.mkv");
    }
}
