//! Node self-update: a node follows the engine version of its front. It downloads the release the
//! host offered at hello, verifies it, swaps its executable and exits 75; the new process finishes
//! the swap of `tools/` and `karaoke/` and rolls back after 3 crashing starts.
//! Spec: `docs/spec/nodes.md` P18, P21.
use crate::http_client::{self, Client, Fetch, STALL};
use crate::lock::Locked;
use fliks_engine_core::api::{
    NodeUpdate, NodeUpdateState, UpdateUnavailable, WorkerPack, WorkerUpdate,
};
use http_body_util::BodyExt;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

/// Exit code after a swap or a rollback: the service manager starts the process again.
pub const EXIT_RESTART: u8 = 75;
const RELEASES: &str = "https://github.com/fliks-app/engine/releases/download";
const PENDING: &str = "update-pending";
const FAILED: &str = "update-failed";
const STAGED: &str = "update-staged";
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);
const TAR_TIMEOUT: Duration = Duration::from_secs(900);
const MAX_BACKOFF: Duration = Duration::from_secs(600);
/// The 3rd start within this window of an update that never got to a hello rolls it back.
const START_WINDOW_MS: i64 = 120_000;
const MAX_STARTS: usize = 3;
/// A `.sha256` asset is one line.
const DIGEST_FILE_MAX: usize = 4096;

/// What the update depends on, read once from the process; tests replace it.
#[derive(Debug, Clone)]
pub struct Env {
    pub exe: PathBuf,
    /// The version of this binary.
    pub version: String,
    /// The compile target; `None` on a target no release is built for.
    pub platform: Option<&'static str>,
    pub container: bool,
    pub opted_out: bool,
    /// Release downloads are `<releases>/v<version>/<asset>`.
    pub releases: String,
    /// First retry delay of a network failure (doubles up to 10 minutes).
    pub backoff: Duration,
}

impl Env {
    pub fn from_process() -> Self {
        let var = |k: &str| std::env::var(k).unwrap_or_default();
        Self {
            exe: std::env::current_exe().unwrap_or_default(),
            version: env!("CARGO_PKG_VERSION").into(),
            platform: platform(),
            container: var("FLIKS_IN_CONTAINER") == "1",
            opted_out: var("FLIKS_NODE_SELF_UPDATE").eq_ignore_ascii_case("false"),
            releases: RELEASES.into(),
            backoff: Duration::from_secs(30),
        }
    }

    fn dir(&self) -> &Path {
        self.exe.parent().unwrap_or(Path::new("."))
    }

    fn exe_name(&self) -> String {
        self.exe
            .file_name()
            .map_or_else(|| "fliks-engine".into(), |n| n.to_string_lossy().into())
    }

    fn sibling(&self, suffix: &str) -> PathBuf {
        self.dir().join(format!("{}{suffix}", self.exe_name()))
    }

    /// The parts of the release unit sitting next to the executable.
    fn pack(&self) -> Vec<WorkerPack> {
        // Only the darwin and windows releases ship packs: a directory next to a Linux binary is the operator's.
        if !self
            .platform
            .is_some_and(|p| p.starts_with("darwin") || p.starts_with("windows"))
        {
            return vec![];
        }
        [WorkerPack::Tools, WorkerPack::Karaoke]
            .into_iter()
            .filter(|p| self.dir().join(part_dir(*p)).is_dir())
            .collect()
    }
}

/// The compile target as the release names it.
pub const fn platform() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("linux-x64")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("linux-arm64")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("darwin-arm64")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("windows-x64")
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        Some("windows-arm64")
    } else {
        None
    }
}

fn part_dir(p: WorkerPack) -> &'static str {
    match p {
        WorkerPack::Tools => "tools",
        WorkerPack::Karaoke => "karaoke",
    }
}

/// `1.2.3` and nothing else: the version is part of every URL and file name.
pub fn valid_version(v: &str) -> bool {
    let mut parts = v.split('.');
    let digits = |p: Option<&str>| {
        p.is_some_and(|p| !p.is_empty() && p.len() <= 9 && p.bytes().all(|b| b.is_ascii_digit()))
    };
    digits(parts.next()) && digits(parts.next()) && digits(parts.next()) && parts.next().is_none()
}

