//! One file at a time per rotational disk: two whole-file reads of different files share far less
//! than half of it each. Jobs of one file run together, the second reading the page cache.
use super::{BgJob, Queue, pump};
use crate::lock::Locked;
use crate::runtime::Runtime;
use fliks_engine_core::api::{JobKind, JobPriority, SrtSource};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;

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

/// Past this a lookup is given up and the job starts ungated, for the stall watchdog to see.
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
    let path = rt.map_media_path(&j.req.media.path);
    let lookup = rt.jobs.disk_of.locked().unwrap_or(rotational);
    let (tx, rx) = oneshot::channel();
    // Its own thread: a lookup that never returns holds nothing else.
    std::thread::spawn(move || tx.send(lookup(&path)));
    let rt = rt.clone();
    tokio::spawn(async move {
        let found = tokio::time::timeout(LOOKUP_LIMIT, rx).await;
        let _ = j.disk.set(found.ok().and_then(Result::ok).flatten());
        pump(&rt);
    });
}

/// Whether `j` must wait: its disk is not looked up yet, or a job at least as urgent reads another
/// file of the same rotational one.
pub(super) fn busy(q: &Queue, j: &BgJob, priority: JobPriority) -> bool {
    if !gated(j) {
        return false;
    }
    let disk = match j.disk.get() {
        None => return true,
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
