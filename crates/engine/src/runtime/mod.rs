//! Sessions and their ffmpeg jobs: open, heartbeat, seek and rung switch, HW fallback, throttle,
//! idle reaping, revocation and cache eviction. Spec: `docs/spec/runtime.md` sections 2-5.

mod fetch;
mod housekeeping;
mod item;
mod job;
mod place;
mod relocate;
mod session;
mod spawn;

pub use self::job::{Job, non_empty_within};
pub use self::session::Session;
pub(crate) use self::session::valid_sid;

use self::job::{JobMut, layout_path};
use crate::cache::{Cache, remove_dir};
use crate::events::Events;
use crate::hw::{Hw, HwDevice};
use crate::lock::Locked;
use crate::node::{NodeIdentity, NodePace};
use crate::resolve::{Host, Resolver};
use crate::slots::Slots;
use fliks_engine_core::api::{CodecVariant, EngineConfig, HostCaps, HwAccel, LifetimeConfig};
use fliks_engine_core::session::{self as core_session, PauseCapability};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Concurrent on-demand ffmpeg runs of the data plane; more wait for a permit.
const MAX_CAPTURES: usize = 4;
/// Size of the per-key lock map past which the unused locks are dropped.
const LOCKS_PRUNE_AT: usize = 256;
const WATCH_EVERY: Duration = Duration::from_millis(200);
const THROTTLE_EVERY: Duration = Duration::from_secs(5);
const SEGMENT_WAIT: Duration = Duration::from_millis(core_session::SEGMENT_WAIT_MS as u64);
/// How long a request lets another have the run's first segment: players give up at 30 s.
const HAND_OVER_WAIT: Duration = Duration::from_secs(8);
const HAND_OVER_POLL: Duration = Duration::from_millis(50);
const INIT_NON_EMPTY: Duration = Duration::from_millis(core_session::INIT_NON_EMPTY_WAIT_MS as u64);

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Which run of a session a job is. [ts:modules/streaming/transcoding/variant.ts:11-27]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Main,
    /// Seg-0 and seg-1 of a resume, next to the main run.
    Early,
    Remux,
}

#[derive(Default)]
struct Reg {
    sessions: HashMap<String, Arc<Session>>,
    tombstones: HashMap<String, Arc<Session>>,
    jobs: HashMap<String, Arc<Job>>,
}

/// Why a request could not be served.
#[derive(Debug, Clone, PartialEq)]
pub enum OpenError {
    BadRequest(String),
    NoConfig,
    Detecting,
    /// The owner streams on `limit` other devices already.
    OwnerAtCapacity {
        limit: u32,
        sessions: Vec<fliks_engine_core::api::OwnerSession>,
    },
    /// The owner already runs `limit` transcodes.
    TranscodeAtCapacity {
        limit: u32,
    },
    /// The video would be converted and the server has conversion off.
    VideoConversionOff,
    /// Node listener: the front's sid is a live session or a tombstone here.
    SessionExists,
    /// No node can take the session and the policy keeps it off the front.
    NoPlaybackNode,
    /// The node a candidate names is at its session or transcode cap (the next candidate is tried).
    NodeFull,
    /// The reservation of an open was revoked while a node was opening it.
    Revoked,
}

/// Why a rung or the remux was refused to a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RungRefused {
    /// Above the session's height or bitrate caps.
    AboveCaps,
    /// It would turn the session into a transcode past the owner's `transcodeLimit`.
    TranscodeAtCapacity { limit: u32 },
}

/// What a segment request found.
pub enum Fetch {
    Ready {
        path: PathBuf,
        job: Option<Arc<Job>>,
        waited_ms: f64,
        cache_hit: bool,
    },
    /// 503 with `Retry-After: n` seconds.
    Retry(u32),
    NotFound,
    Failed,
}

pub(crate) type InitTracks = (
    PathBuf,
    (SystemTime, u64),
    fliks_engine_core::mp4::IdMap<fliks_engine_core::mp4::TrackInfo>,
);

