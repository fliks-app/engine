//! The `cache/v2` directory: layout, index walk, eviction and the one-shot purge of the old
//! layout. Spec: `docs/spec/runtime.md` section 5.
use fliks_engine_core::api::CacheEntry;
use fliks_engine_core::session::{CACHE_NAMESPACE, cache_path};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Empty file whose mtime records when an entry was last served.
const ACCESS_MARKER: &str = ".access";
/// An entry's access mark is renewed at most this often.
const TOUCH_EVERY: Duration = Duration::from_secs(600);

/// A `Still` is read once the job ends; a file this old is no one's.
const STILL_TTL: Duration = Duration::from_secs(3600);

#[derive(Clone)]
pub struct Cache {
    pub root: PathBuf,
    /// `FLIKS_DATA_DIR`: where results that are not disposable live (the seek-bar sprites).
    data_dir: Option<PathBuf>,
}

/// One `<owner>/<file>/<hash>` directory found on disk.
#[derive(Debug, Clone, PartialEq)]
pub struct Scanned {
    pub owner: Option<String>,
    pub media_file_id: u32,
    pub hash: String,
    pub dir: PathBuf,
    pub bytes: u64,
    pub last_access_ms: i64,
}

impl Scanned {
    pub fn entry(&self, live: bool) -> CacheEntry {
        CacheEntry {
            owner_id: self.owner.clone(),
            media_file_id: self.media_file_id,
            profile_hash: self.hash.clone(),
            bytes: self.bytes as f64,
            last_access_ms: self.last_access_ms as f64,
            live,
        }
    }
}

/// Opaque owner ids become directory names: keep them to a safe alphabet.
pub fn valid_owner(o: &str) -> bool {
    !o.is_empty()
        && o.len() <= 64
        && o.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// Total bytes and newest mtime (ms) under `dir`.
fn walk(dir: &Path) -> (u64, i64) {
    let (mut bytes, mut newest) = (0, 0);
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    for e in rd.flatten() {
        let Ok(md) = e.metadata() else { continue };
        if md.is_dir() {
            let (b, n) = walk(&e.path());
            bytes += b;
            newest = newest.max(n);
        } else {
            bytes += md.len();
            let m = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as i64);
            newest = newest.max(m);
        }
    }
    (bytes, newest)
}

fn subdirs(dir: &Path) -> Vec<(String, PathBuf)> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
                .collect()
        })
        .unwrap_or_default()
}

/// Another filesystem cannot rename a directory: copy it beside `to`, then rename the copy, so a
/// crash leaves no half sheet under `to`. False leaves `from` for the next boot.
fn copy_dir_atomic(from: &Path, to: &Path) -> bool {
    let tmp = to.with_file_name(format!(
        "{}{MOVING}",
        to.file_name().unwrap_or_default().to_string_lossy()
    ));
    remove_dir(&tmp);
    let copied = std::fs::create_dir_all(&tmp).is_ok()
        && std::fs::read_dir(from).is_ok_and(|rd| {
            rd.map(|e| e.and_then(|e| std::fs::copy(e.path(), tmp.join(e.file_name()))))
                .all(|c| c.is_ok())
        });
    let done = copied && std::fs::rename(&tmp, to).is_ok();
    if !done {
        remove_dir(&tmp);
    }
    done
}

const MOVING: &str = ".moving";

const OPT_PREFIX: &str = ".fliks-opt-";
const SAMPLE_MARK: &str = ".sample";

impl Cache {
    pub fn new(root: PathBuf, data_dir: Option<PathBuf>) -> Self {
        Self { root, data_dir }
    }

    /// The output a remote optimize job stages; `remove_remote_outputs` sweeps it.
    pub fn remote_staged(&self, id: impl std::fmt::Display) -> PathBuf {
        self.optimize_dir().join(format!("{OPT_PREFIX}{id}.tmp"))
    }

