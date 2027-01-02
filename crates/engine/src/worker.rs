//! The worker loop: this engine pulls `Optimize`, `Verify`, `Separate` and analysis jobs from the host (`hello`, `lease`
//! per device, `heartbeat`, `result`) and runs them as leased jobs on their device's slot lane.
//! Protocol and fencing: `PROTOCOL.md`; sharing with playback: `docs/spec/jobs.md` section 3.
use crate::cache::Cache;
use crate::http_client;
use crate::jobs::{self, BgJob, Lease};
use crate::lock::Locked;
use crate::node::{NodeIdentity, NodeRole};
use crate::resolve::Host;
use crate::runtime::Runtime;
use crate::safe_write::sha256_file;
use crate::slots::{CPU_DEVICE, Lane};
use axum::body::Bytes;
use axum::http::{Request, StatusCode, header};
use fliks_engine_core::api::{
    BgJobState, HEADER_ATTEMPT, HEADER_UPLOAD_COMPLETE, HEADER_UPLOAD_OFFSET, HEADER_WORKER_ID,
    HeartbeatStage, HwAccel, JobError, JobErrorClass, JobHeartbeatRequest, JobHeartbeatResponse,
    JobKind, JobRequest, JobResult, JobResultRequest, JobSnapshot, LeaseRef, LeaseRequest,
    LeasedJob, MediaRef, NodeUpdateState, OptimizeMeta, PauseReason, SPRITE_NAME, STEM_NAMES,
    SeparateMeta, SeparateOutput, StemUpload, UpdateUnavailable, UploadAck, WorkerDevice,
    WorkerHello, WorkerHelloResponse, WorkerSettings, WorkerSettingsRequest, WorkerUpdate,
};
use fliks_engine_core::hw::Detected;
use http_body_util::{BodyExt, Full};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::task::JoinSet;

const HEARTBEAT_S: u64 = 15;
const LEASE_S: u64 = 60;
const LONG_POLL_S: u64 = 30;
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const RETRY: Duration = Duration::from_secs(5);
/// A result the host does not answer is retried with this backoff, doubling up to the cap.
const RESULT_BACKOFF_CAP: Duration = Duration::from_secs(60);
/// A host without the worker protocol is asked again this rarely.
const UNSUPPORTED_RETRY: Duration = Duration::from_secs(300);

/// Starts the loop; it idles until the host's config says `worker: true` (unless remote).
pub fn start(rt: &Arc<Runtime>) {
    tokio::spawn(supervise(rt.clone()));
}

fn enabled(rt: &Runtime) -> Option<Host> {
    if let Some(h) = rt.remote.get() {
        return Some(h.clone());
    }
    let c = rt.current_config();
    match (&c.host_url, c.worker) {
        (Some(url), true) => Some(Host {
            url: url.clone(),
            token: c.host_token.clone(),
        }),
        _ => None,
    }
}

fn same(a: &Host, b: &Option<Host>) -> bool {
    b.as_ref()
        .is_some_and(|b| a.url == b.url && a.token == b.token)
}