pub struct Runtime {
    pub config: Mutex<Option<Arc<EngineConfig>>>,
    pub hw: Arc<Hw>,
    pub cache: Cache,
    pub events: Events,
    pub resolver: Resolver,
    pub downloads: Arc<crate::downloads::Downloads>,
    pub ffmpeg: String,
    /// Background jobs' own tools: `FFPROBE_PATH`, `FPCALC_PATH`, `MKVMERGE_PATH`, `MKVPROPEDIT_PATH`.
    pub ffprobe: String,
    pub fpcalc: String,
    pub mkvmerge: String,
    pub mkvpropedit: String,
    /// The one ffmpeg budget: session runs, extracts, background jobs and probe samples.
    pub slots: Arc<Slots>,
    /// Bounds the short on-demand runs of the data plane (trick play, subtitle listing).
    pub capture: tokio::sync::Semaphore,
    /// Its whole-file reads (bitmap subtitle copies), which must not hold back the short ones.
    pub extracts: tokio::sync::Semaphore,
    pub jobs: crate::jobs::Jobs,
    pub karaoke: crate::karaoke::Karaoke,
    pub live: crate::live::Live,
    /// The host of a remote worker (no library access), fixed at startup.
    pub remote: OnceLock<Host>,
    /// The node token the host handed out at hello; `None` until then, and after a refusal.
    pub node: Mutex<Option<NodeIdentity>>,
    /// Whether a node listener serves this engine (`node::listen`).
    pub(crate) node_mode: AtomicBool,
    pub node_pace: Mutex<NodePace>,
    /// What this process may use, read at start.
    pub memory_limit: Mutex<Option<u64>>,
    /// The playback nodes this engine places sessions on (front).
    pub nodes: crate::nodes::Nodes,
    /// Woken when a relocating session is placed again.
    pub(crate) relocated: tokio::sync::Notify,
    relocation_started: AtomicBool,
    /// Self-update state of a node (`update.rs`).
    pub update: crate::update::State,
    /// Identifies this process to the host and to a front (`hello`, `GET /v1/node`).
    pub(crate) instance_id: String,
    /// Bytes under the cache root at the last scan.
    cache_used: AtomicU64,
    /// What the data plane has sent since start (`serve::egress`).
    pub(crate) egress: crate::serve::Egress,
    /// Per rendition directory: its init file, that file's stamp and the tracks it declares.
    pub(crate) init_tracks: Mutex<HashMap<PathBuf, InitTracks>>,
    reg: Mutex<Reg>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Files whose fonts dump failed: burned in with the system fonts until a restart.
    fonts_failed: Mutex<std::collections::HashSet<u32>>,
    /// When the whole-file extraction of a (file, track) last failed, per the `SubtitleExtract` job.
    pub extracts_failed: Mutex<HashMap<(u32, u32), i64>>,
    /// When a window of a (file, track) last could not be read alone: no usable index.
    pub(crate) windows_failed: Mutex<HashMap<(u32, u32), i64>>,
}

impl Runtime {
    pub fn new(hw: Arc<Hw>, cache: Cache, ffmpeg: String) -> Arc<Self> {
        let tool = crate::tool_path;
        Self::build(
            hw,
            cache,
            ffmpeg,
            [
                tool("FFPROBE_PATH", "ffprobe"),
                tool("FPCALC_PATH", "fpcalc"),
                tool("MKVMERGE_PATH", "mkvmerge"),
                tool("MKVPROPEDIT_PATH", "mkvpropedit"),
            ],
        )
    }

    /// Explicit tool paths, the mkv tools by name on PATH: no env read.
    pub fn with_tools(
        hw: Arc<Hw>,
        cache: Cache,
        ffmpeg: String,
        ffprobe: String,
        fpcalc: String,
    ) -> Arc<Self> {
        let (mkvmerge, mkvpropedit) = ("mkvmerge".into(), "mkvpropedit".into());
        Self::build(hw, cache, ffmpeg, [ffprobe, fpcalc, mkvmerge, mkvpropedit])
    }