    /// Sample `k` of an optimize job (`kind` `s` copied, `e` encoded); `remove_optimize_samples`
    /// sweeps it.
    pub fn optimize_sample(&self, id: impl std::fmt::Display, k: usize, kind: &str) -> PathBuf {
        self.optimize_dir()
            .join(format!("{OPT_PREFIX}{id}{SAMPLE_MARK}{k}{kind}.mp4"))
    }

    /// Scratch files of optimize jobs (samples, remote staged output).
    pub fn optimize_dir(&self) -> PathBuf {
        self.root.join("optimize")
    }

    /// Removes the samples a crashed optimize job left; run at startup, under the cache lock.
    pub fn remove_optimize_samples(&self) {
        let Ok(rd) = std::fs::read_dir(self.optimize_dir()) else {
            return;
        };
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().contains(SAMPLE_MARK) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    /// Removes the outputs a remote worker staged before it stopped: its leases are gone with it.
    pub fn remove_remote_outputs(&self) {
        let Ok(rd) = std::fs::read_dir(self.optimize_dir()) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(OPT_PREFIX) && name.ends_with(".tmp") {
                // A leased sprite stages a directory.
                if e.path().is_dir() {
                    remove_dir(&e.path());
                } else {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    /// `FLIKS_TRANSCODE_DIR`, else `FLIKS_CACHE_DIR`, else the OS temp dir.
    pub fn from_env() -> Self {
        let var = |k| {
            std::env::var(k)
                .ok()
                .filter(|v: &String| !v.trim().is_empty())
        };
        let root = var("FLIKS_TRANSCODE_DIR")
            .or_else(|| var("FLIKS_CACHE_DIR"))
            .map_or_else(
                || std::env::temp_dir().join("fliks-transcode"),
                PathBuf::from,
            );
        let data_dir = var("FLIKS_DATA_DIR").map(|d| PathBuf::from(d.trim()));
        Self { root, data_dir }
    }

    pub fn entry_dir(&self, owner: Option<&str>, file: u32, hash: &str) -> PathBuf {
        self.root.join(cache_path(owner, file, hash, None))
    }

    pub fn rung_dir(&self, owner: Option<&str>, file: u32, hash: &str, quality: &str) -> PathBuf {
        self.root.join(cache_path(owner, file, hash, Some(quality)))
    }

    /// The engine-generated `sprite.jpg` and `sprite.json` of a file.
    pub fn sprite_dir(&self, file: u32) -> PathBuf {
        self.sprites_root().join(file.to_string())
    }

    fn sprites_root(&self) -> PathBuf {
        self.durable_root().join("sprites/v1")
    }

    /// Where the karaoke models live: the data directory, else the cache root.
    pub fn models_dir(&self) -> PathBuf {
        self.durable_root().join("models")
    }

    fn durable_root(&self) -> &Path {
        self.data_dir.as_deref().unwrap_or(&self.root)
    }

    /// Boot: sprites an older engine kept in the cache root move under the data directory, and a
    /// sheet there that lost its picture goes (`sprite.json` lands after `sprite.jpg`).
    pub fn move_sprites(&self) {
        let (old, new) = (self.root.join("sprites/v1"), self.sprites_root());
        let _ = std::fs::create_dir_all(&new);
        for (name, dir) in subdirs(&new) {
            if name.ends_with(MOVING)
                || (dir.join("sprite.json").exists() && !dir.join("sprite.jpg").exists())
            {
                remove_dir(&dir);
            }
        }
        if old == new {
            return;
        }
        for (name, from) in subdirs(&old) {
            let to = new.join(&name);
            // A sheet already there is the newer one.
            if to.exists() || std::fs::rename(&from, &to).is_ok() || copy_dir_atomic(&from, &to) {
                remove_dir(&from);
            }
        }
    }

    /// The `cover.jpg` or `cover.png` of an audio file.
    pub fn cover_dir(&self, file: u32) -> PathBuf {
        self.root.join("covers/v1").join(file.to_string())
    }

    /// The `<jobId>.jpg` of every `Still` job of a video file.
    pub fn still_dir(&self, file: u32) -> PathBuf {
        self.root.join("stills/v1").join(file.to_string())
    }

    /// Deletes the stills (and leftovers of a killed job) older than `STILL_TTL`, never a directory:
    /// a queued job may have made its own.
    pub fn sweep_stills(&self, now: SystemTime) {
        let Ok(files) = std::fs::read_dir(self.root.join("stills/v1")) else {
            return;
        };
        for dir in files.flatten() {
            let Ok(rd) = std::fs::read_dir(dir.path()) else {
                continue;
            };
            for e in rd.flatten() {
                let old = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > STILL_TTL));
                if old {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    /// Boot: no job runs yet and a still is read as its job ends, so none is worth keeping.
    pub fn clear_stills(&self) {
        remove_dir(&self.root.join("stills/v1"));
    }

    /// Scratch files of one `Merge` job (the concat list and the metadata file) or of an audio
    /// job (`Separate`, `Align`, `Melody`: PCM and recogniser files).
    pub fn merge_dir(&self, job: &str) -> PathBuf {
        self.root.join("merge/v1").join(job)
    }

    /// Boot: a merge killed mid-run left its temporary file; the journal in its scratch names
    /// the output, the file and its identity. The file goes only when it is a
    /// `.<output>.merge-<8 hex>.tmp` beside the output and still that file; no other is touched.
    pub fn sweep_merges(&self) {
        let Ok(rd) = std::fs::read_dir(self.root.join("merge/v1")) else {
            return;
        };
        for e in rd.flatten() {
            if let Ok(j) = std::fs::read_to_string(e.path().join(MERGE_JOURNAL)) {
                // One output, temporary file and identity per three lines.
                let lines: Vec<&str> = j.lines().collect();
                for g in lines.as_chunks::<3>().0 {
                    let (out, tmp) = (Path::new(g[0]), Path::new(g[1]));
                    if is_merge_tmp(out, tmp) && file_id(tmp).as_deref() == Some(g[2]) {
                        let _ = std::fs::remove_file(tmp);
                    }
                }
            }
            remove_dir(&e.path());
        }
    }

    /// An exclusive lock on the cache root, held while the returned file lives: the leftovers a
    /// boot sweeps belong to the engine that is gone, so two engines must not share a root.
    pub fn lock_exclusive(&self) -> std::io::Result<Option<std::fs::File>> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            std::fs::create_dir_all(&self.root)?;
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(self.root.join(".lock"))?;
            // SAFETY: the descriptor is open for the call.
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(std::io::Error::other(format!(
                    "cache root {} is in use by another engine",
                    self.root.display()
                )));
            }
            Ok(Some(f))
        }
        #[cfg(not(unix))]
        Ok(None)
    }

    pub fn subtitles_dir(&self, file: u32) -> PathBuf {
        self.root.join(SUBTITLES_NAMESPACE).join(file.to_string())
    }

    /// Deletes every sibling of the current cache and subtitle namespaces: older layouts and
    /// extracts made by an older converter.
    pub fn purge_old_layout(&self) {
        for current in [CACHE_NAMESPACE, SUBTITLES_NAMESPACE] {
            purge_siblings(&self.root.join(current));
        }
    }

    /// `<owner>/<file>/<hash>` directory holding `path`, when it is under the cache namespace.
    fn entry_of(&self, path: &Path) -> Option<PathBuf> {
        let base = self.root.join(CACHE_NAMESPACE);
        let rel = path.strip_prefix(&base).ok()?;
        let entry: PathBuf = rel.components().take(3).collect();
        (entry.components().count() == 3).then(|| base.join(entry))
    }

    /// Marks the entry serving `path` as used: eviction ranks entries by their newest file, and
    /// a cached segment is only read.
    pub async fn touch(&self, path: &Path) {
        let Some(marker) = self.entry_of(path).map(|e| e.join(ACCESS_MARKER)) else {
            return;
        };
        let age = tokio::fs::metadata(&marker)
            .await
            .ok()
            .and_then(|m| m.modified().ok()?.elapsed().ok());
        if age.is_some_and(|a| a < TOUCH_EVERY) {
            return;
        }
        // The entry may have just been evicted: the create then fails and is dropped.
        let _ = tokio::task::spawn_blocking(move || {
            std::fs::File::create(marker).and_then(|f| f.set_modified(SystemTime::now()))
        })
        .await;
    }

    /// The index, rebuilt from disk (blocking).
    pub fn scan(&self) -> Vec<Scanned> {
        let mut out = vec![];
        for (owner_dir, owner_path) in subdirs(&self.root.join(CACHE_NAMESPACE)) {
            let owner = match owner_dir.as_str() {
                "anon" => None,
                o => match o.strip_prefix('u') {
                    Some(id) => Some(id.to_string()),
                    None => continue,
                },
            };
            for (file_dir, file_path) in subdirs(&owner_path) {
                let Ok(file) = file_dir.parse() else { continue };
                for (hash, dir) in subdirs(&file_path) {
                    let (bytes, last) = walk(&dir);
                    out.push(Scanned {
                        owner: owner.clone(),
                        media_file_id: file,
                        hash,
                        dir,
                        bytes,
                        last_access_ms: last,
                    });
                }
            }
        }
        out
    }
}

/// File of a merge's scratch directory: the output path, the temporary path and its identity.
pub const MERGE_JOURNAL: &str = "tmp-path";

/// `dev:inode` of a file (volume serial and 128-bit file id on Windows), so a name taken by
/// someone else is not mistaken for ours.
#[cfg(unix)]
pub fn file_id(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    Some(format!("{}:{}", m.dev(), m.ino()))
}

#[cfg(windows)]
pub fn file_id(path: &Path) -> Option<String> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FileIdInfo,
        GetFileInformationByHandleEx,
    };
    let f = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut i = FILE_ID_INFO::default();
    // SAFETY: the handle is open for the call and `i` is a FILE_ID_INFO of the size passed.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            f.as_raw_handle(),
            FileIdInfo,
            (&raw mut i).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    (ok != 0).then(|| {
        format!(
            "{}:{}",
            i.VolumeSerialNumber,
            u128::from_le_bytes(i.FileId.Identifier)
        )
    })
}

/// `tmp` is `.<name of out>.merge-<8 lowercase hex>.tmp` in the directory of `out`.
pub fn is_merge_tmp(out: &Path, tmp: &Path) -> bool {
    let (Some(name), Some(t)) = (out.file_name(), tmp.file_name()) else {
        return false;
    };
    let prefix = format!(".{}.merge-", name.to_string_lossy());
    tmp.parent() == out.parent()
        && t.to_string_lossy()
            .strip_prefix(&prefix)
            .and_then(|r| r.strip_suffix(".tmp"))
            .is_some_and(|h| {
                h.len() == 8 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
}

/// Bump on any change to the subtitle conversion, so tracks converted before are extracted again.
const SUBTITLES_NAMESPACE: &str = "subtitles/v4";

fn purge_siblings(current: &Path) {
    let (Some(base), Some(keep)) = (current.parent(), current.file_name()) else {
        return;
    };
    let Ok(rd) = std::fs::read_dir(base) else {
        return;
    };
    for e in rd.flatten() {
        if e.file_name() == keep {
            continue;
        }
        let p = e.path();
        let r = if e.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        };
        match r {
            Ok(()) => tracing::info!(path = %p.display(), "purged the old cache layout"),
            Err(e) => tracing::warn!(path = %p.display(), "old cache purge: {e}"),
        }
    }
}

/// `rm -rf`, quiet on a missing path.
pub fn remove_dir(dir: &Path) {
    if let Err(e) = std::fs::remove_dir_all(dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(dir = %dir.display(), "remove: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_removes_only_leftover_optimize_samples() {
        let root = std::env::temp_dir().join(format!("fliks-samples-{}", std::process::id()));
        let c = Cache::new(root.clone(), None);
        let dir = c.optimize_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let (sample, staged) = (
            dir.join(".fliks-opt-7.sample0s.mp4"),
            dir.join(".fliks-opt-7.tmp"),
        );
        for f in [&sample, &staged] {
            std::fs::write(f, b"x").unwrap();
        }
        c.remove_optimize_samples();
        assert!(!sample.exists() && staged.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn boot_deletes_only_the_journaled_file_that_is_still_ours() {
        let root = std::env::temp_dir().join(format!("fliks-merge-test-{}", std::process::id()));
        let c = Cache::new(root.clone(), None);
        let out = root.join("out/a.m4b");
        let tmp = root.join("out/.a.m4b.merge-0a1b2c3d.tmp");
        let other = root.join("out/.a.m4b.merge-ffffffff.tmp");
        let user = root.join("out/notes.txt");
        std::fs::create_dir_all(tmp.parent().unwrap()).unwrap();
        for f in [&tmp, &other, &user] {
            std::fs::write(f, b"x").unwrap();
        }
        let journal = |job: &str, file: &Path, id: String| {
            std::fs::create_dir_all(c.merge_dir(job)).unwrap();
            let text = format!("{}\n{}\n{id}\n", out.display(), file.display());
            std::fs::write(c.merge_dir(job).join(MERGE_JOURNAL), text).unwrap();
        };
        assert_ne!(file_id(&tmp), file_id(&other));
        journal("j1", &tmp, file_id(&tmp).unwrap());
        journal("j2", &user, file_id(&user).unwrap());
        journal("j3", &other, "0:0".into());
        c.sweep_merges();
        assert!(!tmp.exists(), "ours, by name and identity");
        assert!(user.exists(), "not a merge temporary name");
        assert!(other.exists(), "another file now holds the name");
        assert!(!c.merge_dir("j1").exists() && !c.merge_dir("j3").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_sweep_drops_stills_past_their_ttl_and_keeps_the_fresh_ones() {
        let root = std::env::temp_dir().join(format!("fliks-still-test-{}", std::process::id()));
        let c = Cache::new(root.clone(), None);
        let (old, new) = (c.still_dir(1), c.still_dir(2));
        for (d, f, age) in [
            (&old, "a.jpg", 7200),
            (&old, "b.tmp", 7200),
            (&new, "c.jpg", 10),
        ] {
            std::fs::create_dir_all(d).unwrap();
            let file = std::fs::File::create(d.join(f)).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
        }
        c.sweep_stills(SystemTime::now());
        assert!(!old.join("a.jpg").exists() && !old.join("b.tmp").exists());
        assert!(old.exists(), "a queued job may have made the directory");
        assert!(new.join("c.jpg").exists());
        c.clear_stills();
        assert!(!new.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_models_live_under_the_data_directory_else_the_cache_root() {
        let at =
            |data: Option<&str>| Cache::new("/cache".into(), data.map(Into::into)).models_dir();
        assert_eq!(at(Some("/data")), Path::new("/data/models"));
        assert_eq!(at(None), Path::new("/cache/models"));
    }

    #[test]
    fn sprites_move_whole_or_not_at_all() {
        let root = std::env::temp_dir().join(format!("fliks-sprites-test-{}", std::process::id()));
        let c = Cache::new(root.clone(), Some(root.join("data")));
        let sheet = |dir: &Path, jpg: bool| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("sprite.json"), b"{}").unwrap();
            if jpg {
                std::fs::write(dir.join("sprite.jpg"), b"j").unwrap();
            }
        };
        let (old, new) = (root.join("sprites/v1"), c.sprites_root());
        sheet(&old.join("1"), true);
        sheet(&old.join("2"), true);
        sheet(&new.join("2"), true);
        sheet(&new.join("3"), false);
        std::fs::create_dir_all(new.join(format!("4{MOVING}"))).unwrap();
        c.move_sprites();
        assert!(new.join("1/sprite.jpg").exists() && !old.join("1").exists());
        assert!(new.join("2/sprite.jpg").exists() && !old.join("2").exists());
        assert!(!new.join("3").exists(), "a sheet without its picture goes");
        assert!(!new.join(format!("4{MOVING}")).exists());
        // The copy path (another filesystem) leaves nothing half done.
        sheet(&old.join("5"), true);
        assert!(copy_dir_atomic(&old.join("5"), &new.join("5")));
        assert!(new.join("5/sprite.jpg").exists());
        assert!(!copy_dir_atomic(&old.join("missing"), &new.join("6")));
        assert!(!new.join("6").exists() && !new.join(format!("6{MOVING}")).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_second_engine_cannot_take_the_cache_root() {
        let root = std::env::temp_dir().join(format!("fliks-lock-test-{}", std::process::id()));
        let c = Cache::new(root.clone(), None);
        let held = c.lock_exclusive().unwrap();
        assert!(c.lock_exclusive().is_err());
        drop(held);
        assert!(c.lock_exclusive().is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn layout_scan_and_old_layout_purge() {
        let root = std::env::temp_dir().join(format!("fliks-cache-test-{}", std::process::id()));
        let c = Cache::new(root.clone(), None);
        let rung = c.rung_dir(Some("7"), 42, "abc", "720p");
        std::fs::create_dir_all(&rung).unwrap();
        std::fs::write(rung.join("seg-0000.m4s"), [0u8; 10]).unwrap();
        std::fs::create_dir_all(c.entry_dir(None, 9, "def")).unwrap();
        std::fs::create_dir_all(root.join("cache/u7/42/old")).unwrap();
        std::fs::create_dir_all(root.join("cache/v1/anon/1/old")).unwrap();
        std::fs::create_dir_all(root.join("subtitles/v1/42")).unwrap();
        std::fs::create_dir_all(root.join("subtitles/v2/42")).unwrap();
        std::fs::create_dir_all(c.subtitles_dir(42)).unwrap();
        c.purge_old_layout();
        assert!(!root.join("subtitles/v1").exists() && !root.join("subtitles/v2").exists());
        assert!(c.subtitles_dir(42).exists());
        assert!(!root.join("cache/u7").exists() && !root.join("cache/v1").exists());
        let mut s = c.scan();
        s.sort_by_key(|e| e.media_file_id);
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].owner.as_deref(), s[0].bytes), (None, 0));
        assert_eq!(
            (s[1].owner.as_deref(), s[1].hash.as_str(), s[1].bytes),
            (Some("7"), "abc", 10)
        );
        assert!(s[1].last_access_ms > 0);
        assert!(valid_owner("a-b_c.1") && !valid_owner("a/b") && !valid_owner(""));
        remove_dir(&root);
    }

    #[tokio::test]
    async fn touch_marks_the_entry_used_at_most_every_ten_minutes() {
        let root = std::env::temp_dir().join(format!("fliks-touch-test-{}", std::process::id()));
        let c = Cache::new(root.clone(), None);
        let seg = c.rung_dir(None, 3, "abc", "720p").join("seg-0000.m4s");
        std::fs::create_dir_all(seg.parent().unwrap()).unwrap();
        std::fs::write(&seg, b"x").unwrap();
        let old = SystemTime::now() - Duration::from_secs(7200);
        std::fs::File::options()
            .write(true)
            .open(&seg)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let before = c.scan()[0].last_access_ms;
        c.touch(&seg).await;
        let after = c.scan()[0].last_access_ms;
        assert!(after > before + 3_600_000, "{before} -> {after}");
        let marker = c.entry_dir(None, 3, "abc").join(ACCESS_MARKER);
        let stamp = std::fs::metadata(&marker).unwrap().modified().unwrap();
        c.touch(&seg).await;
        assert_eq!(
            std::fs::metadata(&marker).unwrap().modified().unwrap(),
            stamp
        );
        remove_dir(&root);
    }
}
