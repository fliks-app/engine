//! Wire types of the session runtime (M3): sessions, jobs, cache, revocation, events and the
//! host resolver contract. Times are f64 epoch milliseconds (no 64-bit integers on the wire).
use super::{
    BgJobState, DecideRequest, Decision, HdrFormat, HwAccel, JobDevice, JobResult, LiveProbe,
    SourceScan, TonemapCurve,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::ToSchema;

/// A full-width `u64` as a base-10 string (ASCII digits only), the exact companion of a legacy
/// JSON number that a reader without 64-bit integers may round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DecU64(pub u64);

impl Serialize for DecU64 {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for DecU64 {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(serde::de::Error::custom(
                "expected a base-10 string of ASCII digits",
            ));
        }
        s.parse()
            .map(Self)
            .map_err(|_| serde::de::Error::custom("out of the u64 range"))
    }
}

/// The legacy number of a `DecU64` pair. A writer without 64-bit integers rounds it, past `u64::MAX`
/// for the top of the range: an integral float saturates so the payload still reads and its
/// companion wins.
pub(crate) fn legacy_u64<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    struct V;
    impl<'de> serde::de::Visitor<'de> for V {
        type Value = Option<u64>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a non-negative integer")
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            u64::try_from(v)
                .map(Some)
                .map_err(|_| E::custom("negative"))
        }
        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
            if v.is_finite() && v >= 0.0 && v.fract() == 0.0 {
                Ok(Some(v as u64))
            } else {
                Err(E::custom("not a non-negative integer"))
            }
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            d.deserialize_any(self)
        }
    }
    d.deserialize_option(V)
}

/// The exact companion when present, else the legacy number.
fn exact_or(exact: Option<DecU64>, legacy: Option<u64>) -> Option<u64> {
    exact.map(|e| e.0).or(legacy)
}

/// Display facts of the client a session plays on; opaque to the engine.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct ClientInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum BurnInKind {
    Text,
    Image,
}

/// A subtitle burnt into the video, already resolved by the host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BurnInSpec {
    #[serde(rename = "type")]
    pub kind: BurnInKind,
    /// The libass `-vf` step (`subtitles='...'`) of a text track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// Stream index of an image track, overlaid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_index: Option<u32>,
    /// Absolute path of an external image subtitle (`.sup`, or the `.idx` of a VobSub pair),
    /// overlaid when `streamIndex` is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// A text track as a source: the engine builds the filter itself (`filter` is still read).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<BurnInText>,
}

/// Source of a text burn-in: a sidecar `path`, or the embedded `ordinal`, plus the cue offset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BurnInText {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cue_offset_s: Option<f64>,
}