    fn build(
        hw: Arc<Hw>,
        cache: Cache,
        ffmpeg: String,
        [ffprobe, fpcalc, mkvmerge, mkvpropedit]: [String; 4],
    ) -> Arc<Self> {
        let events = Events::default();
        let karaoke = crate::karaoke::Karaoke::new(cache.models_dir(), events.clone());
        Arc::new(Self {
            config: Mutex::new(None),
            hw,
            cache,
            events,
            karaoke,
            resolver: Resolver::default(),
            downloads: Arc::default(),
            ffmpeg,
            ffprobe,
            fpcalc,
            mkvmerge,
            mkvpropedit,
            slots: Slots::new(crate::slots::auto_size()),
            capture: tokio::sync::Semaphore::new(MAX_CAPTURES),
            extracts: tokio::sync::Semaphore::new(MAX_CAPTURES),
            jobs: Default::default(),
            live: Default::default(),
            remote: OnceLock::new(),
            node: Mutex::new(None),
            node_mode: AtomicBool::new(false),
            memory_limit: Mutex::new(crate::karaoke::memory::limit()),
            node_pace: Mutex::new(NodePace::default()),
            nodes: Default::default(),
            relocated: tokio::sync::Notify::new(),
            relocation_started: AtomicBool::new(false),
            update: Default::default(),
            instance_id: crate::random_hex(8),
            cache_used: AtomicU64::new(0),
            egress: Default::default(),
            init_tracks: Mutex::new(HashMap::new()),
            reg: Mutex::new(Reg::default()),
            locks: Mutex::new(HashMap::new()),
            fonts_failed: Mutex::default(),
            extracts_failed: Mutex::default(),
            windows_failed: Mutex::default(),
        })
    }

    /// Makes this engine a remote worker of `url`: it leases over `inputUrl` and uploads its outputs.
    pub fn set_remote(&self, url: String, token: String) {
        let _ = self.remote.set(Host {
            url,
            token: Some(token),
        });
    }

    pub fn is_remote(&self) -> bool {
        self.remote.get().is_some()
    }

    pub fn current_config(&self) -> Arc<EngineConfig> {
        self.config.locked().clone().unwrap_or_default()
    }

    /// The host's media path as this engine opens it (`EngineConfig.pathMappings`).
    pub fn map_media_path(&self, path: &str) -> String {
        fliks_engine_core::api::apply_path_mappings(&self.current_config().path_mappings, path)
    }

    /// `map_media_path` for a host path of any platform; `None` unless the result is absolute here.
    pub fn map_absolute(&self, path: &str) -> Option<String> {
        if !fliks_engine_core::jobs::merge::absolute(path) {
            return None;
        }
        let mapped = self.map_media_path(path);
        std::path::Path::new(&mapped)
            .is_absolute()
            .then_some(mapped)
    }

    /// A runtime whose only mapping is `from` -> `to`.
    #[cfg(test)]
    pub(crate) fn with_mapping(from: &str, to: &str) -> Arc<Self> {
        use crate::{cache::Cache, hw::Hw};
        let hw = Hw::new(Arc::new(|_| Box::pin(async { unreachable!() })));
        let rt = Self::with_tools(
            hw,
            Cache::from_env(),
            "ffmpeg".into(),
            "ffprobe".into(),
            "fpcalc".into(),
        );
        rt.config
            .locked()
            .replace(Arc::new(fliks_engine_core::api::EngineConfig {
                path_mappings: vec![fliks_engine_core::api::PathMapping {
                    from: from.into(),
                    to: to.into(),
                }],
                ..Default::default()
            }));
        rt
    }

    fn lifetime(&self) -> LifetimeConfig {
        self.config
            .locked()
            .as_ref()
            .map_or_else(Default::default, |c| c.lifetime.clone())
    }

    pub(crate) fn lock_for(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.locked();
        if locks.len() >= LOCKS_PRUNE_AT {
            // A lock nobody else holds is recreated on demand.
            locks.retain(|_, l| Arc::strong_count(l) > 1);
        }
        locks.entry(key.into()).or_default().clone()
    }

