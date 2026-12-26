//! Watching a started upstream, failing it over and tearing it down.

use super::{
    Pipe, PipeMut, STALL_CHECK_EVERY, STALL_TIMEOUT, STARTUP_ERROR, TICK, attempt, count_playlist,
    feed_to, packaged, playlist_mtime, recover, stop_transport,
};
use crate::cache::remove_dir;
use crate::lock::Locked;
use crate::runtime::{Runtime, now_ms};
use fliks_engine_core::api::EngineEvent;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// The steady-state judge: new segments, exits, stalls, viewer expiry and idle teardown.
/// [ts:svc:281-302,1049-1076,1140-1145]
pub(super) async fn supervise(rt: Arc<Runtime>, pipe: Arc<Pipe>) {
    let mut stall_check = Instant::now();
    loop {
        tokio::time::sleep(TICK).await;
        if pipe.m.locked().ended {
            return;
        }
        let written = pipe.dir.as_deref().and_then(playlist_mtime);
        let config = rt.current_config();
        let ttl = config.lifetime.resolved().live_session_ttl_ms as i64;
        let idle = Duration::from_secs(config.livetv.channel_idle_seconds.max(0) as u64);
        let now = Instant::now();
        let mut changed = false;
        let mut next_run = false;
        let (expired, idle_over, failure) = {
            let mut m = pipe.m.locked();
            if written.is_some() && written != m.last_playlist {
                m.last_playlist = written;
                m.last_segment_at = now;
                changed = true;
            }
            let cutoff = now_ms() - ttl;
            m.tees.retain(|(_, sink)| sink.is_open());
            let flowing: Vec<String> = m.tees.iter().map(|(s, _)| s.clone()).collect();
            let expired: Vec<String> = m
                .viewers
                .iter()
                .filter(|(sid, v)| v.last_seen_ms <= cutoff && !flowing.contains(sid))
                .map(|(sid, _)| sid.clone())
                .collect();
            for sid in &expired {
                m.viewers.remove(sid);
            }
            let idle_over = if m.viewers.is_empty() {
                now.duration_since(*m.idle_since.get_or_insert(now)) >= idle
            } else {
                m.idle_since = None;
                false
            };
            let failure = if let Some(why) = m.feed.as_ref().and_then(|f| f.over()) {
                Some(why)
            } else if m.proc.as_ref().is_some_and(|p| p.exited().is_some()) && m.run_cut() {
                next_run = true;
                None
            } else if let Some(e) = m.proc.as_ref().and_then(|p| p.exited()) {
                let tail = m.proc.as_ref().unwrap().stderr_tail().join("\n");
                let start = tail.char_indices().rev().nth(299).map_or(0, |(i, _)| i);
                let code = e.code.map_or("null".into(), |c| c.to_string());
                Some(format!("exited (code={code}): {}", &tail[start..]))
            } else if pipe.dir.is_some() && now.duration_since(stall_check) >= STALL_CHECK_EVERY {
                stall_check = now;
                let floor = m.feed.as_ref().map(|f| f.stall_floor());
                let since = floor.map_or(m.last_segment_at, |f| f.max(m.last_segment_at));
                (now.saturating_duration_since(since) > STALL_TIMEOUT)
                    .then(|| format!("no new segment for {} s", STALL_TIMEOUT.as_secs()))
            } else {
                None
            };
            (expired, idle_over, failure)
        };
        if changed && let Some(dir) = &pipe.dir {
            count_playlist(dir, &pipe.m);
        }
        if !expired.is_empty() {
            let mut reg = rt.live.reg.locked();
            for sid in &expired {
                reg.viewers.remove(sid);
            }
        }
        for sid in expired {
            rt.events.emit(EngineEvent::SessionEnded {
                session_id: sid,
                reason: "expired".into(),
            });
        }
        if idle_over {
            if teardown_idle(&rt, &pipe).await {
                return;
            }
            continue;
        }
        if let Some(error) = failure
            && !handle_failure(&rt, &pipe, error).await
        {
            return;
        }
        if next_run && !run_again(&rt, &pipe).await {
            return;
        }
    }
}

/// The provider cut the connection the run read: the next connection gets a run of its own, which
/// continues the playlist. No failure of the upstream.
async fn run_again(rt: &Arc<Runtime>, pipe: &Arc<Pipe>) -> bool {
    stop_transport(pipe).await;
    let i = pipe.upstream_index(&pipe.m.locked());
    if packaged(rt, pipe, i).await {
        return true;
    }
    let error = pipe.m.locked().last_error.take();
    handle_failure(rt, pipe, error.unwrap_or_else(|| STARTUP_ERROR.into())).await
}

/// The running upstream failed: count it and recover in place. [ts:svc:1087-1102]
async fn handle_failure(rt: &Arc<Runtime>, pipe: &Arc<Pipe>, error: String) -> bool {
    tracing::warn!(key = pipe.key, "live upstream failed: {error}");
    stop_transport(pipe).await;
    let pos = pipe.m.locked().current;
    attempt(rt, pipe, pipe.order[pos], Some(error));
    {
        let mut m = pipe.m.locked();
        m.failover.failed(pos);
    }
    if recover(rt, pipe).await {
        return true;
    }
    teardown(rt, pipe, "failed", true).await;
    false
}

pub(super) fn unregister(rt: &Runtime, pipe: &Pipe) {
    let mut reg = rt.live.reg.locked();
    if reg
        .pipes
        .get(&pipe.key)
        .is_some_and(|p| std::ptr::eq(&**p, pipe))
    {
        reg.pipes.remove(&pipe.key);
    }
}