/// `POST /v1/sessions`: decide, open the session and prewarm its job, atomically.
#[derive(Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OpenSessionRequest {
    pub decide: DecideRequest,
    /// Opaque owner id (`[A-Za-z0-9_.-]`, 1 to 64 chars); absent = anonymous.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default)]
    pub client: ClientInfo,
    /// Opaque to the engine, echoed in snapshots (e.g. the host's connection ids).
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
    /// Resume position, seconds on the content timeline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_at_s: Option<f64>,
    /// Offline download: the session lives on the pinned TTL and is never throttled.
    #[serde(default)]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burn_in: Option<BurnInSpec>,
    /// Version of the source file (rescan counter, mtime): part of the cache key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_version: Option<String>,
    /// Master `SUBTITLES` group for clients with `supportsHlsSubtitles`; absent: the embedded
    /// text tracks of `info`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle_renditions: Option<Vec<SubtitleTrack>>,
    /// Session of the same `ownerId` retired by this open; unknown, expired or another owner's: ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
    /// Devices the owner may stream on at once. A device is a `deviceKey`; sessions sharing one
    /// count once, a session without one is its own device. Pinned sessions do not count.
    /// Absent: unlimited (0 refuses every new device). Past it a session from a new device is refused (409 `OwnerAtCapacity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_limit: Option<u32>,
    /// The device behind the session (opaque, no `#tab` part): see `ownerLimit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_key: Option<String>,
    /// Transcodes the owner may run at once, pinned sessions included. Absent: unlimited (0 refuses every transcode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcode_limit: Option<u32>,
    /// Tallest output, in pixels, kept for the session's life: rungs above it are neither listed
    /// nor served, and a taller source is neither direct play nor remux.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    /// Highest output bitrate (video plus audio, bits per second), enforced like `maxHeight`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "legacy_u64"
    )]
    pub max_bitrate_bps: Option<u64>,
    /// `maxBitrateBps` as an exact decimal string; preferred when present. Set both with
    /// `set_max_bitrate_bps`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, pattern = "^[0-9]{1,20}$")]
    pub max_bitrate_bps_exact: Option<DecU64>,
    /// Offline download (`pinned`): the owner's bytes per second over all the downloads of its
    /// resolver answers and pinned sessions. 0 or absent: no per-owner rate.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "legacy_u64"
    )]
    pub rate_bps: Option<u64>,
    /// `rateBps` as an exact decimal string; preferred when present. Set both with `set_rate_bps`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, pattern = "^[0-9]{1,20}$")]
    pub rate_bps_exact: Option<DecU64>,
    /// Offline download: distinct downloads (pinned sessions and raw files) the owner may run at
    /// once, 429 past it. 0 or absent: no cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
    /// Node listener only: the session id the front chose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
    /// Node listener only: the front's call to suffix the job key (`~i<sid8>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_job: Option<bool>,
    /// Node listener only, `pathAccess: none`: the data-plane URL every ffmpeg input reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_url: Option<String>,
    /// Bearer of `inputUrl`, minted per session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_token: Option<String>,
}

/// `inputToken` is a bearer for the session's file: never printed.
impl std::fmt::Debug for OpenSessionRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenSessionRequest")
            .field("decide", &self.decide)
            .field("owner_id", &self.owner_id)
            .field("client", &self.client)
            .field("tags", &self.tags)
            .field("start_at_s", &self.start_at_s)
            .field("pinned", &self.pinned)
            .field("burn_in", &self.burn_in)
            .field("source_version", &self.source_version)
            .field("subtitle_renditions", &self.subtitle_renditions)
            .field("replaces", &self.replaces)
            .field("owner_limit", &self.owner_limit)
            .field("device_key", &self.device_key)
            .field("transcode_limit", &self.transcode_limit)
            .field("max_height", &self.max_height)
            .field("max_bitrate_bps", &self.max_bitrate_bps)
            .field("max_bitrate_bps_exact", &self.max_bitrate_bps_exact)
            .field("rate_bps", &self.rate_bps)
            .field("rate_bps_exact", &self.rate_bps_exact)
            .field("max_concurrent", &self.max_concurrent)
            .field("sid", &self.sid)
            .field("fork_job", &self.fork_job)
            .field("input_url", &self.input_url)
            .field(
                "input_token",
                &self.input_token.as_ref().map(|_| "<redacted>"),
            )
            .finish_non_exhaustive()
    }
}

impl OpenSessionRequest {
    pub fn max_bitrate_bps_value(&self) -> Option<u64> {
        exact_or(self.max_bitrate_bps_exact, self.max_bitrate_bps)
    }

    pub fn set_max_bitrate_bps(&mut self, v: Option<u64>) {
        self.max_bitrate_bps = v;
        self.max_bitrate_bps_exact = v.map(DecU64);
    }

    pub fn rate_bps_value(&self) -> Option<u64> {
        exact_or(self.rate_bps_exact, self.rate_bps)
    }