    /// `key`'s lock. A run that exited and whose watcher has not settled is waited on first with
    /// the lock free: the watcher's fall-back needs it, and a wedged one must not stall the key.
    pub(crate) async fn lock_settled<'a>(
        &self,
        lock: &'a tokio::sync::Mutex<()>,
        key: &str,
    ) -> tokio::sync::MutexGuard<'a, ()> {
        let g = lock.lock().await;
        let Some(e) = self
            .job(key)
            .filter(|e| e.proc.exited().is_some() && !e.m.locked().settled)
        else {
            return g;
        };
        drop(g);
        e.settled().await;
        lock.lock().await
    }

    pub(crate) fn pause_capability(&self) -> PauseCapability {
        self.hw.snapshot().map_or(PauseCapability::None, |s| {
            PauseCapability::parse(&s.pause_capability)
        })
    }

    pub(crate) fn caps(&self) -> Option<HostCaps> {
        self.hw.snapshot().map(|s| s.host_caps())
    }

    /// Caps of the device a session runs on (`device`), else the first device's.
    pub(crate) fn session_caps(&self, device: Option<&str>) -> HostCaps {
        let on = device.and_then(|id| {
            self.hw
                .snapshot()?
                .device(id)
                .map(|d| d.detected.host_caps())
        });
        on.or_else(|| self.caps()).unwrap_or_default()
    }

    /// Caps of the device a new hardware run would take first, else the first device's.
    pub(crate) fn top_caps(&self) -> Option<HostCaps> {
        let top = self.gpu_candidates(None, None, |_| true).into_iter().next();
        top.map(|d| d.detected.host_caps()).or_else(|| self.caps())
    }

    fn detected_hw(&self) -> HwAccel {
        self.caps().map_or(HwAccel::None, |c| c.hw_accel)
    }

    /// (accelerator to run on, accelerator requested): every run tries the detected one first.
    fn start_hw(&self) -> (HwAccel, HwAccel) {
        let detected = self.detected_hw();
        (detected, detected)
    }

    /// `start_hw`, except that a key whose last run fell back to the CPU stays on it.
    pub(crate) fn run_hw(&self, prev: Option<&Job>) -> (HwAccel, HwAccel) {
        let mut hw = self.start_hw();
        if let Some(e) = prev
            && hw.0 != HwAccel::None
        {
            hw.0 = e.hw;
        }
        hw
    }

    pub(crate) fn opencl_device(&self) -> Option<String> {
        self.current_config().streaming.opencl_device.clone()
    }

    pub(crate) fn device(&self, caps: &HostCaps) -> fliks_engine_core::hw::Device {
        fliks_engine_core::hw::Device {
            platform: caps.platform,
            render_node: self.hw.snapshot().map(|h| h.render_node),
            opencl_device: self.opencl_device(),
            cuda_index: None,
        }
    }

    /// Capabilities and render node of hardware device `id` (a leased job's lane), the primary
    /// device's for `None`. An id the host no longer has is an error, never another card's caps.
    pub(crate) fn target(
        &self,
        id: Option<&str>,
    ) -> Result<(HostCaps, fliks_engine_core::hw::Device), String> {
        let caps = self.caps().unwrap_or_default();
        let Some(id) = id else {
            let dev = self.device(&caps);
            return Ok((caps, dev));
        };
        let d = self
            .hw
            .snapshot()
            .and_then(|s| s.device(id).cloned())
            .ok_or_else(|| format!("device {id} is gone"))?;
        Ok((d.detected.host_caps(), d.device(self.opencl_device())))
    }

    /// The devices a hardware run may take, best first: its session's own (`sticky`) while it
    /// qualifies, then by load. A device qualifies when it is not `avoid`, not skipped after
    /// failures, and `capable`.
    pub(crate) fn gpu_candidates(
        &self,
        sticky: Option<&str>,
        avoid: Option<&str>,
        capable: impl Fn(&HwDevice) -> bool,
    ) -> Vec<HwDevice> {
        let Some(snap) = self.hw.snapshot() else {
            return vec![];
        };
        let ids: Vec<String> = snap
            .devices
            .iter()
            .filter(|d| {
                Some(d.id.as_str()) != avoid && self.slots.device_usable(&d.id) && capable(d)
            })
            .map(|d| d.id.clone())
            .collect();
        let mut order = self.slots.rank_gpus(&ids);
        if let Some(i) = order.iter().position(|d| Some(d.as_str()) == sticky) {
            let own = order.remove(i);
            order.insert(0, own);
        }
        order
            .iter()
            .filter_map(|id| snap.device(id).cloned())
            .collect()
    }

    /// Boot purge, then the GC, throttle and cache loops.
    pub fn start(self: &Arc<Self>) {
        // A crashed engine's live windows must not be appended to. [ts:modules/livetv/services/livetv-session.service.ts:258-262]
        remove_dir(&crate::live::root(&self.cache));
        self.cache.sweep_merges();
        self.cache.clear_stills();
        crate::worker::start(self);
        let rt = self.clone();
        tokio::spawn(async move {
            let cache = rt.cache.clone();
            let _ = tokio::task::spawn_blocking(move || {
                cache.purge_old_layout();
                cache.move_sprites();
            })
            .await;
            rt.scan_cache().await;
            loop {
                let ms = rt.current_config().lifetime.resolved().cache_gc_interval_ms;
                tokio::time::sleep(Duration::from_millis(ms.into())).await;
                rt.cache_gc().await;
                let cache = rt.cache.clone();
                let _ = tokio::task::spawn_blocking(move || cache.sweep_stills(SystemTime::now()))
                    .await;
            }
        });
        let rt = self.clone();
        tokio::spawn(async move {
            loop {
                let ms = rt
                    .current_config()
                    .lifetime
                    .resolved()
                    .live_session_gc_interval_ms;
                tokio::time::sleep(Duration::from_millis(ms.into())).await;
                rt.gc_tick().await;
            }
        });
        let rt = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(THROTTLE_EVERY).await;
                rt.throttle_tick().await;
            }
        });
    }

    /// Kills every job and background job (engine shutdown).
    pub async fn shutdown(self: &Arc<Self>) {
        self.nodes.stop();
        crate::jobs::shutdown(self).await;
        crate::live::shutdown(self).await;
        let jobs: Vec<Arc<Job>> = self.reg.locked().jobs.drain().map(|(_, j)| j).collect();
        kill_all(jobs).await;
    }
}

