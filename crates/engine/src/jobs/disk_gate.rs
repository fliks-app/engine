//! One file at a time per disk: two whole-file reads of different files share far less than half
//! a slow disk each. Jobs of one file run together, the second reading the page cache.
use super::{BgJob, Queue, pump};
use crate::lock::Locked;
use crate::runtime::Runtime;
use fliks_engine_core::api::{JobKind, JobPriority, SrtSource};
#[cfg(not(unix))]
use std::path::Path;
use std::sync::Arc;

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

/// The device of `path` (its volume on Windows); an unknown one is its own.
#[cfg(unix)]
fn disk_of(path: &str) -> String {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map_or_else(|_| path.into(), |m| format!("dev:{}", m.dev()))
}

#[cfg(not(unix))]
fn disk_of(path: &str) -> String {
    match Path::new(path).components().next() {
        Some(std::path::Component::Prefix(p)) => p.as_os_str().to_string_lossy().to_lowercase(),
        _ => path.into(),
    }
}

/// Looks the disk of `j` up off the async workers (a sleeping one answers late), then pumps.
pub(super) fn locate(rt: &Arc<Runtime>, j: Arc<BgJob>) {
    if !gated(&j) {
        return;
    }
    let path = rt.map_media_path(&j.req.media.path);
    let rt = rt.clone();
    tokio::spawn(async move {
        let found = tokio::task::spawn_blocking({
            let path = path.clone();
            move || disk_of(&path)
        })
        .await
        .unwrap_or(path);
        let _ = j.disk.set(found);
        pump(&rt);
    });
}

/// Whether `j` must wait: its disk is not known yet, or a job at least as urgent reads another file
/// of it.
pub(super) fn busy(q: &Queue, j: &BgJob, priority: JobPriority) -> bool {
    if !gated(j) {
        return false;
    }
    let Some(disk) = j.disk.get() else {
        return true;
    };
    q.running.iter().any(|(seq, p)| {
        q.all.get(seq).is_some_and(|r| {
            (*p <= priority || r.is_urgent())
                && gated(r)
                && r.disk.get() == Some(disk)
                && r.req.media.path != j.req.media.path
        })
    })
}