/// The marker of a swap in progress, next to the executable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    from: String,
    to: String,
    staged: Vec<WorkerPack>,
    /// Unix ms of each start of the new binary.
    starts: Vec<i64>,
}

/// The release unit, verified and staged next to the executable.
#[derive(Debug)]
pub struct Staged {
    version: String,
    exe: PathBuf,
    parts: Vec<WorkerPack>,
}

enum Failure {
    /// Network or disk trouble: asked again after a backoff.
    Retry(String),
    /// The release refused the file (404, a redirect to http): asked again, shown as `no_artefact`.
    Missing(String),
    /// Retrying cannot fix it: the version is recorded in `update-failed`.
    Integrity(String),
    /// The offer lacks a digest for a part this node holds.
    Unavailable,
}

fn retry(f: Fetch) -> Failure {
    match f {
        Fetch::Broken(e) => Failure::Retry(e),
        Fetch::Bad(e) => Failure::Missing(e),
    }
}

/// Update state of this engine: what `GET /v1/node` reports and the restart request.
pub struct State {
    env: Mutex<Env>,
    status: Mutex<Option<NodeUpdate>>,
    restart: Notify,
    restarting: AtomicBool,
    confirmed: AtomicBool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            env: Mutex::new(Env::from_process()),
            status: Mutex::new(None),
            restart: Notify::new(),
            restarting: AtomicBool::new(false),
            confirmed: AtomicBool::new(false),
        }
    }
}

impl State {
    #[doc(hidden)]
    pub fn set_env(&self, env: Env) {
        *self.env.locked() = env;
    }

    fn env(&self) -> Env {
        self.env.locked().clone()
    }

    pub fn status(&self) -> Option<NodeUpdate> {
        self.status.locked().clone()
    }

    fn set(&self, target: &str, state: NodeUpdateState, reason: Option<&str>) {
        *self.status.locked() = Some(NodeUpdate {
            target: target.into(),
            state,
            reason: reason.map(Into::into),
        });
    }

    /// The `platform` and `pack` of the hello.
    pub fn hello_fields(&self) -> (Option<String>, Option<Vec<WorkerPack>>) {
        let env = self.env();
        let platform = env.platform.map(Into::into);
        let pack = platform.is_some().then(|| env.pack());
        (platform, pack)
    }

    /// Completes once a swap asks the process to exit with `EXIT_RESTART`.
    pub async fn restart_requested(&self) {
        self.restart.notified().await;
    }

    pub fn restarting(&self) -> bool {
        self.restarting.load(SeqCst)
    }

    /// What a hello answer means: the release to work on, if any. No offer clears the status; a
    /// target that is not a plain version, or this binary's own, is no offer.
    pub fn accept(
        &self,
        offer: Option<&WorkerUpdate>,
        unavailable: Option<UpdateUnavailable>,
    ) -> Option<WorkerUpdate> {
        let own = self.env().version;
        match (offer, unavailable) {
            (Some(u), _) if !valid_version(&u.version) => {
                tracing::warn!(
                    "self-update: offer ignored, {:?} is not a version",
                    u.version
                );
            }
            (Some(u), _) if u.version == own => {}
            (Some(u), _) => return Some(u.clone()),
            (None, Some(why)) => {
                let reason = match why {
                    UpdateUnavailable::FrontVersionUnpinned => "front_version_unpinned",
                    UpdateUnavailable::NoArtefact => "no_artefact",
                };
                self.set("", NodeUpdateState::Unavailable, Some(reason));
                return None;
            }
            (None, None) => {}
        }
        *self.status.locked() = None;
        None
    }