/// How long after its last beat or request a live video session still holds the background work
/// (a player's cache fills in bursts); gc drops a silent one at `liveSessionTtlMs` (30 s) first.
pub const HOLD_WINDOW_MS: i64 = 45_000;

/// How long a run of a rendition the session stopped playing stays, for an ABR flip back.
pub const RENDITION_GRACE_MS: i64 = 60_000;

/// Removes and returns the jobs no live session serves (`Job::serves`).
fn take_orphans(reg: &mut Reg, now: i64) -> Vec<Arc<Job>> {
    let Reg { sessions, jobs, .. } = reg;
    let keys: Vec<String> = jobs
        .iter()
        .filter(|(_, j)| !sessions.values().any(|s| j.serves(s, now)))
        .map(|(k, _)| k.clone())
        .collect();
    keys.iter().filter_map(|k| jobs.remove(k)).collect()
}

/// Stops every running job at once and waits for them and their watchers to settle: the final
/// assembly and temp purge still write into the job's directory after the process exited.
async fn kill_all(jobs: Vec<Arc<Job>>) {
    let tasks: Vec<_> = jobs
        .into_iter()
        .map(|j| {
            tokio::spawn(async move {
                if j.producing() {
                    tracing::info!(key = j.key, "no session left, stopping ffmpeg (cache kept)");
                    j.kill().await;
                }
                j.settled().await;
            })
        })
        .collect();
    for t in tasks {
        let _ = t.await;
    }
}

/// Whether `d` has an encoder for `variant` on its own backend.
pub(crate) fn can_encode(d: &HwDevice, variant: &CodecVariant) -> bool {
    let hw = d.detected.hw_accel;
    fliks_engine_core::decide::codec::resolve_encoder(variant, hw, &d.detected.host_caps())
        == Some(hw)
}

