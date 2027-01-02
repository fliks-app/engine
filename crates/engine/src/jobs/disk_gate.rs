//! One file at a time per rotational disk: two whole-file reads of different files share far less
//! than half of it each. Jobs of one file run together, the second reading the page cache.
use super::{BgJob, Lookup, Queue, pump};
use crate::lock::Locked;
use crate::runtime::Runtime;
use fliks_engine_core::api::{JobKind, JobPriority, SrtSource};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use tokio::sync::watch;

/// Whether `j` reads its media from end to end. Leased and lane jobs answer to their device slots.
fn gated(j: &BgJob) -> bool {
    use JobKind::*;
    let reads = match &j.req.kind {
        SubtitleToSrt { source, .. } => matches!(source, SrtSource::Stream { .. }),
        Sprite { .. } | Scan { .. } | Fingerprint { .. } | SubtitleExtract { .. } => true,
        SubtitleOcr { .. } | SubtitleSync { .. } | Pcm { .. } => true,
        Merge { .. } | RecordingRemux { .. } => true,
        _ => false,
    };
    reads && j.lane.locked().is_none()
}

/// Past this the job starts ungated, and is gated once the answer lands.
const LOOKUP_LIMIT: Duration = Duration::from_secs(5);

/// The rotational disk `path` is on.
fn rotational(path: &str) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fliks_engine_core::disk::rotational_disk(std::fs::metadata(path).ok()?.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Looks the disk of `j` up off the runtime (a sleeping one answers late), then pumps.
pub(super) fn locate(rt: &Arc<Runtime>, j: Arc<BgJob>) {
    if !gated(&j) {
        return;
    }
    let mut rx = lookup(rt, rt.map_media_path(&j.req.media.path));
    let rt = rt.clone();
    tokio::spawn(async move {
        let answer = async move {
            let found = rx.wait_for(Option::is_some).await;
            found.ok().and_then(|v| v.clone().flatten())
        };
        tokio::pin!(answer);
        let found = match tokio::time::timeout(LOOKUP_LIMIT, &mut answer).await {
            Ok(found) => found,
            Err(_) => {
                j.ungated.store(true, Relaxed);
                pump(&rt);
                answer.await
            }
        };
        let _ = j.disk.set(found);
        pump(&rt);
    });
}

/// The answer for `path`, on a thread of its own and one at a time: a hung mount holds one.
fn lookup(rt: &Arc<Runtime>, path: String) -> Lookup {
    let find = rt.jobs.disk_of.locked().unwrap_or(rotational);
    let mut pending = rt.jobs.lookups.locked();
    if let Some(rx) = pending.get(&path) {
        return rx.clone();
    }
    let (tx, rx) = watch::channel(None);
    pending.insert(path.clone(), rx.clone());
    let rt = rt.clone();
    std::thread::spawn(move || {
        let found = find(&path);
        rt.jobs.lookups.locked().remove(&path);
        tx.send_replace(Some(found));
    });
    rx
}

/// Whether `j` must wait: its lookup is still within the limit, or a job at least as urgent reads
/// another file of the same rotational disk.
pub(super) fn busy(q: &Queue, j: &BgJob, priority: JobPriority) -> bool {
    if !gated(j) {
        return false;
    }
    let disk = match j.disk.get() {
        None => return !j.ungated.load(Relaxed),
        Some(None) => return false,
        found => found,
    };
    q.running.iter().any(|(seq, p)| {
        q.all.get(seq).is_some_and(|r| {
            (*p <= priority || r.is_urgent())
                && gated(r)
                && r.disk.get() == disk
                && r.req.media.path != j.req.media.path
        })
    })
}