    /// Downloads, verifies and stages `offer`; `None` when it ends in a state the status shows.
    /// Network failures retry until it is done or the task is replaced.
    pub async fn prepare(&self, cache: &Path, offer: &WorkerUpdate) -> Option<Staged> {
        let env = self.env();
        let target = offer.version.as_str();
        if let Some((state, reason)) = refusal(&env, target) {
            let next = NodeUpdate {
                target: target.into(),
                state,
                reason: reason.map(Into::into),
            };
            if self.status.locked().as_ref() != Some(&next) {
                tracing::warn!("self-update to {target} not attempted: {state:?} {reason:?}");
            }
            *self.status.locked() = Some(next);
            return None;
        }
        let mut wait = env.backoff;
        loop {
            self.set(target, NodeUpdateState::Downloading, None);
            match attempt(&env, cache, offer).await {
                Ok(staged) => return Some(staged),
                Err(f @ (Failure::Retry(_) | Failure::Missing(_))) => {
                    let (Failure::Retry(e) | Failure::Missing(e)) = &f else {
                        unreachable!()
                    };
                    tracing::warn!("self-update to {target}: {e}; retrying in {wait:?}");
                    if matches!(f, Failure::Missing(_)) {
                        self.set(target, NodeUpdateState::Unavailable, Some("no_artefact"));
                    }
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(MAX_BACKOFF);
                }
                Err(Failure::Integrity(e)) => {
                    tracing::error!("self-update to {target} refused: {e}");
                    self.failed(&env, cache, target);
                    return None;
                }
                Err(Failure::Unavailable) => {
                    self.set(target, NodeUpdateState::Unavailable, Some("no_artefact"));
                    return None;
                }
            }
        }
    }

    /// The front shows a failed update from the state alone: no reason.
    fn failed(&self, env: &Env, cache: &Path, target: &str) {
        if let Err(e) = std::fs::write(env.dir().join(FAILED), target) {
            tracing::warn!("self-update: cannot record the failure: {e}");
        }
        remove_any(&env.dir().join(STAGED));
        remove_any(&cache.join("update").join(target));
        self.set(target, NodeUpdateState::Failed, None);
    }

    /// Swaps the executable and asks the process to exit; a swap that fails is a failed update.
    pub fn swap_and_restart(&self, cache: &Path, staged: &Staged) {
        let env = self.env();
        match swap(&env, staged) {
            Ok(()) => {
                tracing::info!("self-update to {}: swapped, restarting", staged.version);
                self.restarting.store(true, SeqCst);
                self.restart.notify_one();
            }
            Err(e) => {
                tracing::error!("self-update to {}: the swap failed: {e}", staged.version);
                self.failed(&env, cache, &staged.version);
            }
        }
    }

    /// The first successful hello of a node that went through a swap: the old files go.
    pub async fn confirm(&self) {
        if self.confirmed.swap(true, SeqCst) {
            return;
        }
        let env = self.env();
        let _ = tokio::task::spawn_blocking(move || {
            let Some(m) = read_pending(&env).filter(|m| m.to == env.version) else {
                return;
            };
            for p in &m.staged {
                remove_any(&env.dir().join(format!("{}.old", part_dir(*p))));
            }
            remove_any(&env.sibling(".old"));
            remove_any(&env.dir().join(STAGED));
            remove_any(&env.dir().join(PENDING));
        })
        .await;
    }
}

/// Why this node does not attempt an update to `target`, checked before any download.
fn refusal(env: &Env, target: &str) -> Option<(NodeUpdateState, Option<&'static str>)> {
    if read_failed(env).is_some_and(|v| v != target) {
        remove_any(&env.dir().join(FAILED));
    }
    if env.container {
        return Some((NodeUpdateState::Off, Some("container")));
    }
    if env.opted_out {
        return Some((NodeUpdateState::Off, Some("opted_out")));
    }
    // No known executable path means no directory to write the swap in.
    if env.exe.as_os_str().is_empty() || !writable(env.dir()) {
        return Some((NodeUpdateState::Off, Some("not_writable")));
    }
    read_failed(env)
        .is_some()
        .then_some((NodeUpdateState::Failed, None))
}

fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".update-probe-{}", std::process::id()));
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

fn read_failed(env: &Env) -> Option<String> {
    let v = std::fs::read_to_string(env.dir().join(FAILED)).ok()?;
    Some(v.trim().to_string())
}