/// A server path of the other platform, its mapping and the host target: `(from, to, path)`.
#[cfg(test)]
pub(crate) const FOREIGN: (&str, &str, &str) = if cfg!(windows) {
    ("/mnt/media", r"D:\media", "/mnt/media/x.mkv")
} else {
    (r"C:\Media", "/data/media", r"C:\Media\x.mkv")
};

#[cfg(test)]
mod tests {
    use super::spawn::purge_from;
    use super::*;

    #[test]
    fn purge_keeps_segments_before_the_start() {
        let d = std::env::temp_dir().join(format!("fliks-purge-{}", std::process::id()));
        std::fs::create_dir_all(d.join("0")).unwrap();
        for n in [
            "seg-0001.m4s",
            "seg-0005.m4s",
            "seg-0006.m4s.tmp",
            "init_0.mp4",
        ] {
            std::fs::write(d.join("0").join(n), b"x").unwrap();
        }
        purge_from(&d, true, 2, 5, "m4s");
        let mut left: Vec<String> = std::fs::read_dir(d.join("0"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["init_0.mp4", "seg-0001.m4s"]);
        assert!(d.join("1").is_dir());
        remove_dir(&d);
    }

    #[test]
    fn purge_drops_a_tmp_above_the_start() {
        let d = std::env::temp_dir().join(format!("fliks-purge-tmp-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        for n in ["seg-0002.m4s", "seg-0007.m4s.tmp", "seg-0001.m4s.tmp"] {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        purge_from(&d, false, 1, 20, "m4s");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        std::fs::write(d.join("seg-0021.m4s.tmp"), b"x").unwrap();
        super::spawn::purge_tmp(&d, false, 1);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        remove_dir(&d);
    }

    #[test]
    fn a_rung_of_another_encoder_is_emptied_before_its_run() {
        let d = std::env::temp_dir().join(format!("fliks-claim-{}", std::process::id()));
        super::spawn::claim_rung(&d, "Vaapi");
        for n in ["init.mp4", "seg-0000.m4s"] {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        super::spawn::claim_rung(&d, "Vaapi");
        assert!(
            d.join("init.mp4").is_file(),
            "same encoder keeps its segments"
        );
        super::spawn::claim_rung(&d, "None");
        assert!(!d.join("init.mp4").exists() && !d.join("seg-0000.m4s").exists());
        assert_eq!(std::fs::read_to_string(d.join("encoder")).unwrap(), "None");
        remove_dir(&d);
    }

    fn two_gpu_runtime() -> Arc<Runtime> {
        use crate::hw::{HwDevice, Snapshot};
        use fliks_engine_core::api::Platform;
        use fliks_engine_core::hw::Detected;
        let dev = |id: &str, hw, off: &[&str]| HwDevice {
            id: id.into(),
            render_node: format!("/dev/dri/{id}"),
            name: None,
            kind: None,
            cuda_index: None,
            detected: Detected {
                hw_accel: hw,
                platform: Platform::Linux,
                libfdk_aac: false,
                vaapi_writes_hdr_metadata: false,
                probes: vec![],
                encoders: vec![],
                decoders: vec![],
                disabled_encoders: off.iter().map(|s| s.to_string()).collect(),
                disabled_decoders: vec![],
                rejected: vec![],
            },
        };
        let devices = vec![
            dev("gpu0", HwAccel::Qsv, &[]),
            dev("gpu1", HwAccel::Vaapi, &["h264_vaapi"]),
            dev("gpu2", HwAccel::Vaapi, &[]),
        ];
        let hw = Hw::fixed(Snapshot {
            detected: devices[0].detected.clone(),
            gpus: vec![],
            pause_capability: "none".into(),
            ffmpeg_version: None,
            subtitles_wrap_unicode: true,
            render_node: "/dev/dri/gpu0".into(),
            devices,
        });
        Runtime::new(hw, Cache::from_env(), "ffmpeg".into())
    }

    fn ids(v: Vec<HwDevice>) -> Vec<String> {
        v.into_iter().map(|d| d.id).collect()
    }

    #[tokio::test]
    async fn placement_skips_a_device_without_the_encoder() {
        let rt = two_gpu_runtime();
        let h264 = CodecVariant {
            codec: fliks_engine_core::api::VideoCodec::H264,
            bit_depth: 8,
            hdr: None,
        };
        let c = rt.gpu_candidates(None, None, |d| can_encode(d, &h264));
        assert_eq!(ids(c), ["gpu0", "gpu2"], "gpu1 lacks h264_vaapi");
    }

    #[tokio::test]
    async fn no_capable_device_means_no_candidate() {
        let rt = two_gpu_runtime();
        let c = rt.gpu_candidates(None, None, |_| false);
        assert!(c.is_empty());
    }

    #[tokio::test]
    async fn a_session_keeps_its_device_and_a_failed_one_is_avoided_or_skipped() {
        let rt = two_gpu_runtime();
        let c = rt.gpu_candidates(Some("gpu2"), None, |_| true);
        assert_eq!(ids(c)[0], "gpu2", "the session's own device leads");
        let c = rt.gpu_candidates(Some("gpu2"), Some("gpu2"), |_| true);
        assert!(!ids(c).contains(&"gpu2".to_string()));
        for _ in 0..3 {
            rt.slots.device_failed("gpu2");
        }
        let c = rt.gpu_candidates(Some("gpu2"), None, |_| true);
        assert!(
            !ids(c).contains(&"gpu2".to_string()),
            "skipped after 3 failures"
        );
    }

    #[tokio::test]
    async fn an_unknown_device_has_no_target() {
        let rt = two_gpu_runtime();
        assert!(rt.target(Some("gpu9")).is_err());
        assert!(rt.target(Some("gpu2")).is_ok());
        assert!(rt.target(None).is_ok());
    }

    #[tokio::test]
    async fn lock_map_drops_the_locks_nobody_holds() {
        let hw = Hw::new(Arc::new(|_| Box::pin(async { unreachable!() })));
        let rt = Runtime::new(hw, Cache::from_env(), "ffmpeg".into());
        let held = rt.lock_for("held");
        for i in 0..LOCKS_PRUNE_AT * 2 {
            rt.lock_for(&i.to_string());
        }
        assert!(rt.locks.locked().len() <= LOCKS_PRUNE_AT);
        assert!(Arc::ptr_eq(&held, &rt.lock_for("held")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_all_waits_for_the_watcher_of_an_exited_run_to_settle() {
        let proc = crate::proc::Ffmpeg::spawn("sh", &["-c".into(), "exit 0".into()])
            .await
            .unwrap();
        proc.wait().await;
        let job = Arc::new(Job {
            key: "k".into(),
            kind: JobKind::Remux,
            variant: fliks_engine_core::session::SessionVariant::Main,
            hash: "h".into(),
            media_file_id: 1,
            owner: None,
            quality: "remux".into(),
            dir: PathBuf::new(),
            var_stream_map: false,
            tracks: 1,
            ext: "m4s",
            start_segment: 0,
            requested_hw: HwAccel::None,
            hw: HwAccel::None,
            segment_duration: 6.0,
            fps: None,
            duration: 0.0,
            item: None,
            restarts: 0,
            device: None,
            natural_end_ms: None,
            proc,
            remux: None,
            slot: Mutex::new(None),
            m: Mutex::new(JobMut {
                sets: vec![],
                inits: vec![],
                settled: false,
                paused: false,
                frontier_hint: None,
                lead: Default::default(),
                killed: false,
                pending: true,
                started_ms: 0,
                last_progress_ms: 0,
                seen_lines: 0,
                tmp_bytes: 0,
                cpu_ms: 0,
                reason: None,
            }),
            changed: tokio::sync::watch::channel(0).0,
            awaiting_first: Default::default(),
        });
        let j = job.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            j.m.locked().settled = true;
            j.changed.send_modify(|v| *v += 1);
        });
        kill_all(vec![job.clone()]).await;
        assert!(
            job.m.locked().settled,
            "returned before the watcher settled"
        );
    }
}