/// Ends the pipe: transport, viewers, directory, then `LiveReleased` when `release`.
/// [ts:svc:1147-1164]
pub(super) async fn teardown(rt: &Runtime, pipe: &Pipe, reason: &str, release: bool) {
    let ended = end(&mut pipe.m.locked(), false);
    if let Some(viewers) = ended {
        close(rt, pipe, viewers, reason, release).await;
    }
}

/// The idle teardown: false when a viewer joined since the verdict, or the pipe already ended.
pub(super) async fn teardown_idle(rt: &Runtime, pipe: &Pipe) -> bool {
    let ended = end(&mut pipe.m.locked(), true);
    let Some(viewers) = ended else { return false };
    close(rt, pipe, viewers, "idle", true).await;
    true
}

/// Marks the pipe ended and takes its viewers, under the lock `join` holds.
fn end(m: &mut PipeMut, only_idle: bool) -> Option<Vec<String>> {
    if m.ended || (only_idle && !m.viewers.is_empty()) {
        return None;
    }
    m.ended = true;
    m.close_tees(|_| true);
    Some(m.viewers.drain().map(|(sid, _)| sid).collect())
}

async fn close(rt: &Runtime, pipe: &Pipe, viewers: Vec<String>, reason: &str, release: bool) {
    unregister(rt, pipe);
    {
        let mut reg = rt.live.reg.locked();
        for sid in &viewers {
            reg.viewers.remove(sid);
        }
    }
    stop_transport(pipe).await;
    feed_to(&mut pipe.m.locked(), None);
    if let Some(d) = pipe.dir.clone() {
        let _ = tokio::task::spawn_blocking(move || remove_dir(&d)).await;
    }
    for sid in viewers {
        rt.events.emit(EngineEvent::SessionEnded {
            session_id: sid,
            reason: reason.into(),
        });
    }
    tracing::info!(key = pipe.key, reason, "live session ended");
    if release {
        rt.events.emit(EngineEvent::LiveReleased {
            capacity_token: pipe.capacity_token.clone(),
            reason: reason.into(),
        });
    }
}

/// Ends every pipe holding `token`, idle or not.
pub(super) async fn teardown_all(rt: &Runtime, token: &str, reason: &str) {
    let mut pipes: Vec<Arc<Pipe>> = rt.live.reg.locked().pipes.values().cloned().collect();
    pipes.retain(|p| p.capacity_token == token);
    for p in pipes {
        teardown(rt, &p, reason, true).await;
    }
}

/// Every recording and pipe, at engine shutdown.
pub async fn shutdown(rt: &Arc<Runtime>) {
    super::record::shutdown(rt).await;
    let pipes: Vec<Arc<Pipe>> = rt.live.reg.locked().pipes.values().cloned().collect();
    for p in pipes {
        teardown(rt, &p, "shutdown", true).await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Failover, open::join};
    use super::*;
    use fliks_engine_core::api::{HwAccel, LiveMode, OpenLiveRequest};

    fn pipe() -> Arc<Pipe> {
        Arc::new(Pipe {
            key: "k".into(),
            channel_id: "c".into(),
            capacity_token: "t".into(),
            upstreams: vec![
                serde_json::from_value(serde_json::json!({"url": "http://x"})).unwrap(),
            ],
            order: vec![0],
            dir: None,
            segment_seconds: 2.0,
            window_minutes: 1.0,
            use_ts: false,
            bitrate: None,
            max_converted_height: None,
            probe_seconds: 1.0,
            m: std::sync::Mutex::new(PipeMut {
                mode: LiveMode::Direct,
                probes: vec![None],
                stale_probes: vec![false],
                probe_urls: vec!["http://x".into()],
                failover: Failover::new(1),
                current: 0,
                proc: None,
                slot: None,
                device: None,
                cpu_decode: false,
                runs: 0,
                feed: None,
                run_on: None,
                connection: None,
                joined: Default::default(),
                playlists: Default::default(),
                tees: vec![],
                active_codec: None,
                foreign_playlist: None,
                last_segment_at: Instant::now(),
                last_playlist: None,
                timeline: Default::default(),
                inits: vec![],
                viewers: Default::default(),
                idle_since: None,
                last_error: None,
                not_streamable: false,
                ended: false,
            }),
        })
    }

    fn viewer(rt: &Runtime, pipe: &Arc<Pipe>) -> Option<String> {
        let req: OpenLiveRequest = serde_json::from_value(serde_json::json!({
            "channelId": "c", "capacityToken": "t", "caps": {},
            "upstreams": [{"url": "http://x"}],
        }))
        .unwrap();
        join(rt, pipe, &req, HwAccel::None).map(|r| r.session_id)
    }

    #[tokio::test]
    async fn an_open_that_lands_before_the_idle_teardown_keeps_the_pipe() {
        let (rt, pipe) = (Runtime::with_mapping("/a", "/b"), pipe());
        rt.live.reg.locked().pipes.insert("k".into(), pipe.clone());
        let sid = viewer(&rt, &pipe).unwrap();
        assert!(!teardown_idle(&rt, &pipe).await);
        assert!(!pipe.m.locked().ended);
        assert!(rt.live.lookup(&sid).is_some());
    }

    #[tokio::test]
    async fn an_open_that_lands_after_the_teardown_is_refused() {
        let (rt, pipe) = (Runtime::with_mapping("/a", "/b"), pipe());
        rt.live.reg.locked().pipes.insert("k".into(), pipe.clone());
        assert!(teardown_idle(&rt, &pipe).await);
        // Still listed, as between the verdict and `unregister`.
        rt.live.reg.locked().pipes.insert("k".into(), pipe.clone());
        assert!(viewer(&rt, &pipe).is_none());
        let reg = rt.live.reg.locked();
        assert!(reg.viewers.is_empty() && reg.pipes.is_empty());
    }
}