fn read_pending(env: &Env) -> Option<Pending> {
    let bytes = std::fs::read(env.dir().join(PENDING)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_pending(env: &Env, m: &Pending) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(env.dir().join(PENDING))?;
    f.write_all(&serde_json::to_vec(m).map_err(std::io::Error::other)?)?;
    f.sync_all()
}

fn remove_any(p: &Path) {
    let _ = match p.symlink_metadata() {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        Err(_) => Ok(()),
    };
}

fn archive_name(part: WorkerPack, platform: &str) -> String {
    let ext = if platform.starts_with("windows") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("fliks-engine-{}-{platform}.{ext}", part_dir(part))
}

fn asset_url(env: &Env, version: &str, asset: &str) -> String {
    format!("{}/v{version}/{asset}", env.releases.trim_end_matches('/'))
}

fn hex64(s: &str) -> Option<String> {
    let s = s.trim().to_ascii_lowercase();
    (s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())).then_some(s)
}

/// One pass: every file of the unit fetched and verified, then staged.
async fn attempt(env: &Env, cache: &Path, offer: &WorkerUpdate) -> Result<Staged, Failure> {
    let platform = env.platform.ok_or(Failure::Unavailable)?;
    let version = offer.version.as_str();
    let pack = env.pack();
    let work = cache.join("update").join(version);
    // A download of another target is garbage now.
    if let Ok(mut rd) = std::fs::read_dir(work.parent().unwrap_or(cache)) {
        while let Some(Ok(e)) = rd.next() {
            if e.file_name() != version {
                remove_any(&e.path());
            }
        }
    }
    tokio::fs::create_dir_all(&work)
        .await
        .map_err(|e| Failure::Retry(format!("create {}: {e}", work.display())))?;
    let exe_asset = format!(
        "fliks-engine-{platform}{}",
        if platform.starts_with("windows") {
            ".exe"
        } else {
            ""
        }
    );
    let mut assets = vec![(exe_asset.clone(), offer.sha256.clone())];
    for p in &pack {
        let digest = match p {
            WorkerPack::Tools => &offer.tools_sha256,
            WorkerPack::Karaoke => &offer.karaoke_sha256,
        };
        assets.push((
            archive_name(*p, platform),
            digest.clone().ok_or(Failure::Unavailable)?,
        ));
    }
    let client = http_client::client();
    for (name, digest) in &assets {
        let url = asset_url(env, version, name);
        let digest = hex64(digest).ok_or_else(|| {
            Failure::Integrity(format!("the host's digest of {name} is not sha256"))
        })?;
        download(&client, &url, &work.join(name), &digest).await?;
    }
    let staged = stage(env, &work, &exe_asset, &pack, version).await;
    if staged.is_err() {
        remove_any(&env.dir().join(STAGED));
    }
    let staged = staged?;
    remove_any(&work);
    Ok(staged)
}

/// `dest` holds the file at `url` once its sha256 equals `expect` and the release's own `.sha256`.
async fn download(client: &Client, url: &str, dest: &Path, expect: &str) -> Result<(), Failure> {
    let published = release_digest(client, &format!("{url}.sha256")).await?;
    if published != expect {
        return Err(Failure::Integrity(format!(
            "{url}: the release publishes {published}, the host named {expect}"
        )));
    }
    if dest.exists() {
        let path = dest.to_path_buf();
        let have =
            tokio::task::spawn_blocking(move || crate::safe_write::sha256_file(&path, || Ok(())))
                .await
                .ok()
                .and_then(Result::ok);
        if have.as_deref() == Some(expect) {
            return Ok(());
        }
        remove_any(dest);
    }
    let part = dest.with_file_name(format!(
        "{}.{}.part",
        dest.file_name().unwrap_or_default().to_string_lossy(),
        &expect[..16]
    ));
    let io = |e: std::io::Error| Failure::Retry(format!("write {}: {e}", part.display()));
    let (mut hash, got) = http_client::resume(&part, u64::MAX).await;
    let (mut body, partial) = match http_client::open(client, url, got).await {
        Ok(r) => r,
        Err(e) => {
            if let Fetch::Bad(_) = e {
                remove_any(&part);
            }
            return Err(retry(e));
        }
    };
    let mut file = if partial {
        tokio::fs::OpenOptions::new().append(true).open(&part).await
    } else {
        hash = ring::digest::Context::new(&ring::digest::SHA256);
        tokio::fs::File::create(&part).await
    }
    .map_err(io)?;
    loop {
        let frame = tokio::time::timeout(STALL, body.frame())
            .await
            .map_err(|_| Failure::Retry(format!("{url} stalled")))?;
        let Some(frame) = frame else { break };
        let frame = frame.map_err(|e| Failure::Retry(format!("{url}: {e}")))?;
        if let Some(chunk) = frame.data_ref() {
            hash.update(chunk);
            file.write_all(chunk).await.map_err(io)?;
        }
    }
    file.sync_all().await.map_err(io)?;
    drop(file);
    let digest = http_client::hex(hash.finish().as_ref());
    if digest != expect {
        remove_any(&part);
        return Err(Failure::Integrity(format!(
            "{url} hashes to {digest}, expected {expect}"
        )));
    }
    tokio::fs::rename(&part, dest).await.map_err(io)
}