    pub fn set_rate_bps(&mut self, v: Option<u64>) {
        self.rate_bps = v;
        self.rate_bps_exact = v.map(DecU64);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SubtitleTrackKind {
    Embedded,
    External,
}

/// One text subtitle rendition of the master.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleTrack {
    pub kind: SubtitleTrackKind,
    /// Stream index (embedded) or subtitle id (external).
    pub key: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language_tag: Option<String>,
    pub name: String,
    #[serde(default)]
    pub forced: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Hints {
    /// The probe blob predates the engine's schema version.
    pub probe_stale: bool,
    /// The request carried no source scan; `scan` holds the one a remux ran.
    pub scan_missing: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OpenSessionResponse {
    pub session_id: String,
    /// Cache profile hash; absent on Direct Play.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_hash: Option<String>,
    /// `decision.response.playUrl` with `sid=` appended.
    pub play_path: String,
    pub decision: Decision,
    pub hints: Hints,
    /// The scan this open ran for a remux the request carried none for: the host keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan: Option<SourceScan>,
    /// Source container time less the served timeline's: add it to a container time (an EDL
    /// range) to reach the player's clock; 0 on Direct Play.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playback_clock_offset_s: Option<f64>,
    /// The tone-map step the session runs: `vaapi`, `qsv`, `opencl`, `vulkan`, `cuda`,
    /// `videotoolbox` or `cpu`; absent without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tonemap_algo: Option<String>,
    /// The curve that tone-map applies; absent when it takes none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tonemap_curve: Option<TonemapCurve>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qoe_pipeline: Option<QoePipeline>,
}

/// What the server does to the session's stream, for QoE reports. `null` members: not
/// re-encoded (or, for `audioTranscode`, Direct Play).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QoePipeline {
    pub source: Option<QoeSource>,
    pub output: Option<QoeOutput>,
    pub decode: Option<PipelineStage>,
    pub encode: Option<PipelineStage>,
    /// As `tonemapAlgo`.
    pub tonemap: Option<String>,
    pub burn_in: Option<BurnInKind>,
    pub crop: Option<bool>,
    pub audio_transcode: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QoeSource {
    pub codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// `HDR10`, `HLG` or `DV`.
    pub hdr: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QoeOutput {
    pub codec: Option<String>,
    pub hdr: Option<HdrFormat>,
    /// The pinned rung; `null` on `auto`.
    pub quality: Option<String>,
    pub bitrate: Option<u32>,
    /// What the client asked for: `auto` or a rung name.
    pub requested: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PipelineStage {
    pub hw: bool,
    /// `qsv`, `vaapi`, `nvenc`, `amf`, `videotoolbox` or `cpu`.
    pub kind: String,
    /// Decoder or encoder id.
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SessionKind {
    Directplay,
    Remux,
    Transcode,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct HeartbeatRequest {
    /// When given, must be the session's owner (403 otherwise).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_s: Option<f64>,
    /// Player state, opaque (`playing`, `paused`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatResponse {
    /// The sid is unknown: the client re-opens a session.
    pub session_lost: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionAction {
    Stop,
    PauseJob,
    ResumeJob,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SessionCommand {
    pub action: SessionAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Running,
    Paused,
    /// Exited 0.
    Done,
    /// Exited non-zero or by a signal it was not sent.
    Failed,
    /// Stopped by the engine (seek, rung switch, idle, revoke).
    Killed,
}

/// The ffmpeg run behind a session ("stats for nerds").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobStats {
    pub state: JobState,
    pub quality: String,
    pub requested_hw: HwAccel,
    /// `none` after a hardware failure fell back to the CPU.
    pub actual_hw: HwAccel,
    pub start_segment: u32,
    /// Latest segment written, absent before the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontier_segment: Option<u32>,
    pub transcode_percent: f64,
    pub throttled: bool,
    /// Spawns of this job key after the first (seeks, rung switches, fallbacks).
    pub restarts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Last stderr lines, bounded.
    pub stderr_tail: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshot {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    pub media_file_id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_hash: Option<String>,
    pub kind: SessionKind,
    /// Last rung served, else the one negotiated at open (`auto` when the client runs ABR).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    pub client: ClientInfo,
    pub tags: BTreeMap<String, String>,
    pub opened_at_ms: f64,
    pub last_beat_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_segment_at_ms: Option<f64>,
    pub position_s: f64,
    pub state: String,
    pub pinned: bool,
    /// `EngineConfig.revision` the session froze.
    pub config_revision: u32,
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<JobStats>,
    /// The node the session runs on; absent: the engine itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<SessionNode>,
    /// Response body bytes the engine sent for this session.
    #[serde(default)]
    pub bytes_served: f64,
}

/// The node a session is placed on, with the device its run uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionNode {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

/// `POST /v1/revoke`: at least one field.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct RevokeRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_file_ids: Option<Vec<u32>>,
    /// A client credential as the host received it: its cached resolver answers (grants and
    /// denials) go, no session is touched. Alone it is a whole request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

impl std::fmt::Debug for RevokeRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RevokeRequest")
            .field("owner_id", &self.owner_id)
            .field("media_file_ids", &self.media_file_ids)
            .field(
                "credential",
                &self.credential.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RevokeResult {
    pub sessions: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InvalidateRequest {
    pub media_file_id: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InvalidateResult {
    pub jobs: u32,
    pub cache_entries: u32,
}

/// One `<owner>/<file>/<profileHash>` directory of the cache.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CacheEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    pub media_file_id: u32,
    pub profile_hash: String,
    pub bytes: f64,
    pub last_access_ms: f64,
    /// A session or job uses it: never evicted.
    pub live: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CacheSummary {
    pub used_bytes: f64,
    pub entries: Vec<CacheEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CacheDeleteResult {
    pub removed: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Track {
    Video,
    Audio,
}

/// `GET /v1/events` (SSE): the SSE event name is `type`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type")]
pub enum EngineEvent {
    #[serde(rename_all = "camelCase")]
    SessionOpened { session: Box<SessionSnapshot> },
    /// `stopped`, `expired`, `evicted`, `revoked`, `node_lost` (its node is gone or no longer
    /// allowed, or `only` was adopted: reopen); live viewers also `failed`.
    #[serde(rename_all = "camelCase")]
    SessionEnded { session_id: String, reason: String },
    /// The rung or hardware a session is served from changed.
    #[serde(rename_all = "camelCase")]
    PipelineChanged {
        session_id: String,
        quality: String,
        hw_accel: HwAccel,
    },
    #[serde(rename_all = "camelCase")]
    SegmentServed {
        session_id: String,
        track: Track,
        rung: String,
        index: u32,
        /// How long the request waited for the segment to be produced.
        waited_ms: f64,
        /// Already on disk when requested.
        cache_hit: bool,
        /// The request's CMCD data, raw.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cmcd_raw: Option<String>,
    },
    /// A segment request was dropped by the client while still waiting for the file.
    #[serde(rename_all = "camelCase")]
    SegmentAbandoned {
        session_id: String,
        track: Track,
        rung: String,
        index: u32,
        /// How long the request had waited when it was dropped.
        waited_ms: f64,
    },
    #[serde(rename_all = "camelCase")]
    JobStarted {
        job_key: String,
        media_file_id: u32,
        quality: String,
        start_segment: u32,
        hw_accel: HwAccel,
    },
    #[serde(rename_all = "camelCase")]
    JobEnded {
        job_key: String,
        state: JobState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// Set when the watchdog ended the run: `stalled` or `overran`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    HwFallback {
        job_key: String,
        /// The session whose run it was; its playlists now name a new init.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        from: HwAccel,
        to: HwAccel,
        stderr_tail: Vec<String>,
    },
    /// A playback node changed state (front only).
    #[serde(rename_all = "camelCase")]
    NodeStateChanged {
        id: String,
        state: super::NodeState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A background job's progress, at most once per second per job, and at once when its
    /// `state` or `device` changes.
    #[serde(rename_all = "camelCase")]
    BgJobProgress {
        job_id: String,
        pct: f64,
        /// Always sent; `None`: unknown, an engine before 1.37 omits it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schema(value_type = BgJobState, required = true)]
        state: Option<BgJobState>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<JobDevice>,
    },
    /// Once per background job: `result` when done, `error` when failed or cancelled.
    #[serde(rename_all = "camelCase")]
    BgJobDone {
        job_id: String,
        state: BgJobState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<JobResult>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A model's download started, progressed (at most once per second), ended or was deleted.
    #[serde(rename_all = "camelCase")]
    ModelChanged { model: Box<super::ModelInfo> },
    /// One attempt at feeding a live session from an upstream: `error` absent = it feeds the
    /// session now, present = it failed.
    #[serde(rename_all = "camelCase")]
    LiveAttempt {
        capacity_token: String,
        /// Position in the upstreams of the open that started the session.
        upstream: u32,
        /// URL of that upstream, so a host that lost the open's list can still place it.
        upstream_url: String,
        upstream_priority: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        probe: Option<LiveProbe>,
    },
    /// A live session ended and its upstream closed: `idle` or `failed` (every upstream failed).
    #[serde(rename_all = "camelCase")]
    LiveReleased {
        capacity_token: String,
        reason: String,
    },
    /// One engine log line at `warn` or above, sent only while `EngineConfig.logEvents` is set.
    #[serde(rename_all = "camelCase")]
    Log {
        /// `warn` or `error`.
        level: String,
        target: String,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ResolvePurpose {
    Stream,
    Download,
    Sprite,
    Subtitle,
    Live,
    /// A speed test (`GET /api/speedtest`): the credential must belong to a user, no media.
    Probe,
}

/// Where the engine found the credential of a resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ResolveCredentialSource {
    Cookie,
    Bearer,
    Query,
    Path,
    Basic,
}

/// `mediaId` of a resolve: a media file id, or a live session id (`purpose: live`, M6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum ResolveMediaId {
    File(u32),
    Live(String),
}

/// `POST {hostUrl}/engine/resolve`, implemented by the host.
#[derive(Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResolveRequest {
    pub media_id: ResolveMediaId,
    /// The client credential exactly as received, one of: the `Cookie` header value, the
    /// `Authorization` header value (`Bearer <jwt>`), the bare `?token=` value (also what a
    /// `/cred/<token>/` path prefix carries), else the `Authorization: Basic <base64>` value of a
    /// device client. Opaque to the engine; the host validates it and its scope.
    pub credential: String,
    /// Where `credential` came from, absent without one. Not part of the engine's cache key: the
    /// forms differ in shape, so one string is never both a query and a path token in practice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_source: Option<ResolveCredentialSource>,
    pub purpose: ResolvePurpose,
    /// External subtitle (`purpose: subtitle`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle_id: Option<u32>,
    /// Embedded subtitle stream (`purpose: subtitle`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_index: Option<u32>,
}

impl std::fmt::Debug for ResolveRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolveRequest")
            .field("media_id", &self.media_id)
            .field("credential", &"<redacted>")
            .field("credential_source", &self.credential_source)
            .field("purpose", &self.purpose)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResolveResponse {
    pub allow: bool,
    /// Media file; `sprite.jpg` (`sprite`, may not exist); the subtitle file (external
    /// subtitle) or the media file (embedded subtitle).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The user the answer is for. A `live` denial carries it so the engine ends the viewer only
    /// when it is the viewer's owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    /// MIME type of a media file; a subtitle's extension (`srt`, `ass`, `vtt`) or `embedded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Cache lifetime of this answer; 60 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_s: Option<f64>,
    /// An item of ordered pieces instead of one file (`stream`, `download`): `path` is then
    /// absent. A single `path` stays valid. The order must match the open request's `parts`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<ResolvedPart>,
    /// `download`: the owner's bytes per second across its downloads. A `download` answer with
    /// neither this nor `maxConcurrent` is exempt from every download limit (a worker's).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "legacy_u64"
    )]
    pub rate_bps: Option<u64>,
    /// `rateBps` as an exact decimal string; preferred when present. Set both with `set_rate_bps`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, pattern = "^[0-9]{1,20}$")]
    pub rate_bps_exact: Option<DecU64>,
    /// `download`: distinct downloads the owner may run at once; 0: no cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
}

impl ResolveResponse {
    pub fn rate_bps_value(&self) -> Option<u64> {
        exact_or(self.rate_bps_exact, self.rate_bps)
    }

    pub fn set_rate_bps(&mut self, v: Option<u64>) {
        self.rate_bps = v;
        self.rate_bps_exact = v.map(DecU64);
    }
}

/// One piece of a resolved item, in playing order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedPart {
    pub path: String,
    /// Informational: the timeline comes from the open request's parts, and a byte range serves
    /// the whole file whatever `startS` and `endS` say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<f64>,
    /// The slice of the file that is played, in file seconds (informational, see `durationS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_s: Option<f64>,
    /// MIME type of the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

/// A session counted against `ownerLimit`, as the refusal lists it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OwnerSession {
    pub sid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_key: Option<String>,
    /// Epoch milliseconds (legacy integer); prefer `openedAtMs`.
    pub opened_at: i64,
    /// `openedAt` as f64 epoch milliseconds, absent from engines before it. Set both with
    /// `OwnerSession::new`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_at_ms: Option<f64>,
}

impl OwnerSession {
    pub fn new(sid: String, device_key: Option<String>, opened_at_ms: i64) -> Self {
        Self {
            sid,
            device_key,
            opened_at: opened_at_ms,
            opened_at_ms: Some(opened_at_ms as f64),
        }
    }

    /// Epoch milliseconds, from `openedAtMs` when present.
    pub fn opened_at_ms_value(&self) -> f64 {
        self.opened_at_ms.unwrap_or(self.opened_at as f64)
    }
}

/// Body of a refused open (409) and of a rung or segment refused by the session's limits (403).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionRefused {
    /// `owner_at_capacity`, `transcode_at_capacity`, `above_caps`, `session_exists` (node listener:
    /// the sid is live or tombstoned), `no_playback_node` (503, no `Retry-After`), `session_revoked` (410: the session was revoked while a node opened it) or `download_restart`
    /// (data plane, 409: refetch the init).
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `owner_at_capacity`: the sessions counted against the limit, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<OwnerSession>,
}

/// 410 body of a data-plane request whose `sid` the engine no longer knows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SessionExpired {
    /// Always `session_expired`.
    pub code: String,
    pub sid: Option<String>,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{DeviceKind, EngineConfig, JobDevice};
    use serde_json::{Value, json};

    const WIRE: &str = include_str!("../../../../fixtures/wire/exact-u64.json");
    const DECIDE: &str =
        include_str!("../../../../fixtures/decide/web-chrome-hevc-hdr10-mkv-nvenc-auto.json");
    const BEYOND_JS: u64 = (1 << 53) + 1;

    fn case(name: &str) -> Value {
        let all: Value = serde_json::from_str(WIRE).unwrap();
        all[name].clone()
    }

    fn open(limits: Value) -> OpenSessionRequest {
        let f: Value = serde_json::from_str(DECIDE).unwrap();
        let mut v = json!({ "decide": f["input"] });
        v.as_object_mut()
            .unwrap()
            .extend(limits.as_object().unwrap().clone());
        serde_json::from_value(v).unwrap()
    }

    /// The 1.36 reader: no `state`, no `device`.
    #[derive(Deserialize)]
    #[serde(tag = "type")]
    enum V136Event {
        #[serde(rename_all = "camelCase")]
        BgJobProgress { job_id: String, pct: f64 },
    }

    /// The 1.37 reader: `state` required.
    #[derive(Deserialize)]
    #[serde(tag = "type")]
    enum V137Event {
        #[serde(rename_all = "camelCase")]
        BgJobProgress {
            #[allow(dead_code)]
            state: BgJobState,
        },
    }

    #[test]
    fn a_progress_frame_without_state_reads_as_unknown() {
        let legacy = case("progressLegacy");
        assert!(serde_json::from_value::<V137Event>(legacy.clone()).is_err());
        let ev: EngineEvent = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            ev,
            EngineEvent::BgJobProgress {
                job_id: "j1".into(),
                pct: 12.5,
                state: None,
                device: None,
            }
        );
        let ev: EngineEvent = serde_json::from_value(case("progressNew")).unwrap();
        let EngineEvent::BgJobProgress { state, device, .. } = &ev else {
            panic!("{ev:?}")
        };
        assert_eq!(*state, Some(BgJobState::Running));
        assert_eq!(device.map(|d| d.kind), Some(DeviceKind::Cpu));
        let ev: EngineEvent = serde_json::from_value(case("progressUnknownMember")).unwrap();
        assert!(matches!(
            ev,
            EngineEvent::BgJobProgress {
                state: Some(BgJobState::Paused),
                ..
            }
        ));
    }

    #[test]
    fn a_progress_frame_still_carries_state_and_old_readers_take_it() {
        let ev = EngineEvent::BgJobProgress {
            job_id: "j1".into(),
            pct: 12.5,
            state: Some(BgJobState::Running),
            device: Some(JobDevice::CPU),
        };
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v, case("progressNew"));
        let V136Event::BgJobProgress { job_id, pct } = serde_json::from_value(v.clone()).unwrap();
        assert_eq!((job_id.as_str(), pct), ("j1", 12.5));
        assert!(serde_json::from_value::<V137Event>(v).is_ok());
    }

    #[test]
    fn a_full_width_rate_round_trips_through_its_exact_companion() {
        let v = case("resolveFullWidth");
        let r: ResolveResponse = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(r.rate_bps_value(), Some(BEYOND_JS));
        assert_eq!(serde_json::to_value(&r).unwrap(), v);
        let r: ResolveResponse = serde_json::from_value(case("resolveMax")).unwrap();
        assert_eq!(r.rate_bps_value(), Some(u64::MAX));
        let mut built = ResolveResponse {
            allow: true,
            max_concurrent: Some(2),
            ..Default::default()
        };
        built.set_rate_bps(Some(BEYOND_JS));
        assert_eq!(serde_json::to_value(&built).unwrap(), v);
        built.set_rate_bps(None);
        assert_eq!(
            serde_json::to_value(&built).unwrap(),
            json!({ "allow": true, "maxConcurrent": 2 })
        );
    }

    #[test]
    fn the_exact_companion_wins_and_legacy_payloads_still_read() {
        let r: ResolveResponse = serde_json::from_value(case("resolveConflict")).unwrap();
        assert_eq!(r.rate_bps, Some(BEYOND_JS - 1));
        assert_eq!(r.rate_bps_value(), Some(BEYOND_JS));
        let r: ResolveResponse = serde_json::from_value(case("resolveLegacy")).unwrap();
        assert_eq!(
            (r.rate_bps_value(), r.rate_bps_exact),
            (Some(1_250_000), None)
        );

        let o = open(case("openLimits"));
        assert_eq!(o.max_bitrate_bps_value(), Some(BEYOND_JS));
        assert_eq!(o.rate_bps_value(), Some(u64::MAX));
        let v = serde_json::to_value(&o).unwrap();
        for (k, x) in case("openLimits").as_object().unwrap() {
            assert_eq!(&v[k], x, "{k}");
        }
        let mut o = open(case("openLimitsLegacy"));
        assert_eq!(o.max_bitrate_bps_value(), Some(8_000_000));
        assert_eq!(o.rate_bps_value(), Some(1_250_000));
        o.set_max_bitrate_bps(Some(BEYOND_JS));
        o.set_rate_bps(None);
        let v = serde_json::to_value(&o).unwrap();
        assert_eq!(v["maxBitrateBpsExact"], json!(BEYOND_JS.to_string()));
        assert_eq!(v["maxBitrateBps"], json!(BEYOND_JS));
        assert!(v.get("rateBps").is_none() && v.get("rateBpsExact").is_none());

        let c: EngineConfig = serde_json::from_value(case("config")).unwrap();
        assert_eq!(c.downloads_total_rate_bps_value(), Some(BEYOND_JS));
        let c: EngineConfig = serde_json::from_value(case("configLegacy")).unwrap();
        assert_eq!(c.downloads_total_rate_bps_value(), Some(12_500_000));
        let mut c = EngineConfig::default();
        c.set_downloads_total_rate_bps(Some(BEYOND_JS));
        let v = serde_json::to_value(&c).unwrap();
        let want = case("config");
        assert_eq!(v["downloadsTotalRateBps"], want["downloadsTotalRateBps"]);
        assert_eq!(
            v["downloadsTotalRateBpsExact"],
            want["downloadsTotalRateBpsExact"]
        );
    }

    #[test]
    fn an_old_reader_takes_the_new_payloads() {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct OldResolve {
            allow: bool,
            rate_bps: Option<u64>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct OldOwnerSession {
            sid: String,
            opened_at: i64,
        }
        #[derive(Deserialize)]
        struct OldRefused {
            sessions: Vec<OldOwnerSession>,
        }
        let r: OldResolve = serde_json::from_value(case("resolveFullWidth")).unwrap();
        assert!(r.allow);
        assert_eq!(r.rate_bps, Some(BEYOND_JS));
        let r: OldRefused = serde_json::from_value(case("refusal")).unwrap();
        assert_eq!(r.sessions[0].sid, "s1");
        assert_eq!(r.sessions[0].opened_at, 1_764_633_600_123);
    }

    #[test]
    fn the_refusal_time_is_the_same_in_both_forms() {
        let s = OwnerSession::new("s1".into(), Some("tv".into()), 1_764_633_600_123);
        let refused = SessionRefused {
            code: "owner_at_capacity".into(),
            limit: Some(1),
            sessions: vec![s.clone()],
        };
        let read: SessionRefused = serde_json::from_value(case("refusal")).unwrap();
        assert_eq!(read, refused);
        let v = serde_json::to_value(&refused).unwrap();
        assert_eq!(v["sessions"][0]["openedAt"], json!(1_764_633_600_123_i64));
        assert_eq!(v["sessions"][0]["openedAtMs"], json!(1_764_633_600_123.0));
        assert_eq!(s.opened_at_ms, Some(s.opened_at as f64));
        assert_eq!(s.opened_at_ms_value(), 1_764_633_600_123.0);
        let old: SessionRefused = serde_json::from_value(case("refusalLegacy")).unwrap();
        assert_eq!(old.sessions[0].opened_at_ms, None);
        assert_eq!(old.sessions[0].opened_at_ms_value(), 1_764_633_600_123.0);
    }

    #[test]
    fn an_exact_companion_is_base_10_digits_in_the_u64_range() {
        for bad in [
            json!(""),
            json!("+1"),
            json!("-1"),
            json!(" 1"),
            json!("1.0"),
            json!("1e3"),
            json!("0x10"),
            json!("18446744073709551616"),
            json!(5),
        ] {
            let v = json!({ "allow": true, "rateBpsExact": bad });
            assert!(
                serde_json::from_value::<ResolveResponse>(v).is_err(),
                "{bad}"
            );
        }
        let v = json!({ "allow": true, "rateBpsExact": "007" });
        let r: ResolveResponse = serde_json::from_value(v).unwrap();
        assert_eq!(r.rate_bps_value(), Some(7));
    }

    #[test]
    fn a_companion_alone_reads() {
        let r: ResolveResponse =
            serde_json::from_value(json!({ "allow": true, "rateBpsExact": "9007199254740993" }))
                .unwrap();
        assert_eq!((r.rate_bps, r.rate_bps_value()), (None, Some(BEYOND_JS)));
        let o = open(json!({
            "maxBitrateBpsExact": "9007199254740993",
            "rateBpsExact": "18446744073709551615",
        }));
        assert_eq!(o.max_bitrate_bps_value(), Some(BEYOND_JS));
        assert_eq!(o.rate_bps_value(), Some(u64::MAX));
        let c: EngineConfig =
            serde_json::from_value(json!({ "downloadsTotalRateBpsExact": "12500000" })).unwrap();
        assert_eq!(c.downloads_total_rate_bps_value(), Some(12_500_000));
    }

    /// What a JavaScript writer sends for `u64::MAX`: its number rounds past the range.
    #[test]
    fn a_rounded_legacy_number_still_reads_and_its_companion_wins() {
        let raw = r#"{"allow":true,"rateBps":18446744073709552000,"rateBpsExact":"18446744073709551615"}"#;
        let r: ResolveResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(r.rate_bps_value(), Some(u64::MAX));
        let r: ResolveResponse = serde_json::from_value(case("resolveMaxFromJs")).unwrap();
        assert_eq!(r.rate_bps_value(), Some(u64::MAX));
        let r: ResolveResponse = serde_json::from_str(r#"{"allow":true,"rateBps":2e6}"#).unwrap();
        assert_eq!(r.rate_bps_value(), Some(2_000_000));
        for bad in [json!(-1), json!(1.5), json!("1")] {
            let v = json!({ "allow": true, "rateBps": bad });
            assert!(
                serde_json::from_value::<ResolveResponse>(v).is_err(),
                "{bad}"
            );
        }
        let r: ResolveResponse =
            serde_json::from_value(json!({ "allow": true, "rateBps": null })).unwrap();
        assert_eq!(r.rate_bps_value(), None);
    }
}