async fn supervise(rt: Arc<Runtime>) {
    let instance = crate::random_hex(8);
    loop {
        let Some(host) = enabled(&rt) else {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        let w = Arc::new(Worker {
            rt: rt.clone(),
            host: host.clone(),
            instance: instance.clone(),
            client: http_client::client(),
            held: Mutex::new(HashMap::new()),
            settings: Mutex::new(default_settings()),
            update: Mutex::new(None),
        });
        tokio::select! {
            _ = w.clone().run() => {}
            _ = async {
                while same(&host, &enabled(&rt)) {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            } => {}
        }
        w.drop_all().await;
        if let Some((_, task)) = w.update.locked().take() {
            task.abort();
        }
    }
}

/// The optimize encoders a GPU advertises, and the only ones `Work::hand_back` counts: the
/// backend's hevc/av1 encoders that passed detection and are not disabled.
pub(crate) fn optimize_encoders(d: &Detected) -> Vec<String> {
    gpu_encoders(d.hw_accel)
        .iter()
        .filter(|n| {
            d.encoders.iter().any(|e| e == *n) && !d.disabled_encoders.iter().any(|x| x == *n)
        })
        .map(|n| n.to_string())
        .collect()
}

pub(crate) fn gpu_encoders(hw: HwAccel) -> &'static [&'static str] {
    match hw {
        HwAccel::Nvenc => &["hevc_nvenc", "av1_nvenc"],
        HwAccel::Vaapi => &["hevc_vaapi", "av1_vaapi"],
        HwAccel::Qsv => &["hevc_qsv", "av1_qsv"],
        HwAccel::Amf => &["hevc_amf", "av1_amf"],
        HwAccel::Videotoolbox => &["hevc_videotoolbox"],
        // No 10-bit encode under Media Foundation, so no archive output.
        HwAccel::Mf | HwAccel::None => &[],
    }
}

/// The host's `deviceMaxJobs` for a device, else the `maxJobs` it declared.
fn device_limit(settings: &WorkerSettings, device: &WorkerDevice) -> u32 {
    settings
        .device_max_jobs
        .get(&device.id)
        .copied()
        .unwrap_or(device.max_jobs)
}

fn default_settings() -> WorkerSettings {
    WorkerSettings {
        lease_s: LEASE_S as u32,
        heartbeat_s: HEARTBEAT_S as u32,
        long_poll_s: LONG_POLL_S as u32,
        upload_chunk_bytes: fliks_engine_core::api::UPLOAD_CHUNK_BYTES,
        cpu_weight: None,
        gpu_playback_before_pause: None,
        device_gpu_playback_before_pause: Default::default(),
        device_max_jobs: Default::default(),
    }
}

struct Held {
    attempt: u32,
    device: String,
    job: Arc<BgJob>,
    /// Set when the host told the worker to let go: no result is sent for it.
    dropped: Arc<AtomicBool>,
}

struct Worker {
    rt: Arc<Runtime>,
    host: Host,
    instance: String,
    client: http_client::Client,
    held: Mutex<HashMap<u32, Held>>,
    settings: Mutex<WorkerSettings>,
    /// The offer being followed and its task (`update.rs`).
    update: Mutex<Option<(WorkerUpdate, tokio::task::JoinHandle<()>)>>,
}

/// Heartbeat timing of one lease. A lease never ends locally: only the host evicts a job.
struct Pulse {
    every: Duration,
    next: Instant,
    /// The device the job runs on when it is not its leased one.
    device: Option<String>,
}

impl Pulse {
    fn new(every_s: u64) -> Self {
        let every = Duration::from_secs(every_s);
        Self {
            every,
            next: Instant::now() + every,
            device: None,
        }
    }
}

enum Upload {
    Fenced,
    Failed(String),
}

fn io_failed(e: std::io::Error) -> Upload {
    Upload::Failed(JobErrorClass::Engine.message(e.to_string()))
}

struct Answer {
    status: StatusCode,
    body: Bytes,
}

/// The host's answer to a worker it does not know (it restarted).
fn unknown_worker(a: &Answer) -> bool {
    a.status == StatusCode::NOT_FOUND && String::from_utf8_lossy(&a.body).contains("unknown worker")
}

/// A `408` or `429` is a busy host, like a 5xx.
fn transient(a: &Answer) -> bool {
    matches!(a.status.as_u16(), 408 | 429)
}

/// What one heartbeat answer means for the job.
#[derive(Debug, PartialEq, Eq)]
enum Beat {
    /// Alive: the lease is renewed.
    Renewed,
    /// No answer worth acting on (network error, 5xx): the job goes on.
    Unanswered,
    /// The host fenced or cancelled the job: kill the encoder and delete the files.
    Fenced,
}

/// Any 4xx fences, except `404 unknown worker` (a new hello), `408` and `429`; a transport error,
/// a timeout or a 5xx kills nothing.
fn beat(answer: &Result<Answer, String>) -> Beat {
    match answer {
        Ok(a) if a.status == StatusCode::CONFLICT => Beat::Fenced,
        Ok(a) if a.status.is_success() => {
            match serde_json::from_slice::<JobHeartbeatResponse>(&a.body) {
                Ok(r) if r.cancel => Beat::Fenced,
                _ => Beat::Renewed,
            }
        }
        Ok(a) if a.status.is_client_error() && !unknown_worker(a) && !transient(a) => Beat::Fenced,
        _ => Beat::Unanswered,
    }
}

impl Worker {
    async fn post(
        &self,
        path: &str,
        body: &impl Serialize,
        timeout: Duration,
    ) -> Result<Answer, String> {
        let body = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        let req = Request::post(self.url(path)).header(header::CONTENT_TYPE, "application/json");
        self.send(req, Bytes::from(body), timeout).await
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.host.url.trim_end_matches('/'))
    }

    async fn send(
        &self,
        mut req: axum::http::request::Builder,
        body: Bytes,
        timeout: Duration,
    ) -> Result<Answer, String> {
        if let Some(t) = &self.host.token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let req = req.body(Full::new(body)).map_err(|e| e.to_string())?;
        let call = async {
            let res = self.client.request(req).await.map_err(|e| e.to_string())?;
            let status = res.status();
            let body = res.into_body().collect().await.map_err(|e| e.to_string())?;
            Ok(Answer {
                status,
                body: body.to_bytes(),
            })
        };
        tokio::time::timeout(timeout, call)
            .await
            .map_err(|_| "timed out".to_string())?
    }

    fn setting<T>(&self, f: impl Fn(&WorkerSettings) -> T) -> T {
        f(&self.settings.locked())
    }

    fn held_on(&self, device: &str) -> usize {
        self.held
            .locked()
            .values()
            .filter(|h| h.job.lane_device().unwrap_or_else(|| h.device.clone()) == device)
            .count()
    }

    /// Hello, then the settings feed and the lease loops until one hears "unknown worker".
    /// A `playback` node leases nothing: its hello repeats as the keepalive.
    async fn run(self: Arc<Self>) {
        loop {
            let devices = self.devices().await;
            let Some(leases) = self.hello(&devices).await else {
                continue;
            };
            if !leases {
                let keepalive = self.rt.node_pace.locked().keepalive;
                tokio::time::sleep(keepalive).await;
                continue;
            }
            let mut loops = JoinSet::new();
            loops.spawn(self.clone().settings_loop(devices.clone()));
            for d in devices {
                loops.spawn(self.clone().lease_loop(d));
            }
            let _ = loops.join_next().await;
            loops.abort_all();
        }
    }

    /// The devices of this engine: the CPU and each detected GPU (`gpu0..gpuN`).
    async fn devices(&self) -> Vec<WorkerDevice> {
        let caps = loop {
            match self.rt.caps() {
                Some(c) => break c,
                None => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        };
        let pause = self.rt.optimize_pause();
        let usable = |names: &[&str]| -> Vec<String> {
            names
                .iter()
                .filter(|n| !caps.disabled_encoders.iter().any(|d| d == *n))
                .map(|n| n.to_string())
                .collect()
        };
        let decoders: Vec<String> = ["h264", "hevc", "av1", "vp9", "mpeg2video"]
            .map(String::from)
            .to_vec();
        let mut out = vec![WorkerDevice {
            id: CPU_DEVICE.into(),
            name: None,
            encoders: usable(&["libx265", "libsvtav1"]),
            decoders: decoders.clone(),
            max_jobs: (self.rt.slots.size() / 2).max(1) as u32,
            pause,
            budget: Some(self.rt.slots.size() as u32),
        }];
        let snap = self.rt.hw.snapshot();
        for d in snap.iter().flat_map(|s| &s.devices) {
            let encoders = optimize_encoders(&d.detected);
            if !encoders.is_empty() {
                out.push(WorkerDevice {
                    id: d.id.clone(),
                    name: d.name.clone(),
                    encoders,
                    decoders: decoders.clone(),
                    max_jobs: 1,
                    pause,
                    budget: None,
                });
            }
        }
        out
    }

    /// `None` when the host did not take it (the caller asks again), else whether this worker
    /// leases jobs.
    async fn hello(self: &Arc<Self>, devices: &[WorkerDevice]) -> Option<bool> {
        let jobs = self
            .held
            .locked()
            .iter()
            .map(|(id, h)| LeaseRef {
                id: *id,
                attempt: h.attempt,
            })
            .collect();
        let (platform, pack) = self.rt.update.hello_fields();
        let body = WorkerHello {
            instance_id: self.instance.clone(),
            engine_version: env!("CARGO_PKG_VERSION").into(),
            devices: devices.to_vec(),
            jobs,
            features: hello_features(
                self.rt.karaoke.features(&self.rt.ffmpeg).await,
                jobs::leased_features(&self.rt),
            ),
            platform,
            pack,
        };
        let answer = self
            .post("/engine/workers/hello", &body, CALL_TIMEOUT)
            .await;
        let wait = match &answer {
            Ok(a) if a.status.is_success() => {
                match serde_json::from_slice::<WorkerHelloResponse>(&a.body) {
                    Ok(r) => {
                        let leases = r.jobs.unwrap_or(true);
                        if self.rt.node_mode.load(Relaxed) {
                            self.rt.update.confirm().await;
                        }
                        self.follow_update(r.update.as_ref(), r.update_unavailable);
                        *self.rt.node.locked() =
                            r.node_token
                                .filter(|t| !t.is_empty())
                                .map(|token| NodeIdentity {
                                    token,
                                    role: if leases {
                                        NodeRole::Both
                                    } else {
                                        NodeRole::Playback
                                    },
                                });
                        self.apply(devices, r.settings);
                        for id in r.abandon {
                            self.drop_job(id).await;
                        }
                        return Some(leases);
                    }
                    Err(e) => {
                        tracing::warn!("worker hello: unreadable answer: {e}");
                        RETRY
                    }
                }
            }
            // The host no longer takes this token: the node listener answers 401 meanwhile.
            Ok(a) if a.status == StatusCode::UNAUTHORIZED => {
                tracing::warn!("worker hello refused: unauthorized");
                *self.rt.node.locked() = None;
                if self.rt.node_mode.load(Relaxed) {
                    self.rt.node_pace.locked().refused
                } else {
                    RETRY
                }
            }
            Ok(a) if matches!(a.status.as_u16(), 404 | 405 | 501) => {
                tracing::warn!("the host does not serve the worker protocol ({})", a.status);
                UNSUPPORTED_RETRY
            }
            Ok(a) => {
                tracing::warn!(status = %a.status, "worker hello refused");
                RETRY
            }
            Err(e) => {
                tracing::warn!("worker hello failed: {e}");
                RETRY
            }
        };
        tokio::time::sleep(wait).await;
        None
    }

    fn apply(&self, devices: &[WorkerDevice], settings: WorkerSettings) {
        self.rt
            .slots
            .set_optimize(settings.cpu_weight, settings.gpu_playback_before_pause);
        for d in devices {
            self.rt
                .slots
                .set_device_limit(&d.id, device_limit(&settings, d));
            self.rt.slots.set_device_reserve(
                &d.id,
                settings
                    .device_gpu_playback_before_pause
                    .get(&d.id)
                    .copied(),
            );
        }
        *self.settings.locked() = settings;
    }

    /// Follows the host's settings changes; returns when the host forgot this worker.
    async fn settings_loop(self: Arc<Self>, devices: Vec<WorkerDevice>) {
        loop {
            let req = WorkerSettingsRequest {
                worker_id: self.instance.clone(),
                settings: self.setting(WorkerSettings::clone),
            };
            let poll = Duration::from_secs(self.setting(|s| u64::from(s.long_poll_s)) + 10);
            match self.post("/engine/workers/settings", &req, poll).await {
                Ok(a) if a.status == StatusCode::OK => {
                    match serde_json::from_slice::<WorkerSettings>(&a.body) {
                        // Fields this engine drops make the host answer again at once.
                        Ok(s) if s == req.settings => tokio::time::sleep(UNSUPPORTED_RETRY).await,
                        Ok(s) => self.apply(&devices, s),
                        Err(e) => {
                            tracing::warn!("worker settings: unreadable answer: {e}");
                            tokio::time::sleep(RETRY).await;
                        }
                    }
                }
                Ok(a) if a.status == StatusCode::NO_CONTENT => {}
                Ok(a) if unknown_worker(&a) => return,
                // An older host: its settings change only with a new hello.
                Ok(a) if matches!(a.status.as_u16(), 404 | 405 | 501) => {
                    tokio::time::sleep(UNSUPPORTED_RETRY).await;
                }
                Ok(a) => {
                    tracing::warn!(status = %a.status, "worker settings refused");
                    tokio::time::sleep(RETRY).await;
                }
                Err(e) => {
                    tracing::warn!("worker settings failed: {e}");
                    tokio::time::sleep(RETRY).await;
                }
            }
        }
    }

    /// Leases for one device while it has room; returns when the host forgot this worker. A
    /// device with room by its own limit that cannot start a job says why (`notReady`) instead.
    async fn lease_loop(self: Arc<Self>, device: WorkerDevice) {
        let mut told: Option<(PauseReason, Instant)> = None;
        loop {
            let lane = Lane::new(device.id.clone());
            let limit = self.setting(|s| device_limit(s, &device));
            if self.held_on(&device.id) >= limit as usize {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            let not_ready = self.rt.slots.pause_reason_for(&lane);
            let every = Duration::from_secs(self.setting(|s| u64::from(s.heartbeat_s)));
            if let Some(reason) = not_ready
                && told.is_some_and(|(r, at)| r == reason && at.elapsed() < every)
            {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            told = not_ready.map(|r| (r, Instant::now()));
            let req = LeaseRequest {
                worker_id: self.instance.clone(),
                device_id: device.id.clone(),
                not_ready,
            };
            let poll = Duration::from_secs(self.setting(|s| u64::from(s.long_poll_s)) + 10);
            match self.post("/engine/jobs/lease", &req, poll).await {
                Ok(a) if a.status == StatusCode::OK => match serde_json::from_slice(&a.body) {
                    Ok(job) => self.accept(job, &device).await,
                    Err(e) => {
                        tracing::warn!("lease: unreadable job: {e}");
                        tokio::time::sleep(RETRY).await;
                    }
                },
                Ok(a) if a.status == StatusCode::NO_CONTENT => {}
                Ok(a) if unknown_worker(&a) => return,
                Ok(a) => {
                    tracing::warn!(status = %a.status, "lease refused");
                    told = None;
                    tokio::time::sleep(RETRY).await;
                }
                Err(e) => {
                    tracing::warn!("lease failed: {e}");
                    told = None;
                    tokio::time::sleep(RETRY).await;
                }
            }
        }
    }

    /// Runs the leased job on its device's lane and watches it until its result is delivered.
    async fn accept(self: &Arc<Self>, leased: LeasedJob, device: &WorkerDevice) {
        let (id, attempt, lease_s) = (leased.id, leased.attempt, leased.lease_s);
        let lane = Lane::new(device.id.clone());
        // `held` is keyed by job id: an older attempt of it is abandoned first.
        self.drop_job(id).await;
        let remote = leased.input_path.is_none()
            || matches!(
                leased.kind,
                JobKind::Separate { .. } | JobKind::Sprite { .. }
            );
        let started = request(leased, &self.rt.cache, &self.host.url).and_then(|lease| {
            jobs::submit_leased(&self.rt, lease, lane, &format!("lease:{id}:{attempt}"))
        });
        match started {
            Ok(job) => {
                let dropped = Arc::new(AtomicBool::new(false));
                self.held.locked().insert(
                    id,
                    Held {
                        attempt,
                        device: device.id.clone(),
                        job: job.clone(),
                        dropped: dropped.clone(),
                    },
                );
                tokio::spawn(self.clone().watch(
                    id,
                    attempt,
                    (job, device.id.clone()),
                    dropped,
                    remote,
                ));
            }
            Err(e) => {
                tracing::warn!(job = id, "leased job refused: {e}");
                let end = Instant::now() + Duration::from_secs(u64::from(lease_s));
                let body = error_result(&self.instance, attempt, &e);
                let mut pulse = self.new_pulse();
                let tail = (&mut pulse, Some(end));
                self.deliver((id, attempt), body, &AtomicBool::new(false), tail)
                    .await;
            }
        }
    }

    /// Heartbeats the job every `heartbeatS`, then reports how it ended.
    async fn watch(
        self: Arc<Self>,
        id: u32,
        attempt: u32,
        (job, leased_on): (Arc<BgJob>, String),
        dropped: Arc<AtomicBool>,
        remote: bool,
    ) {
        let mut pulse = self.new_pulse();
        let mut fenced = false;
        while !job.snapshot().state.ended() {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let snap = job.snapshot();
            let progress = (snap.pct / 100.0).clamp(0.0, 1.0);
            pulse.device = job.lane_device().filter(|d| *d != leased_on);
            if self
                .pulse(id, attempt, &mut pulse, progress, snap.pause_reason, None)
                .await
            {
                fenced = true;
                break;
            }
        }
        let snap = job.snapshot();
        let (mut body, mut stems) = (None, Vec::new());
        if !fenced && !dropped.load(Relaxed) && remote {
            let stage = job.stage.get().map(PathBuf::as_path);
            match self.upload(id, attempt, &snap, stage, &mut pulse).await {
                Ok(uploaded) => stems = uploaded,
                Err(Upload::Fenced) => fenced = true,
                Err(Upload::Failed(e)) => body = Some(error_result(&self.instance, attempt, &e)),
            }
        }
        if fenced || dropped.load(Relaxed) {
            // A cancel stops a run and its executor removes the file; a job already done leaves it.
            jobs::cancel(&self.rt, &job.id).await;
            remove_staged(&snap);
        } else if snap.state != BgJobState::Cancelled {
            let body =
                body.unwrap_or_else(|| result_request(&self.instance, attempt, &snap, &stems));
            let delivered = self
                .deliver((id, attempt), body, &dropped, (&mut pulse, None))
                .await;
            // A remote output was copied to the host; a local one is the host's to take.
            if remote || !delivered {
                remove_staged(&snap);
            }
        }
        if let Some(dir) = job.stage.get().cloned() {
            let _ = tokio::task::spawn_blocking(move || crate::cache::remove_dir(&dir)).await;
        }
        self.release(id, attempt);
    }

    fn new_pulse(&self) -> Pulse {
        Pulse::new(self.setting(|s| u64::from(s.heartbeat_s)))
    }

    /// Forgets the lease of `attempt`; a newer attempt of the same id stays.
    fn release(&self, id: u32, attempt: u32) {
        let mut held = self.held.locked();
        if held.get(&id).is_some_and(|h| h.attempt == attempt) {
            held.remove(&id);
        }
    }

    /// Heartbeats when one is due; true when the host fenced the job.
    async fn pulse(
        &self,
        id: u32,
        attempt: u32,
        p: &mut Pulse,
        progress: f64,
        pause_reason: Option<PauseReason>,
        uploaded: Option<f64>,
    ) -> bool {
        if Instant::now() < p.next {
            return false;
        }
        p.next = Instant::now() + p.every;
        let req = JobHeartbeatRequest {
            worker_id: self.instance.clone(),
            attempt,
            progress,
            paused: pause_reason.is_some(),
            pause_reason,
            stage: uploaded.map(|_| HeartbeatStage::Upload),
            uploaded,
            device_id: p.device.clone(),
        };
        let answer = self
            .post(&format!("/engine/jobs/{id}/heartbeat"), &req, CALL_TIMEOUT)
            .await;
        match beat(&answer) {
            Beat::Renewed => false,
            Beat::Fenced => true,
            Beat::Unanswered => {
                if let Err(e) = &answer {
                    tracing::warn!(job = id, "heartbeat failed: {e}");
                }
                false
            }
        }
    }

    /// Sends a remote job's outputs; the named ones come back with their size and SHA-256.
    async fn upload(
        &self,
        id: u32,
        attempt: u32,
        snap: &JobSnapshot,
        stage: Option<&Path>,
        pulse: &mut Pulse,
    ) -> Result<Vec<StemUpload>, Upload> {
        match &snap.result {
            Some(JobResult::Optimize { optimize }) if !optimize.nothing_to_do => {
                let path = Path::new(&optimize.staged_path);
                self.upload_file(id, attempt, None, path, pulse).await?;
                Ok(Vec::new())
            }
            Some(JobResult::Separate { separate }) => {
                let mut stems = Vec::new();
                for (name, path) in stem_files(separate) {
                    stems.push(self.upload_named(id, attempt, name, path, pulse).await?);
                }
                Ok(stems)
            }
            Some(JobResult::Sprite { .. }) => {
                let sheet = stage
                    .ok_or_else(|| {
                        Upload::Failed(JobErrorClass::Engine.message("the sprite was not staged"))
                    })?
                    .join("sprite.jpg");
                let sheet = self.upload_named(id, attempt, SPRITE_NAME, sheet, pulse);
                Ok(vec![sheet.await?])
            }
            _ => Ok(Vec::new()),
        }
    }

    async fn upload_named(
        &self,
        id: u32,
        attempt: u32,
        name: &str,
        path: PathBuf,
        pulse: &mut Pulse,
    ) -> Result<StemUpload, Upload> {
        let p = path.clone();
        let sha256 = tokio::task::spawn_blocking(move || sha256_file(&p, || Ok(())))
            .await
            .map_err(|e| Upload::Failed(JobErrorClass::Engine.message(e)))?
            .map_err(io_failed)?;
        let size = tokio::fs::metadata(&path).await.map_err(io_failed)?.len();
        self.upload_file(id, attempt, Some(name), &path, pulse)
            .await?;
        Ok(StemUpload {
            name: name.into(),
            size: size as f64,
            sha256,
        })
    }

    /// One file in `uploadChunkBytes` chunks (`?name=` for a stem), resuming from what the host holds.
    async fn upload_file(
        &self,
        id: u32,
        attempt: u32,
        name: Option<&str>,
        path: &Path,
        pulse: &mut Pulse,
    ) -> Result<(), Upload> {
        let chunk = self.setting(|s| u64::from(s.upload_chunk_bytes)).max(1);
        let total = tokio::fs::metadata(path)
            .await
            .map_err(|e| {
                Upload::Failed(JobErrorClass::Engine.message(format!("{}: {e}", path.display())))
            })?
            .len();
        let mut file = tokio::fs::File::open(path).await.map_err(|e| {
            Upload::Failed(JobErrorClass::Engine.message(format!("{}: {e}", path.display())))
        })?;
        let mut offset = 0u64;
        loop {
            let sent = if total == 0 {
                1.0
            } else {
                offset as f64 / total as f64
            };
            if self.pulse(id, attempt, pulse, 1.0, None, Some(sent)).await {
                return Err(Upload::Fenced);
            }
            let len = chunk.min(total - offset);
            let mut buf = vec![0u8; len as usize];
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(io_failed)?;
            file.read_exact(&mut buf).await.map_err(io_failed)?;
            let last = offset + len >= total;
            let query = name.map_or_else(String::new, |n| format!("?name={n}"));
            let req = Request::put(self.url(&format!("/engine/jobs/{id}/output{query}")))
                .header(HEADER_UPLOAD_OFFSET, offset.to_string())
                .header(HEADER_ATTEMPT, attempt.to_string())
                .header(HEADER_WORKER_ID, &self.instance)
                .header(HEADER_UPLOAD_COMPLETE, if last { "?1" } else { "?0" })
                .header(header::CONTENT_TYPE, "application/octet-stream");
            match self.send(req, Bytes::from(buf), UPLOAD_TIMEOUT).await {
                Ok(a) if a.status.is_success() => {
                    offset += len;
                    if last {
                        return Ok(());
                    }
                }
                Ok(a) if a.status == StatusCode::CONFLICT => {
                    // The host holds another length: continue from it; no ack means the job is fenced.
                    match serde_json::from_slice::<UploadAck>(&a.body) {
                        Ok(ack) if (ack.received_bytes as u64) <= total => {
                            offset = ack.received_bytes as u64;
                            if offset >= total {
                                return Ok(());
                            }
                        }
                        _ => return Err(Upload::Fenced),
                    }
                }
                Ok(a) if a.status.is_client_error() && !unknown_worker(&a) && !transient(&a) => {
                    return Err(Upload::Failed(
                        JobErrorClass::Network
                            .message(format!("the host refused the output: {}", a.status)),
                    ));
                }
                other => {
                    if let Err(e) = other {
                        tracing::warn!(job = id, "upload failed: {e}");
                    }
                    tokio::time::sleep(RETRY).await;
                }
            }
        }
    }

    /// Posts the result until the host answers, backing off from `RETRY` to the cap and
    /// heartbeating meanwhile to keep the lease; false when it fenced it or refused it, the job
    /// was dropped, or `until` passed.
    async fn deliver(
        self: &Arc<Self>,
        (id, attempt): (u32, u32),
        body: JobResultRequest,
        dropped: &AtomicBool,
        (pulse, until): (&mut Pulse, Option<Instant>),
    ) -> bool {
        let mut backoff = RETRY;
        loop {
            if dropped.load(Relaxed) || until.is_some_and(|t| Instant::now() >= t) {
                return false;
            }
            match self
                .post(&format!("/engine/jobs/{id}/result"), &body, CALL_TIMEOUT)
                .await
            {
                Ok(a) if a.status.is_success() => return true,
                Ok(a) if a.status == StatusCode::CONFLICT => return false,
                Ok(a) if unknown_worker(&a) => {
                    // The host restarted: introduce this worker again, then retry the result.
                    let devices = self.devices().await;
                    self.hello(&devices).await;
                }
                Ok(a) if a.status.is_client_error() && !transient(&a) => {
                    tracing::warn!(job = id, status = %a.status, "result refused");
                    return false;
                }
                other => {
                    if let Err(e) = other {
                        tracing::warn!(job = id, "result failed: {e}");
                    }
                    let end = Instant::now() + backoff;
                    while Instant::now() < end && !dropped.load(Relaxed) {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        if self.pulse(id, attempt, pulse, 1.0, None, None).await {
                            return false;
                        }
                    }
                    backoff = (backoff * 2).min(RESULT_BACKOFF_CAP);
                }
            }
        }
    }

    /// Works on the host's offer, replacing the task of another one; none or none usable stops it.
    fn follow_update(
        self: &Arc<Self>,
        offer: Option<&WorkerUpdate>,
        unavailable: Option<UpdateUnavailable>,
    ) {
        if !self.rt.node_mode.load(Relaxed) {
            return;
        }
        let offer = self.rt.update.accept(offer, unavailable);
        let mut slot = self.update.locked();
        if slot.as_ref().map(|(o, _)| o) == offer.as_ref() {
            return;
        }
        if let Some((_, task)) = slot.take() {
            task.abort();
        }
        if let Some(o) = offer {
            let task = tokio::spawn(self.clone().self_update(o.clone()));
            *slot = Some((o, task));
        }
    }

    /// Once the whole unit is staged and verified: leases go back as `busy`, runs stop, the
    /// executable is swapped and the process exits (`main`).
    async fn self_update(self: Arc<Self>, offer: WorkerUpdate) {
        let Some(staged) = self.rt.update.prepare(&self.rt.cache.root, &offer).await else {
            // `off` and `unavailable` are asked again at the next hello; `failed` stays.
            let failed = self
                .rt
                .update
                .status()
                .is_some_and(|s| s.state == NodeUpdateState::Failed);
            let mut slot = self.update.locked();
            if !failed && slot.as_ref().is_some_and(|(o, _)| *o == offer) {
                slot.take();
            }
            return;
        };
        let held: Vec<(u32, u32)> = self
            .held
            .locked()
            .iter()
            .map(|(id, h)| (*id, h.attempt))
            .collect();
        for (id, attempt) in held {
            self.drop_job(id).await;
            let busy = JobErrorClass::Busy.message("engine update");
            let body = error_result(&self.instance, attempt, &busy);
            let until = Some(Instant::now() + CALL_TIMEOUT);
            let mut pulse = self.new_pulse();
            let tail = (&mut pulse, until);
            self.deliver((id, attempt), body, &AtomicBool::new(false), tail)
                .await;
        }
        self.rt.shutdown().await;
        self.rt
            .update
            .swap_and_restart(&self.rt.cache.root, &staged);
    }

    /// The host abandoned this lease: kill the run, report nothing.
    async fn drop_job(&self, id: u32) {
        let held = self.held.locked().remove(&id);
        if let Some(h) = held {
            h.dropped.store(true, Relaxed);
            jobs::cancel(&self.rt, &h.job.id).await;
        }
    }

    async fn drop_all(&self) {
        let ids: Vec<u32> = self.held.locked().keys().copied().collect();
        for id in ids {
            self.drop_job(id).await;
        }
    }
}

/// A path `inputUrl` is read from the worker's own host, joined like every other call to it so a
/// sub-path URL keeps its prefix.
fn input_url_on(host: &str, url: String) -> Result<String, String> {
    if url.starts_with("http://") || url.starts_with("https://") {
        Ok(url)
    } else if url.starts_with('/') {
        Ok(format!("{}{url}", host.trim_end_matches('/')))
    } else {
        Err(JobErrorClass::Access.message("the lease's inputUrl is neither absolute nor a path"))
    }
}

/// `relative-input-url`: a path `inputUrl` is read from the worker URL, not from a public address.
fn hello_features(mut karaoke: Vec<String>, analysis: Vec<String>) -> Vec<String> {
    karaoke.extend(analysis);
    karaoke.push("relative-input-url".into());
    karaoke
}

/// The engine job a lease asks for, with the bearer of a remote separation or analysis read (the
/// job's, never its payload's); the lease's paths and staging file go into the payload.
fn request(l: LeasedJob, cache: &Cache, host: &str) -> Result<Lease, String> {
    let LeasedJob {
        id,
        attempt,
        kind,
        input_path,
        staged_path,
        input_url,
        input_token,
        ..
    } = l;
    let input_url = input_url.map(|u| input_url_on(host, u)).transpose()?;
    let path = input_path
        .clone()
        .or_else(|| input_url.clone())
        .ok_or_else(|| JobErrorClass::Access.message("the lease has no input"))?;
    let (mut token, mut stage) = (None, None);
    let kind = match kind {
        JobKind::Optimize { mut payload } => {
            payload.staged_path = staged_path.or(payload.staged_path);
            if input_path.is_none() {
                payload.input_url = input_url;
                payload.input_token = input_token;
            }
            JobKind::Optimize { payload }
        }
        JobKind::Verify { .. } if input_path.is_none() => {
            return Err(JobErrorClass::Access.message("a verification reads a local file"));
        }
        JobKind::Separate {
            info,
            model,
            guide_vocals_gain,
            bitrate_kbps,
            providers,
            model_version,
            ..
        } => {
            token = input_token.filter(|_| input_path.is_none());
            let out = |name: &str| {
                let path = cache.remote_staged(format!("{id}-{attempt}-{name}"));
                Some(path.to_string_lossy().into_owned())
            };
            JobKind::Separate {
                info,
                model,
                vocals: out("vocals"),
                instrumental: out("instrumental"),
                guide: out("guide"),
                guide_vocals_gain,
                bitrate_kbps,
                providers,
                model_version,
            }
        }
        other => {
            if jobs::is_analysis(&other) {
                token = input_token.filter(|_| input_path.is_none());
            }
            if matches!(other, JobKind::Sprite { .. }) {
                stage = Some(cache.remote_staged(format!("{id}-{attempt}-{SPRITE_NAME}")));
            }
            other
        }
    };
    let req = JobRequest {
        kind,
        media: MediaRef {
            media_file_id: 0,
            path,
        },
        priority: None,
        force: false,
    };
    Ok(Lease {
        req,
        input_token: token,
        stage,
    })
}

fn error_result(worker: &str, attempt: u32, e: &str) -> JobResultRequest {
    let (class, message) = JobErrorClass::from_message(e);
    JobResultRequest {
        worker_id: worker.into(),
        attempt,
        ok: false,
        out_size: 0.0,
        out_sha256: None,
        out_info: None,
        error: Some(JobError {
            class,
            message: message.into(),
            stderr_tail: None,
        }),
        level: None,
        copy_reason: None,
        sampled_savings_pct: None,
        savings_pct: None,
        ssim: None,
        nothing_to_do: false,
        separate: None,
        analysis: None,
    }
}

/// The result of an ended job: the optimization's output facts, or its `<class>: <message>` error.
fn result_request(
    worker: &str,
    attempt: u32,
    snap: &JobSnapshot,
    stems: &[StemUpload],
) -> JobResultRequest {
    let ok = |out_size, out_sha256, out_info| JobResultRequest {
        worker_id: worker.into(),
        attempt,
        ok: true,
        out_size,
        out_sha256,
        out_info,
        error: None,
        level: None,
        copy_reason: None,
        sampled_savings_pct: None,
        savings_pct: None,
        ssim: None,
        nothing_to_do: false,
        separate: None,
        analysis: None,
    };
    match &snap.result {
        Some(JobResult::Optimize { optimize }) => optimize_result(worker, attempt, optimize),
        Some(JobResult::Verify { .. }) => ok(0.0, None, None),
        Some(JobResult::Separate { separate }) => JobResultRequest {
            separate: Some(SeparateOutput {
                model: separate.model.clone(),
                model_version: separate.model_version.clone(),
                provider: separate.provider.clone(),
                duration_seconds: separate.duration_seconds,
                revision: separate.revision,
                stems: stems.to_vec(),
            }),
            ..ok(0.0, None, None)
        },
        Some(
            r @ (JobResult::Sprite { .. }
            | JobResult::Fingerprint { .. }
            | JobResult::SubtitleOcr { .. }),
        ) => {
            let sheet = stems.first();
            JobResultRequest {
                analysis: Some(r.clone()),
                ..ok(
                    sheet.map_or(0.0, |s| s.size),
                    sheet.map(|s| s.sha256.clone()),
                    None,
                )
            }
        }
        _ => error_result(
            worker,
            attempt,
            snap.error
                .as_deref()
                .unwrap_or("engine: the job ended without a result"),
        ),
    }
}

/// The flat result of an `Optimize` that succeeded, for an output and a no-work copy alike.
pub(crate) fn optimize_result(worker: &str, attempt: u32, o: &OptimizeMeta) -> JobResultRequest {
    let (out_size, out_sha256, out_info) = if o.nothing_to_do {
        (0.0, None, None)
    } else {
        (
            o.out_size,
            Some(o.out_sha256.clone()),
            Some(o.out_info.clone()),
        )
    };
    JobResultRequest {
        worker_id: worker.into(),
        attempt,
        ok: true,
        out_size,
        out_sha256,
        out_info,
        error: None,
        level: Some(o.level),
        copy_reason: o.copy_reason.clone(),
        sampled_savings_pct: o.sampled_savings_pct,
        savings_pct: o.savings_pct,
        ssim: o.ssim,
        nothing_to_do: o.nothing_to_do,
        separate: None,
        analysis: None,
    }
}

/// A finished output the host will never read: the lease was lost.
fn remove_staged(snap: &JobSnapshot) {
    match &snap.result {
        Some(JobResult::Optimize { optimize }) => {
            let _ = std::fs::remove_file(PathBuf::from(&optimize.staged_path));
        }
        Some(JobResult::Separate { separate }) => {
            for (_, path) in stem_files(separate) {
                let _ = std::fs::remove_file(path);
            }
        }
        _ => {}
    }
}

/// The stems a `Separate` wrote, by their `STEM_NAMES`.
fn stem_files(s: &SeparateMeta) -> Vec<(&'static str, PathBuf)> {
    [&s.vocals, &s.instrumental, &s.guide]
        .into_iter()
        .zip(STEM_NAMES)
        .filter_map(|(f, name)| Some((name, PathBuf::from(&f.as_ref()?.path))))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fliks_engine_core::api::{JobPriority, MediaInfo, OptimizeLevel, OptimizeMeta, StemFile};

    #[test]
    fn the_host_limit_wins_over_the_declared_one() {
        let device = WorkerDevice {
            id: "gpu0".into(),
            name: None,
            encoders: vec![],
            decoders: vec![],
            max_jobs: 1,
            pause: fliks_engine_core::api::PauseMode::Suspend,
            budget: None,
        };
        let mut s = default_settings();
        assert_eq!(device_limit(&s, &device), 1);
        s.device_max_jobs.insert("gpu1".into(), 5);
        assert_eq!(device_limit(&s, &device), 1);
        s.device_max_jobs.insert("gpu0".into(), 3);
        assert_eq!(device_limit(&s, &device), 3);
    }

    #[tokio::test]
    async fn the_client_accepts_an_https_url() {
        let req = Request::get("https://127.0.0.1:1/")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let err = http_client::client().request(req).await.unwrap_err();
        assert!(
            !format!("{err:?}").contains("scheme is not http"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn an_upload_resumes_from_the_offset_the_host_holds() {
        use axum::{Router, extract::State, http::HeaderMap, response::IntoResponse, routing::put};
        let held = Arc::new(Mutex::new(b"abc".to_vec()));
        async fn chunk(
            State(held): State<Arc<Mutex<Vec<u8>>>>,
            h: HeaderMap,
            body: Bytes,
        ) -> axum::response::Response {
            let off: usize = h[HEADER_UPLOAD_OFFSET].to_str().unwrap().parse().unwrap();
            let mut g = held.lock().unwrap();
            if off != g.len() {
                let ack = format!(r#"{{"receivedBytes":{}}}"#, g.len());
                return (StatusCode::CONFLICT, ack).into_response();
            }
            g.extend_from_slice(&body);
            StatusCode::OK.into_response()
        }
        let app = Router::new()
            .route("/engine/jobs/{id}/output", put(chunk))
            .with_state(held.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let hw = crate::hw::Hw::new(Arc::new(|_| Box::pin(async { unreachable!() })));
        let rt = Runtime::new(hw, crate::cache::Cache::from_env(), "ffmpeg".into());
        let w = Worker {
            rt,
            host: Host { url, token: None },
            instance: "w".into(),
            client: http_client::client(),
            held: Mutex::new(HashMap::new()),
            update: Mutex::new(None),
            settings: Mutex::new(WorkerSettings {
                upload_chunk_bytes: 4,
                ..default_settings()
            }),
        };
        let dir = std::env::temp_dir().join(format!("fliks-up-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let staged = dir.join(".out");
        std::fs::write(&staged, b"abcdefghij").unwrap();
        let meta = OptimizeMeta {
            staged_path: staged.to_string_lossy().into_owned(),
            out_size: 10.0,
            out_sha256: "ab".into(),
            out_info: MediaInfo::default(),
            level: OptimizeLevel::Remux,
            copy_reason: None,
            nothing_to_do: false,
            sampled_savings_pct: None,
            savings_pct: None,
            ssim: None,
        };
        let done = JobResult::Optimize {
            optimize: Box::new(meta),
        };
        let snap = snapshot(BgJobState::Done, Some(done), None);
        let mut pulse = Pulse::new(3600);
        assert!(w.upload(1, 1, &snap, None, &mut pulse).await.is_ok());
        assert_eq!(held.lock().unwrap().as_slice(), b"abcdefghij");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_settings_feed_applies_what_the_host_changes() {
        use axum::{Json, Router, response::IntoResponse, routing::post};
        let device = WorkerDevice {
            id: "gpu0".into(),
            name: None,
            encoders: vec![],
            decoders: vec![],
            max_jobs: 1,
            pause: fliks_engine_core::api::PauseMode::Suspend,
            budget: None,
        };
        let mut changed = default_settings();
        changed.device_max_jobs.insert("gpu0".into(), 2);
        let host = changed.clone();
        let app = Router::new().route(
            "/engine/workers/settings",
            post(move |Json(req): Json<WorkerSettingsRequest>| {
                let host = host.clone();
                async move {
                    if req.settings == host {
                        (StatusCode::NOT_FOUND, "unknown worker").into_response()
                    } else {
                        Json(host).into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let hw = crate::hw::Hw::new(Arc::new(|_| Box::pin(async { unreachable!() })));
        let rt = Runtime::new(hw, crate::cache::Cache::from_env(), "ffmpeg".into());
        let w = Arc::new(Worker {
            rt,
            host: Host { url, token: None },
            instance: "w".into(),
            client: http_client::client(),
            held: Mutex::new(HashMap::new()),
            update: Mutex::new(None),
            settings: Mutex::new(default_settings()),
        });
        tokio::time::timeout(
            Duration::from_secs(10),
            w.clone().settings_loop(vec![device.clone()]),
        )
        .await
        .expect("the feed returns once the host forgets the worker");
        assert_eq!(w.setting(|s| device_limit(s, &device)), 2);
    }

    fn idle_worker(url: &str) -> Arc<Worker> {
        let hw = crate::hw::Hw::new(Arc::new(|_| Box::pin(async { unreachable!() })));
        let rt = Runtime::new(hw, crate::cache::Cache::from_env(), "ffmpeg".into());
        Arc::new(Worker {
            rt,
            host: Host {
                url: url.into(),
                token: None,
            },
            instance: "w".into(),
            client: http_client::client(),
            held: Mutex::new(HashMap::new()),
            update: Mutex::new(None),
            settings: Mutex::new(default_settings()),
        })
    }

    #[tokio::test]
    async fn a_finished_attempt_leaves_a_newer_one_held_and_a_new_lease_drops_the_old() {
        let w = idle_worker("http://127.0.0.1:1");
        let req = |path: &str| -> JobRequest {
            let mut r: JobRequest = serde_json::from_value(serde_json::json!({
                "kind": { "type": "Verify", "payload": { "info": { "video": [], "audio": [], "subtitles": [] } } },
                "media": { "mediaFileId": 0, "path": path }
            }))
            .unwrap();
            if let JobKind::Verify { payload } = &mut r.kind {
                payload.info.video.push(Default::default());
            }
            r
        };
        let hold = |attempt: u32| {
            let job = jobs::submit_leased(
                &w.rt,
                Lease {
                    req: req("/nonexistent/a.mkv"),
                    input_token: None,
                    stage: None,
                },
                Lane::cpu(),
                &format!("lease:5:{attempt}"),
            )
            .unwrap();
            let dropped = Arc::new(AtomicBool::new(false));
            let held = Held {
                attempt,
                device: CPU_DEVICE.into(),
                job,
                dropped: dropped.clone(),
            };
            w.held.locked().insert(5, held);
            dropped
        };
        let _old = hold(1);
        let newer = hold(2);
        w.release(5, 1);
        assert_eq!(w.held.locked().get(&5).map(|h| h.attempt), Some(2));
        w.drop_job(5).await;
        assert!(newer.load(Relaxed) && w.held.locked().is_empty());
    }

    #[tokio::test]
    async fn a_result_retry_heartbeats_to_keep_the_lease() {
        use axum::{Router, extract::State, routing::post};
        #[derive(Clone, Default)]
        struct Seen {
            results: Arc<Mutex<u32>>,
            beats: Arc<Mutex<u32>>,
        }
        async fn result(State(s): State<Seen>) -> StatusCode {
            let mut n = s.results.lock().unwrap();
            *n += 1;
            if *n < 2 {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::OK
            }
        }
        async fn beat(State(s): State<Seen>) -> axum::Json<serde_json::Value> {
            *s.beats.lock().unwrap() += 1;
            axum::Json(serde_json::json!({ "leaseUntil": 1, "cancel": false }))
        }
        let seen = Seen::default();
        let app = Router::new()
            .route("/engine/jobs/{id}/result", post(result))
            .route("/engine/jobs/{id}/heartbeat", post(beat))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let w = idle_worker(&url);
        let body = error_result("w", 1, "engine: x");
        let mut pulse = Pulse::new(1);
        let tail = (&mut pulse, None);
        assert!(w.deliver((1, 1), body, &AtomicBool::new(false), tail).await);
        assert_eq!(*seen.results.lock().unwrap(), 2);
        assert!(
            *seen.beats.lock().unwrap() >= 3,
            "beats during the 5 s backoff"
        );
    }

    #[tokio::test]
    async fn an_unanswered_heartbeat_never_ends_the_job() {
        let w = idle_worker("http://127.0.0.1:1");
        let mut pulse = Pulse::new(0);
        for _ in 0..3 {
            pulse.next = Instant::now();
            assert!(!w.pulse(1, 1, &mut pulse, 0.5, None, None).await);
        }
    }

    #[tokio::test]
    async fn a_not_ready_device_sends_not_ready_and_no_plain_lease() {
        use axum::{Json, Router, extract::State, routing::post};
        type Seen = Arc<Mutex<Vec<serde_json::Value>>>;
        async fn lease(State(seen): State<Seen>, Json(b): Json<serde_json::Value>) -> StatusCode {
            seen.lock().unwrap().push(b);
            StatusCode::NO_CONTENT
        }
        let seen = Seen::default();
        let app = Router::new()
            .route("/engine/jobs/lease", post(lease))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let w = idle_worker(&url);
        w.rt.slots.set_held(true, false);
        let device = WorkerDevice {
            id: CPU_DEVICE.into(),
            name: None,
            encoders: vec![],
            decoders: vec![],
            max_jobs: 1,
            pause: fliks_engine_core::api::PauseMode::Suspend,
            budget: None,
        };
        let task = tokio::spawn(w.clone().lease_loop(device));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        w.rt.slots.set_held(false, false);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        task.abort();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0]["notReady"], "session", "{seen:?}");
        assert!(seen[1..].iter().all(|b| b.get("notReady").is_none()));
        assert_eq!(
            seen.iter().filter(|b| b.get("notReady").is_some()).count(),
            1
        );
    }

    fn answer(status: u16, body: &str) -> Result<Answer, String> {
        Ok(Answer {
            status: StatusCode::from_u16(status).unwrap(),
            body: Bytes::from(body.to_string()),
        })
    }

    #[test]
    fn a_client_error_or_a_cancel_stops_the_job() {
        let ok = r#"{"leaseUntil":1,"cancel":false}"#;
        assert_eq!(beat(&answer(200, ok)), Beat::Renewed);
        assert_eq!(beat(&answer(409, "")), Beat::Fenced);
        assert_eq!(
            beat(&answer(200, r#"{"leaseUntil":1,"cancel":true}"#)),
            Beat::Fenced
        );
        assert_eq!(beat(&answer(503, "")), Beat::Unanswered);
        assert_eq!(beat(&answer(401, "")), Beat::Fenced);
        assert_eq!(beat(&answer(408, "")), Beat::Unanswered);
        assert_eq!(beat(&answer(429, "")), Beat::Unanswered);
        assert_eq!(beat(&answer(404, "gone")), Beat::Fenced);
        assert_eq!(beat(&answer(404, "unknown worker")), Beat::Unanswered);
        assert_eq!(beat(&Err("connection refused".into())), Beat::Unanswered);
    }

    #[test]
    fn a_path_input_url_is_read_from_the_worker_url_with_its_prefix() {
        let on = |host: &str, u: &str| input_url_on(host, u.into());
        assert_eq!(
            on("https://h/fliks/", "/api/stream/5?download=1").unwrap(),
            "https://h/fliks/api/stream/5?download=1"
        );
        assert_eq!(on("http://h", "https://p/x").unwrap(), "https://p/x");
        assert!(
            on("http://h", "api/stream/5")
                .unwrap_err()
                .starts_with("access:")
        );
    }

    #[test]
    fn a_404_unknown_worker_asks_for_a_new_hello() {
        assert!(unknown_worker(&answer(404, "unknown worker").unwrap()));
        assert!(!unknown_worker(&answer(404, "no such job").unwrap()));
        assert!(!unknown_worker(&answer(409, "unknown worker").unwrap()));
    }

    #[test]
    fn a_finished_output_of_a_fenced_job_is_removed() {
        let dir = std::env::temp_dir().join(format!("fliks-fenced-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let staged = dir.join(".stage");
        std::fs::write(&staged, b"x").unwrap();
        let meta = OptimizeMeta {
            staged_path: staged.to_string_lossy().into_owned(),
            out_size: 1.0,
            out_sha256: "ab".into(),
            out_info: MediaInfo::default(),
            level: OptimizeLevel::Remux,
            copy_reason: None,
            nothing_to_do: false,
            sampled_savings_pct: None,
            savings_pct: None,
            ssim: None,
        };
        let done = JobResult::Optimize {
            optimize: Box::new(meta),
        };
        remove_staged(&snapshot(BgJobState::Done, Some(done), None));
        assert!(!staged.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn snapshot(state: BgJobState, result: Option<JobResult>, error: Option<&str>) -> JobSnapshot {
        JobSnapshot {
            job_id: "j".into(),
            kind: "Optimize".into(),
            media_file_id: 0,
            priority: JobPriority::Normal,
            state,
            pct: 100.0,
            created_ms: 0.0,
            started_ms: None,
            ended_ms: None,
            result,
            error: error.map(String::from),
            device: None,
            pause_reason: None,
        }
    }

    #[test]
    fn a_failed_job_reports_its_error_class() {
        let snap = snapshot(BgJobState::Failed, None, Some("nospace: 10 bytes free"));
        let r = result_request("w", 3, &snap, &[]);
        let e = r.error.expect("error");
        assert!(!r.ok && r.attempt == 3);
        assert_eq!(
            (e.class, e.message.as_str()),
            (JobErrorClass::Nospace, "10 bytes free")
        );
        let plain = result_request(
            "w",
            1,
            &snapshot(BgJobState::Failed, None, Some("boom")),
            &[],
        );
        assert_eq!(plain.error.unwrap().class, JobErrorClass::Engine);
    }

    #[test]
    fn both_optimize_outcomes_keep_the_flat_result_shape() {
        let info = MediaInfo {
            duration_seconds: Some(60.0),
            ..MediaInfo::default()
        };
        let meta = |nothing_to_do| OptimizeMeta {
            staged_path: "/m/.s".into(),
            out_size: 12.0,
            out_sha256: "ab".into(),
            out_info: info.clone(),
            level: OptimizeLevel::Remux,
            copy_reason: Some("low_savings".into()),
            nothing_to_do,
            sampled_savings_pct: Some(30.0),
            savings_pct: Some(25.0),
            ssim: Some(0.99),
        };
        let measures = serde_json::json!({
            "workerId": "w", "attempt": 1, "ok": true, "level": "remux",
            "copyReason": "low_savings",
            "sampledSavingsPct": 30.0, "savingsPct": 25.0, "ssim": 0.99,
        });
        let with = |extra: serde_json::Value| {
            let mut v = measures.clone();
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            v
        };
        let output = with(serde_json::json!({
            "outSize": 12.0, "outSha256": "ab", "outInfo": serde_json::to_value(&info).unwrap(),
        }));
        let no_work = with(serde_json::json!({ "outSize": 0.0, "nothingToDo": true }));
        for (nothing_to_do, wire) in [(false, output), (true, no_work)] {
            let m = meta(nothing_to_do);
            let back: OptimizeMeta =
                serde_json::from_value(serde_json::to_value(&m).unwrap()).unwrap();
            assert_eq!(back, m);
            let done = JobResult::Optimize {
                optimize: Box::new(m),
            };
            let r = result_request("w", 1, &snapshot(BgJobState::Done, Some(done), None), &[]);
            let v = serde_json::to_value(&r).unwrap();
            assert_eq!(v, wire, "nothingToDo {nothing_to_do}");
            assert_eq!(serde_json::from_value::<JobResultRequest>(v).unwrap(), r);
        }
    }

    fn separate_lease(input_path: Option<&str>, input_url: Option<&str>) -> LeasedJob {
        let kind = JobKind::Separate {
            info: MediaInfo::default(),
            model: Some("m".into()),
            vocals: None,
            instrumental: None,
            guide: None,
            guide_vocals_gain: None,
            bitrate_kbps: None,
            providers: None,
            model_version: Some("2".into()),
        };
        serde_json::from_value(serde_json::json!({
            "id": 7, "attempt": 2, "leaseS": 60, "kind": kind,
            "inputPath": input_path, "inputUrl": input_url, "inputToken": "tk"
        }))
        .unwrap()
    }

    #[test]
    fn a_separate_lease_stages_its_stems_and_keeps_the_token_for_a_url_only() {
        let cache = crate::cache::Cache::from_env();
        let stem = |name: &str| {
            cache
                .remote_staged(format!("7-2-{name}"))
                .to_string_lossy()
                .into_owned()
        };
        let Lease {
            req: by_path,
            input_token: path_token,
            ..
        } = request(separate_lease(Some("/m/a.flac"), None), &cache, "http://h").unwrap();
        let JobKind::Separate {
            vocals,
            instrumental,
            guide,
            model_version,
            ..
        } = by_path.kind
        else {
            panic!("not a separate job");
        };
        assert_eq!(by_path.media.path, "/m/a.flac");
        assert_eq!(
            (vocals, instrumental, guide),
            (
                Some(stem("vocals")),
                Some(stem("instrumental")),
                Some(stem("guide"))
            )
        );
        assert_eq!((path_token, model_version), (None, Some("2".into())));
        let Lease {
            req: by_url,
            input_token: url_token,
            ..
        } = request(separate_lease(None, Some("http://h/i")), &cache, "http://h").unwrap();
        assert_eq!(
            (by_url.media.path.as_str(), url_token.as_deref()),
            ("http://h/i", Some("tk"))
        );
        let none = request(separate_lease(None, None), &cache, "http://h")
            .err()
            .unwrap();
        assert!(none.starts_with("access: "), "{none}");
    }

    fn analysis_lease(kind: serde_json::Value, path: Option<&str>) -> LeasedJob {
        let url = path.is_none().then_some("/api/stream/3?download=1");
        serde_json::from_value(serde_json::json!({
            "id": 7, "attempt": 2, "leaseS": 60, "kind": kind,
            "inputPath": path, "inputUrl": url, "inputToken": "tk"
        }))
        .unwrap()
    }

    #[test]
    fn an_analysis_lease_keeps_its_token_apart_and_stages_only_a_sprite() {
        let cache = Cache::new("/c".into(), None);
        let info = serde_json::json!({ "video": [], "audio": [], "subtitles": [] });
        let sprite = serde_json::json!({ "type": "Sprite", "info": info });
        let l = request(analysis_lease(sprite.clone(), None), &cache, "http://h").unwrap();
        assert_eq!(l.req.media.path, "http://h/api/stream/3?download=1");
        assert_eq!(l.input_token.as_deref(), Some("tk"));
        assert_eq!(l.stage, Some(cache.remote_staged("7-2-sprite")));
        let l = request(analysis_lease(sprite, Some("/m/a.mkv")), &cache, "http://h").unwrap();
        assert_eq!(
            (l.req.media.path.as_str(), l.input_token),
            ("/m/a.mkv", None)
        );
        let ocr = serde_json::json!({ "type": "SubtitleOcr", "info": info, "streamIndex": 2 });
        let l = request(analysis_lease(ocr, None), &cache, "http://h").unwrap();
        assert_eq!((l.input_token.as_deref(), l.stage), (Some("tk"), None));
    }

    #[test]
    fn an_analysis_result_carries_its_data_and_the_sheet_upload() {
        let ocr = JobResult::SubtitleOcr { srt: "1".into() };
        let snap = snapshot(BgJobState::Done, Some(ocr.clone()), None);
        let r = result_request("w", 1, &snap, &[]);
        assert!(r.ok && r.out_sha256.is_none());
        assert_eq!(r.analysis, Some(ocr));
        let sprite = JobResult::Sprite {
            sprite: fliks_engine_core::api::SpriteMeta {
                interval: 5,
                columns: 10,
                thumb_width: 160,
                thumb_height: 90,
                count: 12,
            },
        };
        let sheet = StemUpload {
            name: SPRITE_NAME.into(),
            size: 9.0,
            sha256: "ab".into(),
        };
        let snap = snapshot(BgJobState::Done, Some(sprite), None);
        let r = result_request("w", 1, &snap, &[sheet]);
        assert_eq!((r.out_size, r.out_sha256.as_deref()), (9.0, Some("ab")));
    }

    #[test]
    fn a_separated_job_reports_its_stems_and_leaves_no_output_size() {
        let file = |p: &str| StemFile {
            path: p.into(),
            bytes: 3.0,
        };
        let snap = snapshot(
            BgJobState::Done,
            Some(JobResult::Separate {
                separate: SeparateMeta {
                    model: "m".into(),
                    model_version: "2".into(),
                    provider: "cpu".into(),
                    vocals: Some(file("/v")),
                    instrumental: Some(file("/i")),
                    guide: Some(file("/g")),
                    duration_seconds: 1.5,
                    revision: 2,
                },
            }),
            None,
        );
        let stems = [StemUpload {
            name: "vocals".into(),
            size: 3.0,
            sha256: "ab".into(),
        }];
        let r = result_request("w", 1, &snap, &stems);
        let s = r.separate.expect("separate");
        assert!(r.ok && r.out_size == 0.0 && r.out_sha256.is_none());
        assert_eq!(
            (
                s.model_version.as_str(),
                s.provider.as_str(),
                s.duration_seconds
            ),
            ("2", "cpu", 1.5)
        );
        assert_eq!(s.stems, stems);
        assert_eq!(
            stem_files(&SeparateMeta {
                vocals: None,
                ..match &snap.result {
                    Some(JobResult::Separate { separate }) => separate.clone(),
                    _ => unreachable!(),
                }
            })
            .len(),
            2
        );
    }

    #[tokio::test]
    async fn two_named_uploads_land_in_two_buffers() {
        use axum::{
            Router,
            extract::{Query, State},
            response::IntoResponse,
            routing::put,
        };
        type Held = Arc<Mutex<HashMap<String, Vec<u8>>>>;
        async fn chunk(
            State(held): State<Held>,
            Query(q): Query<HashMap<String, String>>,
            body: Bytes,
        ) -> axum::response::Response {
            let name = q.get("name").cloned().unwrap_or_default();
            held.lock()
                .unwrap()
                .entry(name)
                .or_default()
                .extend_from_slice(&body);
            StatusCode::OK.into_response()
        }
        let held: Held = Arc::default();
        let app = Router::new()
            .route("/engine/jobs/{id}/output", put(chunk))
            .with_state(held.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let hw = crate::hw::Hw::new(Arc::new(|_| Box::pin(async { unreachable!() })));
        let rt = Runtime::new(hw, crate::cache::Cache::from_env(), "ffmpeg".into());
        let w = Worker {
            rt,
            host: Host { url, token: None },
            instance: "w".into(),
            client: http_client::client(),
            held: Mutex::new(HashMap::new()),
            update: Mutex::new(None),
            settings: Mutex::new(WorkerSettings {
                upload_chunk_bytes: 4,
                ..default_settings()
            }),
        };
        let dir = std::env::temp_dir().join(format!("fliks-stems-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut files = Vec::new();
        for (name, body) in [("v", "vocals-data"), ("i", "instr"), ("g", "guide-bytes")] {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            files.push(Some(StemFile {
                path: p.to_string_lossy().into_owned(),
                bytes: body.len() as f64,
            }));
        }
        let snap = snapshot(
            BgJobState::Done,
            Some(JobResult::Separate {
                separate: SeparateMeta {
                    model: "m".into(),
                    model_version: "2".into(),
                    provider: "cpu".into(),
                    vocals: files[0].clone(),
                    instrumental: files[1].clone(),
                    guide: files[2].clone(),
                    duration_seconds: 1.0,
                    revision: 2,
                },
            }),
            None,
        );
        let mut pulse = Pulse::new(3600);
        let stems = w.upload(1, 1, &snap, None, &mut pulse).await.ok().unwrap();
        let held = held.lock().unwrap();
        assert_eq!(held["vocals"], b"vocals-data");
        assert_eq!(held["instrumental"], b"instr");
        assert_eq!(held["guide"], b"guide-bytes");
        assert_eq!(stems.len(), 3);
        assert_eq!(stems[1].size, 5.0);
        assert_eq!(stems[1].sha256.len(), 64);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