/// The digest a release's `.sha256` asset publishes.
async fn release_digest(client: &Client, url: &str) -> Result<String, Failure> {
    let (mut body, _) = http_client::open(client, url, 0).await.map_err(retry)?;
    let mut text = Vec::new();
    loop {
        let frame = tokio::time::timeout(STALL, body.frame())
            .await
            .map_err(|_| Failure::Retry(format!("{url} stalled")))?;
        let Some(frame) = frame else { break };
        let frame = frame.map_err(|e| Failure::Retry(format!("{url}: {e}")))?;
        if let Some(chunk) = frame.data_ref() {
            text.extend_from_slice(chunk);
        }
        if text.len() > DIGEST_FILE_MAX {
            return Err(Failure::Integrity(format!("{url} is not a digest file")));
        }
    }
    String::from_utf8_lossy(&text)
        .split_whitespace()
        .next()
        .and_then(hex64)
        .ok_or_else(|| Failure::Integrity(format!("{url} does not hold a sha256")))
}

/// Verified downloads into `<exe dir>/update-staged/`: the executable (which must print its
/// version) and the extracted archives, so the swap is a rename on one filesystem.
async fn stage(
    env: &Env,
    work: &Path,
    exe_asset: &str,
    pack: &[WorkerPack],
    version: &str,
) -> Result<Staged, Failure> {
    let stage_dir = env.dir().join(STAGED);
    remove_any(&stage_dir);
    let io = |e: std::io::Error| Failure::Retry(format!("stage: {e}"));
    tokio::fs::create_dir_all(&stage_dir).await.map_err(io)?;
    let exe = stage_dir.join(env.exe_name());
    tokio::fs::copy(work.join(exe_asset), &exe)
        .await
        .map_err(io)?;
    tokio::fs::OpenOptions::new()
        .write(true)
        .open(&exe)
        .await
        .map_err(io)?
        .sync_all()
        .await
        .map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))
            .await
            .map_err(io)?;
    }
    for p in pack {
        let archive = work.join(archive_name(*p, env.platform.unwrap_or_default()));
        // The archive is digest-verified: a listing that fails is a broken archive, not a broken machine.
        let names = tar(&["-tf"], &archive, None).await?;
        let kinds = tar(&["-tvf"], &archive, None).await?;
        let (names, kinds) = (
            names.map_err(Failure::Integrity)?,
            kinds.map_err(Failure::Integrity)?,
        );
        check_entries(*p, &names, &kinds).map_err(Failure::Integrity)?;
        let args = ["--no-same-owner", "--no-same-permissions", "-xf"];
        tar(&args, &archive, Some(&stage_dir))
            .await?
            .map_err(Failure::Retry)?;
        let root = stage_dir.join(part_dir(*p));
        let tree = root.clone();
        tokio::task::spawn_blocking(move || no_links(&tree))
            .await
            .map_err(|e| Failure::Retry(e.to_string()))?
            .map_err(Failure::Integrity)?;
        if !root.is_dir() {
            return Err(Failure::Integrity(format!(
                "the {} archive is empty",
                part_dir(*p)
            )));
        }
    }
    check_version(&exe, version)
        .await
        .map_err(Failure::Integrity)?;
    Ok(Staged {
        version: version.into(),
        exe,
        parts: pack.to_vec(),
    })
}

