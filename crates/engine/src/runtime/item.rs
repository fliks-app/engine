//! Serving an item: one run per part, from where a request lands to the part's end.
//! Spec: `docs/spec/item.md`.

use super::fetch::{finish, ready};
use super::{Fetch, HAND_OVER_WAIT, Job, Runtime, SEGMENT_WAIT, Session, layout_path};
use crate::cache::remove_dir;
use crate::lock::Locked;
use fliks_engine_core::session::{self as core_session, ResolveInput, ResumeAction, SegmentName};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::time::Instant;

impl Runtime {
    fn part_file(&self, s: &Session, part: usize, name: SegmentName) -> PathBuf {
        let dir = self.cache.rung_dir(
            s.owner.as_deref(),
            s.media_file_id,
            &s.hash,
            &format!("p{part}"),
        );
        let ext = if s.plan.use_ts { "ts" } else { "m4s" };
        layout_path(&dir, false, 0, ext, name)
    }

    async fn present(path: &PathBuf) -> bool {
        tokio::fs::metadata(path).await.is_ok_and(|m| m.len() > 0)
    }

    /// The init or a segment of part `part` (`name` indexes the part's own segments). An init is
    /// any part's: every part of a session writes the same format.
    pub async fn item_file(
        self: &Arc<Self>,
        s: &Arc<Session>,
        part: usize,
        name: SegmentName,
    ) -> Fetch {
        let Some(item) = s.plan.item.as_ref() else {
            return Fetch::NotFound;
        };
        let key = s.item_key(part);
        let existing = self.job(&key);
        let path = self.part_file(s, part, name);
        if Self::present(&path).await {
            return ready(path, existing, 0.0, true);
        }
        let floor = |p: usize| {
            item.timeline
                .locate(s.position_s())
                .filter(|l| l.part == p)
                .map_or(0, |l| l.local)
        };
        if matches!(name, SegmentName::Init(_)) {
            for p in 0..item.parts.len() {
                let other = self.part_file(s, p, name);
                if Self::present(&other).await {
                    return ready(other, self.job(&s.item_key(p)), 0.0, true);
                }
            }
        }
        let start = match name {
            SegmentName::Init(_) => floor(part),
            SegmentName::Segment(n) => n,
        };
        let t0 = Instant::now();
        let job = match self.ensure_item_job(s, part, start, false).await {
            Ok(j) => j,
            Err(f) => return f,
        };
        let (job, landed) = self.wait_file(job, 0, name, SEGMENT_WAIT).await;
        finish(path, job, landed, t0).await
    }

    /// The part's run for a request at local segment `requested`: kept while it will reach the
    /// segment, else replaced by one starting there. A `warm` call only starts a run when the
    /// part has none, so it never moves the run a request already placed.
    async fn ensure_item_job(
        self: &Arc<Self>,
        s: &Arc<Session>,
        part: usize,
        requested: u32,
        warm: bool,
    ) -> Result<Arc<Job>, Fetch> {
        let key = s.item_key(part);
        let lock = self.lock_for(&key);
        let deadline = Instant::now() + HAND_OVER_WAIT;
        loop {
            // The watcher's last listing of an exited run says which segments it wrote.
            let g = self.lock_settled(&lock, &key).await;
            let mut requested = requested;
            let mut restarts = 0;
            if let Some(e) = self.job(&key) {
                if warm {
                    return Ok(e);
                }
                restarts = e.restarts + 1;
                let present = e.m.locked().sets[0].clone();
                let unreachable = e.proc.exited().is_some() && !present.contains(requested);
                if !unreachable {
                    let input = ResolveInput {
                        run: e.existing_run(None),
                        requested_segment: requested,
                        quality_match: true,
                        present,
                    };
                    match core_session::resolve_existing(&input) {
                        ResumeAction::Serve | ResumeAction::Wait => {
                            self.resume_for_waiter(&e).await;
                            return Ok(e);
                        }
                        ResumeAction::Respawn(r) => {
                            if r.kill {
                                if e.first_awaited() {
                                    drop(g);
                                    self.hand_over(&e, deadline).await?;
                                    continue;
                                }
                                e.kill().await;
                            }
                            if r.purge_cache {
                                let dir = e.dir.clone();
                                let _ = tokio::task::spawn_blocking(move || remove_dir(&dir)).await;
                            }
                            requested = r.start_segment.unwrap_or(e.start_segment);
                        }
                    }
                }
            }
            return self
                .spawn_item_job(s, part, requested, restarts)
                .await
                .ok_or(Fetch::Failed);
        }
    }

    /// Starts the run of the segment a position falls in, unless one covers it.
    pub fn prewarm_item(self: &Arc<Self>, s: &Arc<Session>, at: f64) {
        let Some(l) = s.plan.item.as_ref().and_then(|i| i.timeline.locate(at)) else {
            return;
        };
        let (rt, s) = (self.clone(), s.clone());
        tokio::spawn(async move {
            let _ = rt.ensure_item_job(&s, l.part, l.local, true).await;
        });
    }
}