/// The system `tar` (bsdtar on Windows and macOS). The outer error is a `tar` that did not run
/// or finish (the machine's trouble), the inner one its own complaint.
async fn tar(
    args: &[&str],
    archive: &Path,
    into: Option<&Path>,
) -> Result<Result<String, String>, Failure> {
    let mut cmd = tokio::process::Command::new("tar");
    cmd.args(args).arg(archive).kill_on_drop(true);
    if let Some(dir) = into {
        cmd.arg("-C").arg(dir);
    }
    let out = tokio::time::timeout(TAR_TIMEOUT, cmd.output())
        .await
        .map_err(|_| Failure::Retry("tar timed out".into()))?
        .map_err(|e| Failure::Retry(format!("tar: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Ok(Err(format!("tar {}: {}", args[0], err.trim())));
    }
    Ok(Ok(String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// `names` is `tar -tf`, `kinds` is `tar -tvf`: only files and directories under the part's
/// directory, by a relative path without `..`.
fn check_entries(part: WorkerPack, names: &str, kinds: &str) -> Result<(), String> {
    for name in names.lines().filter(|l| !l.is_empty()) {
        let path = name.replace('\\', "/");
        let mut comps = path.trim_end_matches('/').split('/');
        let first = comps.next().unwrap_or_default();
        if first != part_dir(part) || comps.any(|c| c == ".." || c.is_empty()) {
            return Err(format!(
                "archive entry {name:?} is outside {}/",
                part_dir(part)
            ));
        }
    }
    for line in kinds.lines().filter(|l| !l.is_empty()) {
        if !matches!(line.as_bytes()[0], b'-' | b'd') {
            return Err(format!("archive entry is a link or special file: {line:?}"));
        }
    }
    Ok(())
}

fn no_links(dir: &Path) -> Result<(), String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for e in rd.flatten() {
        let t = e.file_type().map_err(|e| e.to_string())?;
        if t.is_symlink() {
            return Err(format!("{} is a link", e.path().display()));
        }
        if t.is_dir() {
            no_links(&e.path())?;
        }
    }
    Ok(())
}

/// A binary that cannot even say its version never replaces a working one.
async fn check_version(exe: &Path, version: &str) -> Result<(), String> {
    let out = tokio::time::timeout(
        VERSION_TIMEOUT,
        tokio::process::Command::new(exe)
            .arg("--version")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "the staged binary did not answer --version".to_string())?
    .map_err(|e| format!("the staged binary does not run: {e}"))?;
    let said = String::from_utf8_lossy(&out.stdout);
    if said.trim() == format!("fliks-engine {version}") {
        Ok(())
    } else {
        Err(format!(
            "the staged binary says {:?}, not {version}",
            said.trim()
        ))
    }
}

/// The old process swaps its executable only: the marker first, then `<exe>.old`, then the
/// staged binary in. A failed move puts the old executable back.
fn swap(env: &Env, staged: &Staged) -> std::io::Result<()> {
    write_pending(
        env,
        &Pending {
            from: env.version.clone(),
            to: staged.version.clone(),
            staged: staged.parts.clone(),
            starts: vec![],
        },
    )?;
    let old = env.sibling(".old");
    remove_any(&old);
    let moved = std::fs::rename(&env.exe, &old).and_then(|()| {
        std::fs::rename(&staged.exe, &env.exe).inspect_err(|_| {
            let _ = std::fs::rename(&old, &env.exe);
        })
    });
    if moved.is_err() {
        remove_any(&env.dir().join(PENDING));
    }
    moved
}

/// What the first step of a start decided.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Continue,
    /// Exit with `EXIT_RESTART`: the service manager starts the process again.
    Restart,
}

/// First step of a node-mode start, before any config, detection or listener: finishes a swap
/// the old process began, counts the start, and rolls the unit back at the 3rd start within 2
/// minutes. Without a marker, or outside node mode (the caller's check), it does nothing.
pub fn first_step(env: &Env, now_ms: i64) -> Step {
    let Some(mut m) = read_pending(env) else {
        remove_any(&env.dir().join(STAGED));
        return Step::Continue;
    };
    if m.from == env.version {
        tracing::error!("self-update to {} did not take: undone", m.to);
        undo_parts(env, &m);
        record_failure(env, &m.to);
        return Step::Continue;
    }
    if m.to != env.version {
        tracing::warn!("self-update marker for {}: not this binary, dropped", m.to);
        remove_any(&env.dir().join(PENDING));
        return Step::Continue;
    }
    m.starts.push(now_ms);
    let recent = m.starts.len() >= MAX_STARTS
        && m.starts[m.starts.len() - MAX_STARTS] >= now_ms - START_WINDOW_MS;
    if recent {
        tracing::error!(
            "self-update to {}: {MAX_STARTS} starts in a row, rolled back",
            m.to
        );
        roll_back(env, &m);
        return Step::Restart;
    }
    let keep = m.starts.len().saturating_sub(MAX_STARTS);
    m.starts.drain(..keep);
    if let Err(e) = write_pending(env, &m) {
        tracing::warn!("self-update: cannot record the start: {e}");
    }
    for (i, p) in m.staged.iter().enumerate() {
        if let Err(e) = complete_part(env, *p) {
            tracing::error!("self-update: cannot move {}: {e}", part_dir(*p));
            undo_parts(
                env,
                &Pending {
                    staged: m.staged[..=i].to_vec(),
                    ..m.clone()
                },
            );
            return Step::Restart;
        }
    }
    Step::Continue
}

/// Staged part in place, the old one out as `<part>.old`; a half-done move is finished.
fn complete_part(env: &Env, part: WorkerPack) -> std::io::Result<()> {
    let name = part_dir(part);
    let (staged, cur) = (env.dir().join(STAGED).join(name), env.dir().join(name));
    if !staged.exists() {
        return Ok(());
    }
    if cur.exists() {
        let old = env.dir().join(format!("{name}.old"));
        remove_any(&old);
        std::fs::rename(&cur, &old)?;
    }
    std::fs::rename(&staged, &cur)
}

/// Puts each part's `.old` back; what stood in its place becomes `<part>.bad`.
fn undo_parts(env: &Env, m: &Pending) {
    for p in &m.staged {
        let name = part_dir(*p);
        let (cur, old) = (env.dir().join(name), env.dir().join(format!("{name}.old")));
        if !old.exists() {
            continue;
        }
        let bad = env.dir().join(format!("{name}.bad"));
        if cur.exists() {
            remove_any(&bad);
            if let Err(e) = std::fs::rename(&cur, &bad) {
                tracing::error!("self-update: cannot set {name} aside: {e}");
                continue;
            }
        }
        if let Err(e) = std::fs::rename(&old, &cur) {
            tracing::error!("self-update: cannot restore {name}: {e}");
        }
    }
}

fn roll_back(env: &Env, m: &Pending) {
    undo_parts(env, m);
    let (old, bad) = (env.sibling(".old"), env.sibling(".bad"));
    if old.exists() {
        remove_any(&bad);
        let swapped =
            std::fs::rename(&env.exe, &bad).and_then(|()| std::fs::rename(&old, &env.exe));
        if let Err(e) = swapped {
            tracing::error!("self-update: cannot restore the executable: {e}");
        }
    }
    record_failure(env, &m.to);
}

fn record_failure(env: &Env, to: &str) {
    if let Err(e) = std::fs::write(env.dir().join(FAILED), to) {
        tracing::warn!("self-update: cannot record the failure: {e}");
    }
    remove_any(&env.dir().join(PENDING));
    remove_any(&env.dir().join(STAGED));
}

#[cfg(test)]
mod tests;
