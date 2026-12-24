//! Job ownership and the stall watchdog, against the `fake-ffmpeg` test binary (no real ffmpeg).
mod runtime_common;
use fliks_engine::proc::{Ffmpeg, STOP_GRACE};
use fliks_engine::runtime::{Job, JobKind, RENDITION_GRACE_MS, now_ms};
use fliks_engine_core::api::{EngineEvent, HwAccel, SessionKind};
use runtime_common::*;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn info() -> Value {
    json!({
        "video": [{ "streamIndex": 0, "codec": "h264", "profile": "High", "level": 31, "width": 1280,
            "height": 720, "frameRate": "24/1", "avgFrameRate": "24/1", "pixelFormat": "yuv420p",
            "bitDepth": 8, "startTimeSeconds": 0.0, "firstFrameSeconds": 0.0 }],
        "audio": [{ "streamIndex": 1, "codec": "aac", "language": "eng", "channels": 2, "sampleRate": 48000 }],
        "subtitles": [],
        "formatName": "matroska,webm", "formatStartSeconds": 0.0, "durationSeconds": 120.0, "schemaVersion": 1
    })
}

async fn engine_of(ffmpeg: &str, lifetime: Value) -> (Engine, std::path::PathBuf) {
    let e = engine_with(
        // Windows has no SIGSTOP: a pause goes through stdin there.
        host(
            HwAccel::None,
            "/dev/dri/renderD128",
            if cfg!(unix) { "signal" } else { "stdin" },
        ),
        ffmpeg,
        lifetime,
    )
    .await;
    let file = e.root.join("movie.mkv");
    std::fs::write(&file, b"x").unwrap();
    e.stub.file(7, &file);
    e.stub.grant("alice-jwt", "alice");
    (e, file)
}

/// A resume at 60 s on a pinned rung: `open` prewarms the main run and its early companion.
async fn open(e: &Engine, file: &std::path::Path, extra: Value) -> String {
    let info = serde_json::from_value(info()).unwrap();
    let s = e.open(7, file, &info, "alice", extra).await;
    s["sessionId"].as_str().unwrap().into()
}

fn resume() -> Value {
    json!({ "startAtS": 60.0, "selection": { "requestedQuality": "720p" } })
}

/// A session with a running main, early and remux job.
async fn with_all_jobs(lifetime: Value) -> (Engine, String) {
    let (e, file) = engine_of(&fake("hang"), lifetime).await;
    let sid = open(&e, &file, resume()).await;
    let s = e.rt.peek(&sid).unwrap();
    e.rt.prewarm_remux(&s, 0.0);
    // A process is listed before its job is registered: wait for the registry.
    until("three producing jobs", 30, || {
        [JobKind::Main, JobKind::Early, JobKind::Remux]
            .iter()
            .all(|k| e.rt.job(&s.key(*k)).is_some_and(|j| j.producing()))
    })
    .await;
    assert_eq!(e.ffmpeg_pids().len(), 3);
    (e, sid)
}

async fn gone(e: &Engine, why: &str) {
    until(why, 30, || e.ffmpeg_pids().is_empty()).await;
}

/// The next `JobEnded`, as (job key, state, exit code, reason).
async fn job_ended(
    rx: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
) -> (String, String, Option<i32>, Option<String>) {
    match event(rx, 60, |e| matches!(e, EngineEvent::JobEnded { .. })).await {
        EngineEvent::JobEnded {
            job_key,
            state,
            exit_code,
            reason,
        } => (job_key, format!("{state:?}"), exit_code, reason),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn every_job_kind_stops_when_the_session_is_deleted() {
    let (e, sid) = with_all_jobs(json!({})).await;
    let r = e
        .control("DELETE", &format!("/v1/sessions/{sid}"), None)
        .await;
    assert_eq!(r.status, 204);
    // The call returns once the processes are gone.
    assert!(e.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn every_job_kind_stops_when_the_stop_command_ends_the_session() {
    let (e, sid) = with_all_jobs(json!({})).await;
    let body = json!({ "action": "stop" });
    let r = e
        .control("POST", &format!("/v1/sessions/{sid}/command"), Some(body))
        .await;
    assert_eq!(r.status, 204);
    assert!(e.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn every_job_kind_stops_when_the_session_expires() {
    let (e, _) = with_all_jobs(json!({ "liveSessionTtlMs": 200 })).await;
    let e = &e;
    until_async("the expired session's jobs", 30, || async move {
        e.rt.gc_tick().await;
        e.ffmpeg_pids().is_empty()
    })
    .await;
}

#[tokio::test]
async fn every_job_kind_stops_when_the_session_is_revoked() {
    let (e, _) = with_all_jobs(json!({})).await;
    let body = json!({ "ownerId": "alice" });
    let r = e.control("POST", "/v1/revoke", Some(body)).await;
    assert_eq!(r.json()["sessions"], 1);
    assert!(e.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn every_job_kind_stops_when_the_file_is_invalidated() {
    let (e, _) = with_all_jobs(json!({})).await;
    let r = e
        .control("POST", "/v1/invalidate", Some(json!({ "mediaFileId": 7 })))
        .await;
    assert_eq!(r.json()["jobs"], 3);
    assert!(e.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn every_job_kind_stops_when_the_owner_cap_evicts_the_session() {
    let (e, sid) = with_all_jobs(json!({ "maxSessionsPerOwner": 1 })).await;
    let mut ev = e.rt.events.subscribe();
    let file = e.stub.paths.lock().unwrap()[&7].clone();
    let second = open(&e, std::path::Path::new(&file), json!({})).await;
    assert_ne!(second, sid);
    gone(&e, "evicted session's jobs").await;
    let reasons: Vec<_> = std::iter::from_fn(|| ev.try_recv().ok())
        .filter_map(|x| match x {
            EngineEvent::SessionEnded { reason, .. } => Some(reason),
            _ => None,
        })
        .collect();
    assert_eq!(reasons, ["evicted"]);
}

#[tokio::test]
async fn every_job_kind_stops_on_engine_shutdown() {
    let (e, _) = with_all_jobs(json!({})).await;
    e.rt.shutdown().await;
    assert!(e.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn a_request_racing_the_end_of_its_session_starts_no_run() {
    let (e, file) = engine_of(&fake("hang"), json!({})).await;
    let sid = open(&e, &file, json!({})).await;
    let s = e.rt.peek(&sid).unwrap();
    e.rt.stop(&sid, "stopped").await;
    e.rt.prewarm_remux(&s, 0.0);
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(e.ffmpeg_pids().is_empty());
    assert!(e.rt.job(&s.key(JobKind::Remux)).is_none());
}

/// A session outliving the aged gc passes of these tests.
fn long_lived() -> Value {
    json!({ "liveSessionTtlMs": 3_600_000 })
}

/// `gc_tick` once the grace of every rendition asked for so far has passed.
async fn gc_after_grace(e: &Engine) {
    e.rt.gc_at(now_ms() + RENDITION_GRACE_MS + 1000).await;
}

#[tokio::test]
async fn a_quality_switch_keeps_the_old_run_for_the_grace_window_then_reaps_it() {
    let (e, sid) = with_all_jobs(long_lived()).await;
    let s = e.rt.peek(&sid).unwrap();
    let live = |k: JobKind| e.rt.job(&s.key(k)).is_some();

    // The client moves to the remux variant: the rung's runs stay for an ABR flip back.
    e.rt.note_kind(&s, "remux").unwrap();
    e.rt.gc_tick().await;
    assert!(live(JobKind::Main) && live(JobKind::Early) && live(JobKind::Remux));
    gc_after_grace(&e).await;
    until("the rung's runs", 30, || e.ffmpeg_pids().len() == 1).await;
    assert!(live(JobKind::Remux) && !live(JobKind::Main) && !live(JobKind::Early));

    // Back to the rung through a segment request: the remux run is the one in grace now.
    let path = format!("/api/stream/7/720p/seg-3.m4s?sid={sid}");
    let _ = tokio::time::timeout(Duration::from_secs(1), e.get(&path, "alice-jwt", &[])).await;
    until("the respawned main run", 30, || {
        e.rt.job(&s.key(JobKind::Main))
            .is_some_and(|j| j.producing())
    })
    .await;
    e.rt.gc_tick().await;
    assert!(live(JobKind::Remux));
    gc_after_grace(&e).await;
    until("the remux run", 30, || !live(JobKind::Remux)).await;
    assert!(live(JobKind::Main));
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_prewarmed_switch_target_is_not_throttled_but_an_abandoned_run_is() {
    let (e, sid) = with_all_jobs(long_lived()).await;
    let s = e.rt.peek(&sid).unwrap();
    let remux = e.rt.job(&s.key(JobKind::Remux)).unwrap();
    // Prewarmed while the session has not played anything: it waits for its first request.
    e.rt.throttle_tick().await;
    assert!(!remux.stats().throttled, "prewarm paused before use");
    // Prewarmed after the rung it plays: the switch target again.
    e.rt.note_kind(&s, "720p").unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    e.rt.prewarm_remux(&s, 0.0);
    e.rt.throttle_tick().await;
    assert!(!remux.stats().throttled, "prewarm paused before use");
    // The client plays the rung since: the remux run is abandoned, inside its grace window.
    tokio::time::sleep(Duration::from_millis(5)).await;
    e.rt.note_kind(&s, "720p").unwrap();
    e.rt.throttle_tick().await;
    assert!(remux.stats().throttled, "abandoned run keeps encoding");
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_run_is_reaped_once_its_rung_went_unrequested_for_the_grace_window() {
    let (e, sid) = with_all_jobs(long_lived()).await;
    let s = e.rt.peek(&sid).unwrap();
    let main = || e.rt.job(&s.key(JobKind::Main));
    // Requested, or none requested yet: the open's runs stay however old.
    gc_after_grace(&e).await;
    assert!(main().is_some());
    e.rt.note_kind(&s, &main().unwrap().quality).unwrap();
    gc_after_grace(&e).await;
    assert!(main().is_some());
    // Another rung: the 720p runs go once the grace has passed, not before.
    e.rt.note_kind(&s, "480p").unwrap();
    e.rt.gc_tick().await;
    assert!(main().is_some());
    gc_after_grace(&e).await;
    until("the 720p runs", 30, || main().is_none()).await;
    assert!(e.rt.job(&s.key(JobKind::Early)).is_none());
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_playlist_prewarm_keeps_its_run_without_changing_what_the_session_plays() {
    let (e, file) = engine_of(&fake("hang"), long_lived()).await;
    let sid = open(&e, &file, resume()).await;
    let s = e.rt.peek(&sid).unwrap();
    let main = e.rt.job(&s.key(JobKind::Main));
    until("the open's run", 30, || {
        e.rt.job(&s.key(JobKind::Main))
            .is_some_and(|j| j.producing())
    })
    .await;
    drop(main);
    // The client plays 720p; its remux playlist is loaded with a startAt.
    e.rt.note_kind(&s, "720p").unwrap();
    let r = e
        .get(
            &format!("/api/stream/7/remux/index.m3u8?sid={sid}&startAt=10"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    until("the prewarmed remux run", 30, || {
        e.rt.job(&s.key(JobKind::Remux))
            .is_some_and(|j| j.producing())
    })
    .await;
    e.rt.gc_tick().await;
    assert!(
        e.rt.job(&s.key(JobKind::Remux)).is_some(),
        "prewarm reaped before use"
    );
    assert_eq!(s.served_kind(), SessionKind::Transcode);
    gc_after_grace(&e).await;
    until("the unused prewarm", 30, || {
        e.rt.job(&s.key(JobKind::Remux)).is_none()
    })
    .await;
    assert!(e.rt.job(&s.key(JobKind::Main)).is_some());
    e.rt.shutdown().await;
}

#[tokio::test]
async fn concurrent_sessions_of_one_file_keep_the_runs_of_the_rendition_each_plays() {
    let (e, file) = engine_of(&fake("hang"), long_lived()).await;
    let rung = e.rt.peek(&open(&e, &file, resume()).await).unwrap();
    let remux = e.rt.peek(&open(&e, &file, json!({})).await).unwrap();
    assert_ne!(
        rung.hash, remux.hash,
        "a concurrent playback gets its own runs"
    );
    e.rt.prewarm_remux(&remux, 0.0);
    until("both sessions' runs", 30, || {
        e.rt.job(&rung.key(JobKind::Main))
            .is_some_and(|j| j.producing())
            && e.rt
                .job(&remux.key(JobKind::Remux))
                .is_some_and(|j| j.producing())
    })
    .await;
    e.rt.note_kind(&rung, "720p").unwrap();
    e.rt.note_kind(&remux, "remux").unwrap();
    gc_after_grace(&e).await;
    assert!(e.rt.job(&rung.key(JobKind::Main)).is_some());
    assert!(e.rt.job(&remux.key(JobKind::Remux)).is_some());
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_hung_run_is_killed_after_the_stall_timeout_and_restarts_on_the_next_request() {
    let (e, file) = engine_of(&fake("hang"), json!({ "jobStallTimeoutMs": 1000 })).await;
    let mut ev = e.rt.events.subscribe();
    let sid = open(&e, &file, json!({})).await;
    let s = e.rt.peek(&sid).unwrap();
    e.rt.prewarm_remux(&s, 0.0);
    until("the run", 30, || {
        e.ffmpeg_pids().len() == 1 && e.rt.job(&s.key(JobKind::Remux)).is_some()
    })
    .await;
    let first = e.rt.job(&s.key(JobKind::Remux)).unwrap();
    // 1 s of silence, then the polite stop is ignored and the 2 s grace ends in a kill.
    let (_, state, exit_code, reason) = job_ended(&mut ev).await;
    // A kill is a signal on unix and exit code 1 on windows.
    let code = if cfg!(unix) { None } else { Some(1) };
    assert_eq!(
        (state, exit_code, reason),
        ("Failed".into(), code, Some("stalled".into()))
    );
    assert!(!first.producing());
    gone(&e, "no process left").await;
    // The next request goes through the normal path and starts a new run.
    e.rt.prewarm_remux(&s, 0.0);
    until("the restart", 30, || {
        e.ffmpeg_pids().len() == 1
            && e.rt
                .job(&s.key(JobKind::Remux))
                .is_some_and(|j| !Arc::ptr_eq(&j, &first) && j.producing())
    })
    .await;
    e.rt.stop(&sid, "stopped").await;
    assert!(e.ffmpeg_pids().is_empty());
}

/// The job `sid` opened, once registered: a process is listed before its job is.
async fn primary(e: &Engine, sid: &str) -> Arc<Job> {
    let key = e.rt.peek(sid).unwrap().primary_key();
    until("the job", 30, || {
        e.rt.job(&key).is_some_and(|j| j.producing())
    })
    .await;
    e.rt.job(&key).unwrap()
}

#[tokio::test]
async fn a_run_burning_cpu_without_output_is_not_killed_until_it_goes_idle() {
    // Busy, with no file and no stderr, until told to rest; then it hangs like the real bug.
    let busy = fake("busy");
    let (e, file) = engine_of(&busy, json!({ "jobStallTimeoutMs": 3000 })).await;
    let sid = open(&e, &file, json!({})).await;
    let s = e.rt.peek(&sid).unwrap();
    e.rt.prewarm_remux(&s, 0.0);
    until("the run", 30, || {
        e.ffmpeg_pids().len() == 1 && e.rt.job(&s.key(JobKind::Remux)).is_some()
    })
    .await;
    let job = e.rt.job(&s.key(JobKind::Remux)).unwrap();
    tokio::time::sleep(Duration::from_millis(4500)).await;
    assert!(
        job.producing(),
        "a working encode must survive the stall timeout"
    );
    // Once the CPU goes flat the usual stall kill applies.
    std::fs::write(Path::new(&busy).with_extension("rest"), b"").unwrap();
    until("the stall kill", 60, || !job.producing()).await;
    gone(&e, "no process left").await;
}

#[tokio::test]
async fn a_run_that_keeps_talking_is_not_stalled_and_a_paused_one_is_exempt() {
    let (e, file) = engine_of(&fake("talk"), json!({ "jobStallTimeoutMs": 3000 })).await;
    let sid = open(&e, &file, json!({})).await;
    let s = e.rt.peek(&sid).unwrap();
    e.rt.prewarm_remux(&s, 0.0);
    until("the run", 30, || {
        e.ffmpeg_pids().len() == 1 && e.rt.job(&s.key(JobKind::Remux)).is_some()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(4500)).await;
    assert_eq!(e.ffmpeg_pids().len(), 1);
    e.rt.shutdown().await;

    let (e, file) = engine_of(&fake("hang"), json!({ "jobStallTimeoutMs": 1000 })).await;
    let pinned = json!({ "selection": { "requestedQuality": "720p" } });
    let sid = open(&e, &file, pinned).await;
    primary(&e, &sid).await;
    let r = e
        .control(
            "POST",
            &format!("/v1/sessions/{sid}/command"),
            Some(json!({ "action": "pauseJob" })),
        )
        .await;
    assert_eq!(r.status, 204);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        e.ffmpeg_pids().len(),
        1,
        "a paused run is not a stalled one"
    );
    e.rt.shutdown().await;
    assert!(e.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn an_early_companion_that_outlives_its_media_time_is_killed() {
    // The early run talks every 200 ms: only its natural end may stop it.
    let (e, file) = engine_of(&fake("early"), json!({ "jobStallTimeoutMs": 3000 })).await;
    let mut ev = e.rt.events.subscribe();
    let sid = open(&e, &file, resume()).await;
    let s = e.rt.peek(&sid).unwrap();
    until("both runs", 30, || {
        e.ffmpeg_pids().len() == 2 && e.rt.job(&s.key(JobKind::Early)).is_some()
    })
    .await;
    // The main run stalls, the early one overruns its 2 segments + 1 s of media plus the grace.
    let mut reasons = vec![];
    for _ in 0..2 {
        let (key, _, _, reason) = job_ended(&mut ev).await;
        reasons.push((key.ends_with("-early"), reason.unwrap()));
    }
    reasons.sort();
    assert_eq!(
        reasons,
        [
            (false, "stalled".to_string()),
            (true, "overran".to_string())
        ]
    );
    gone(&e, "no process left").await;
}

#[tokio::test]
async fn cpu_time_grows_for_a_busy_process_and_stays_flat_for_a_hung_one() {
    let rest = fake("busy");
    let busy = Ffmpeg::spawn(&rest, &[]).await.unwrap();
    let idle = Ffmpeg::spawn(&fake("hang"), &[]).await.unwrap();
    until("the busy process burns CPU", 60, || {
        busy.cpu_time_ms().unwrap() >= 300
    })
    .await;
    assert!(idle.cpu_time_ms().unwrap() < 150);
    std::fs::write(Path::new(&rest).with_extension("rest"), b"").unwrap();
    busy.stop().await;
    idle.stop().await;
}

#[tokio::test]
async fn a_process_deaf_to_stop_is_killed_after_the_grace() {
    let p = Ffmpeg::spawn(&fake("hang"), &[]).await.unwrap();
    // It says so once its signal handling is in place.
    until("the handler", 30, || p.stderr_lines() > 0).await;
    let t = std::time::Instant::now();
    p.stop().await;
    assert!(t.elapsed() >= STOP_GRACE);
    assert!(p.exited().is_some());
    // Dropping a running handle kills it too.
    let p = Ffmpeg::spawn(&fake("hang"), &[]).await.unwrap();
    let cpu = p.cpu_time_ms();
    assert!(cpu.is_some());
    drop(p);
}

#[tokio::test]
async fn a_request_waiting_on_a_throttled_run_resumes_it() {
    let (e, file) = engine_of(&fake("hang"), json!({})).await;
    let pinned = json!({ "selection": { "requestedQuality": "720p" } });
    let sid = open(&e, &file, pinned).await;
    let job = primary(&e, &sid).await;
    assert!(e.rt.pause_job(&e.rt.peek(&sid).unwrap(), true).await);
    assert!(job.stats().throttled);
    let path = format!("/api/stream/7/720p/seg-3.m4s?sid={sid}");
    let _ = tokio::time::timeout(Duration::from_secs(1), e.get(&path, "alice-jwt", &[])).await;
    assert!(!job.stats().throttled, "the waiter must wake the run");
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_client_dropping_a_waiting_segment_request_is_reported() {
    let (e, file) = engine_of(&fake("hang"), json!({})).await;
    let pinned = json!({ "selection": { "requestedQuality": "720p" } });
    let sid = open(&e, &file, pinned).await;
    let mut ev = e.rt.events.subscribe();
    let path = format!("/api/stream/7/720p/seg-3.m4s?sid={sid}");
    let _ = tokio::time::timeout(Duration::from_millis(1500), e.get(&path, "alice-jwt", &[])).await;
    let abandoned = event(&mut ev, 30, |e| {
        matches!(e, EngineEvent::SegmentAbandoned { .. })
    })
    .await;
    let EngineEvent::SegmentAbandoned {
        session_id,
        index,
        waited_ms,
        ..
    } = abandoned
    else {
        unreachable!()
    };
    assert_eq!((session_id, index), (sid, 3));
    assert!((1000.0..5000.0).contains(&waited_ms), "waited {waited_ms}");
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_request_the_client_moved_away_from_is_not_reported() {
    let (e, file) = engine_of(&fake("hang"), json!({})).await;
    let pinned = json!({ "selection": { "requestedQuality": "720p" } });
    let sid = open(&e, &file, pinned).await;
    let mut ev = e.rt.events.subscribe();
    let get = |n: u32| format!("/api/stream/7/720p/seg-{n}.m4s?sid={sid}");
    let (a, b) = (get(3), get(12));
    let first = tokio::time::timeout(Duration::from_millis(1500), e.get(&a, "alice-jwt", &[]));
    let seeked = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ =
            tokio::time::timeout(Duration::from_millis(1200), e.get(&b, "alice-jwt", &[])).await;
    };
    let _ = tokio::join!(first, seeked);
    let abandoned = event(&mut ev, 30, |e| {
        matches!(e, EngineEvent::SegmentAbandoned { .. })
    })
    .await;
    assert!(matches!(
        abandoned,
        EngineEvent::SegmentAbandoned { index: 12, .. }
    ));
    while let Ok(e) = ev.try_recv() {
        assert!(!matches!(e, EngineEvent::SegmentAbandoned { index: 3, .. }));
    }
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_hardware_failure_after_segments_restarts_the_rung_on_a_fresh_init() {
    let hw = host(HwAccel::Vaapi, "/dev/dri/renderD128", "signal");
    let e = engine_with(hw, &fake("hwlate"), json!({})).await;
    let file = e.root.join("movie.mkv");
    std::fs::write(&file, b"x").unwrap();
    e.stub.file(7, &file);
    e.stub.grant("alice-jwt", "alice");
    let mut ev = e.rt.events.subscribe();
    let sid = open(
        &e,
        &file,
        json!({ "selection": { "requestedQuality": "720p" } }),
    )
    .await;
    let fell = event(&mut ev, 60, |e| matches!(e, EngineEvent::HwFallback { .. })).await;
    assert!(
        matches!(&fell, EngineEvent::HwFallback { session_id, .. } if session_id.as_deref() == Some(&sid))
    );
    let s = e.rt.peek(&sid).unwrap();
    let key = s.key(JobKind::Main);
    until("the CPU run", 30, || {
        e.rt.job(&key)
            .is_some_and(|j| j.hw == HwAccel::None && j.has(0, 2))
    })
    .await;
    let job = e.rt.job(&key).unwrap();
    // The vaapi run's two segments and its init are gone: the CPU run starts at the first gap.
    assert_eq!(job.start_segment, 2);
    assert!(!job.has(0, 0) && !job.has(0, 1));
    assert_eq!(
        std::fs::read(job.dir.join("init.mp4")).unwrap(),
        b"cpu-init"
    );
    assert_eq!(std::fs::read(job.dir.join("encoder")).unwrap(), b"None");
    // A playlist fetched after the fallback names URIs no cache holds the hardware init under.
    let url = format!("/api/stream/7/720p/index.m3u8?sid={sid}");
    let list = e.get(&url, "alice-jwt", &[]).await.text();
    assert!(
        list.contains(&format!("init.mp4?token=alice-jwt&sid={sid}&g=1\"")),
        "{list}"
    );
    e.rt.shutdown().await;
}

#[tokio::test]
async fn audio_waiting_on_a_failed_hardware_run_is_retried_not_missing() {
    let hw = host(HwAccel::Vaapi, "/dev/dri/renderD128", "signal");
    let e = engine_with(hw, &fake("hwlate"), json!({})).await;
    let file = e.root.join("movie.mkv");
    std::fs::write(&file, b"x").unwrap();
    e.stub.file(7, &file);
    e.stub.grant("alice-jwt", "alice");
    let mut two = info();
    let second = json!({ "streamIndex": 2, "codec": "aac", "language": "fra", "channels": 2,
        "sampleRate": 48000 });
    two["audio"].as_array_mut().unwrap().push(second);
    let two = serde_json::from_value(two).unwrap();
    let pinned = json!({ "selection": { "requestedQuality": "720p" } });
    let s = e.open(7, &file, &two, "alice", pinned).await;
    let sid = s["sessionId"].as_str().unwrap();
    // The failed run wrote video segment 0, so the CPU one starts past the audio asked.
    let url = format!("/api/stream/7/audio/1/seg-0000.m4s?sid={sid}");
    let r = e.get(&url, "alice-jwt", &[]).await;
    assert_eq!(r.status, 503, "{}", r.text());
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_local_hardware_fallback_of_a_pinned_session_restarts_the_download() {
    let hw = host(HwAccel::Vaapi, "/dev/dri/renderD128", "signal");
    let e = engine_with(hw, &fake("hwlate"), json!({})).await;
    let file = e.root.join("movie.mkv");
    std::fs::write(&file, b"x").unwrap();
    e.stub.file(7, &file);
    e.stub.grant("alice-jwt", "alice");
    let mut ev = e.rt.events.subscribe();
    let sid = open(
        &e,
        &file,
        json!({ "pinned": true, "selection": { "requestedQuality": "720p" } }),
    )
    .await;
    let init = format!("/api/stream/7/720p/init.mp4?sid={sid}");
    let held = e.get(&init, "alice-jwt", &[]).await;
    assert_eq!(
        (held.status, held.body.as_ref()),
        (200, b"vaapi-init".as_ref())
    );
    event(&mut ev, 60, |e| matches!(e, EngineEvent::HwFallback { .. })).await;
    let s = e.rt.peek(&sid).unwrap();
    let key = s.key(JobKind::Main);
    until("the CPU run", 30, || {
        e.rt.job(&key)
            .is_some_and(|j| j.hw == HwAccel::None && j.has(0, 2))
    })
    .await;
    let seg = format!("/api/stream/7/720p/seg-0002.m4s?sid={sid}");
    let list = format!("/api/stream/7/720p/index.m3u8?sid={sid}");
    for url in [&seg, &list] {
        let r = e.get(url, "alice-jwt", &[]).await;
        assert_eq!(r.status, 409, "{url}: {}", r.text());
        assert_eq!(r.json()["code"], "download_restart");
    }
    let fresh = e.get(&init, "alice-jwt", &[]).await;
    assert_eq!(
        (fresh.status, fresh.body.as_ref()),
        (200, b"cpu-init".as_ref())
    );
    assert_eq!(e.get(&list, "alice-jwt", &[]).await.status, 200);
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_local_hardware_fallback_of_a_pinned_session_arms_the_init_guard() {
    let hw = host(HwAccel::Vaapi, "/dev/dri/renderD128", "signal");
    let e = engine_with(hw, &fake("hwfail"), json!({})).await;
    let file = e.root.join("movie.mkv");
    std::fs::write(&file, b"x").unwrap();
    e.stub.file(7, &file);
    e.stub.grant("alice-jwt", "alice");
    let sid = open(&e, &file, json!({ "pinned": true })).await;
    let s = e.rt.peek(&sid).unwrap();
    // The client holds the init of a rung; no run has started yet.
    s.guard_record("720p|init.mp4", "held");
    assert!(!s.guard_needs("720p|init.mp4"));
    let url = format!(
        "{}/api/stream/7/720p/seg-0000.m4s?sid={sid}&token=alice-jwt",
        e.base
    );
    let ask = tokio::spawn(async move { http("GET", &url, &[], None).await });
    until("the guard is armed", 30, || s.guard_needs("720p|init.mp4")).await;
    ask.abort();
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_prewarm_after_a_fallback_stays_on_the_cpu() {
    let hw = host(HwAccel::Vaapi, "/dev/dri/renderD128", "signal");
    let e = engine_with(hw, &fake("hwfail"), json!({})).await;
    let file = e.root.join("movie.mkv");
    std::fs::write(&file, b"x").unwrap();
    e.stub.file(7, &file);
    e.stub.grant("alice-jwt", "alice");
    let mut ev = e.rt.events.subscribe();
    let sid = open(
        &e,
        &file,
        json!({ "selection": { "requestedQuality": "720p" } }),
    )
    .await;
    event(&mut ev, 60, |e| matches!(e, EngineEvent::HwFallback { .. })).await;
    let s = e.rt.peek(&sid).unwrap();
    let key = s.key(JobKind::Main);
    until("the CPU run", 30, || {
        e.rt.job(&key)
            .is_some_and(|j| j.hw == HwAccel::None && j.producing())
    })
    .await;
    e.rt.job(&key).unwrap().kill().await;
    while ev.try_recv().is_ok() {}
    e.rt.prewarm(&s, Some("720p"), None);
    let started = event(&mut ev, 60, |e| matches!(e, EngineEvent::JobStarted { .. })).await;
    assert!(matches!(
        started,
        EngineEvent::JobStarted {
            hw_accel: HwAccel::None,
            ..
        }
    ));
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_hardware_failure_does_not_stop_the_next_run_from_trying_the_gpu() {
    let hw = host(HwAccel::Vaapi, "/dev/dri/renderD128", "signal");
    let e = engine_with(hw, &fake("hwfail"), json!({})).await;
    let file = e.root.join("movie.mkv");
    std::fs::write(&file, b"x").unwrap();
    e.stub.file(7, &file);
    e.stub.grant("alice-jwt", "alice");
    let mut ev = e.rt.events.subscribe();
    let pinned = || json!({ "selection": { "requestedQuality": "720p" } });
    let first = open(&e, &file, pinned()).await;
    event(&mut ev, 60, |e| matches!(e, EngineEvent::HwFallback { .. })).await;
    let second = open(&e, &file, pinned()).await;
    event(&mut ev, 60, |e| matches!(e, EngineEvent::HwFallback { .. })).await;
    e.rt.stop(&first, "stopped").await;
    e.rt.stop(&second, "stopped").await;
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_session_starting_at_zero_spawns_one_run_not_an_early_companion_first() {
    let (e, file) = engine_of(&fake("hang"), json!({})).await;
    let sid = open(&e, &file, json!({})).await;
    let s = e.rt.peek(&sid).unwrap();
    let get = |name: &str| format!("/api/stream/7/720p/{name}?sid={sid}");
    let wait = Duration::from_millis(500);
    let _ = tokio::time::timeout(wait, e.get(&get("init.mp4"), "alice-jwt", &[])).await;
    assert!(
        e.rt.job(&s.key(JobKind::Early)).is_none(),
        "no early companion at 0"
    );
    assert_eq!(
        e.ffmpeg_pids().len(),
        1,
        "the init request starts the main run"
    );
    let _ = tokio::time::timeout(wait, e.get(&get("seg-0.m4s"), "alice-jwt", &[])).await;
    assert_eq!(e.ffmpeg_pids().len(), 1, "seg-0 reuses it");
    e.rt.shutdown().await;
}

#[cfg(unix)]
fn burn() -> Value {
    json!({
        "selection": { "requestedQuality": "720p", "burnInSubtitleId": 2, "burnInIsText": true },
        "burnIn": { "type": "text", "filter": "subtitles='/s/fr.srt'" },
    })
}

#[cfg(unix)]
fn main_cmd(e: &Engine) -> Vec<String> {
    e.ffmpeg_procs().into_iter().map(|p| p.2).collect()
}

#[cfg(unix)]
async fn soft_then_burn(replace: bool) -> (Engine, Value, Value) {
    let (e, file) = engine_of(&fake("hang"), json!({})).await;
    let info = serde_json::from_value(info()).unwrap();
    let soft = e
        .open(
            7,
            &file,
            &info,
            "alice",
            json!({ "selection": { "requestedQuality": "720p" } }),
        )
        .await;
    let soft_s = e.rt.peek(soft["sessionId"].as_str().unwrap()).unwrap();
    until("the soft run", 30, || {
        e.rt.job(&soft_s.key(JobKind::Main))
            .is_some_and(|j| j.producing())
    })
    .await;
    assert!(main_cmd(&e).iter().all(|c| !c.contains("subtitles=")));
    let mut extra = burn();
    if replace {
        extra["replaces"] = soft["sessionId"].clone();
    }
    let hard = e.open(7, &file, &info, "alice", extra).await;
    (e, soft, hard)
}

#[cfg(unix)]
#[tokio::test]
async fn a_burn_in_session_replacing_a_soft_one_gets_its_own_hash_and_job() {
    let (e, soft, hard) = soft_then_burn(true).await;
    assert_ne!(soft["profileHash"], hard["profileHash"]);
    let s = e.rt.peek(hard["sessionId"].as_str().unwrap()).unwrap();
    until("the burn-in run", 30, || {
        e.rt.job(&s.key(JobKind::Main))
            .is_some_and(|j| j.producing())
    })
    .await;
    // The soft run serves nobody any more: only the burn-in runs are left.
    until("the soft run stopped", 30, || {
        let c = main_cmd(&e);
        !c.is_empty() && c.iter().all(|c| c.contains("subtitles="))
    })
    .await;
    let soft_key = e.rt.peek(soft["sessionId"].as_str().unwrap());
    assert!(soft_key.is_none(), "the replaced session is retired");
}

#[cfg(unix)]
#[tokio::test]
async fn a_burn_in_session_beside_a_soft_one_gets_its_own_hash_and_job() {
    let (e, soft, hard) = soft_then_burn(false).await;
    assert_ne!(soft["profileHash"], hard["profileHash"]);
    // The soft one is a different session with a different hash: no instance suffix is needed.
    assert!(!hard["profileHash"].as_str().unwrap().contains("~i"));
    let s = e.rt.peek(hard["sessionId"].as_str().unwrap()).unwrap();
    until("both runs", 30, || {
        let c = main_cmd(&e);
        e.rt.job(&s.key(JobKind::Main))
            .is_some_and(|j| j.producing())
            && c.iter().any(|c| c.contains("subtitles="))
            && c.iter().any(|c| !c.contains("subtitles="))
    })
    .await;
}

#[tokio::test]
async fn a_run_that_produces_no_media_is_discarded_and_answers_404() {
    let (e, file) = engine_of(&fake("nomedia"), json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let sid = open(&e, &file, resume()).await;
    let s = e.rt.peek(&sid).unwrap();
    loop {
        let (key, state, code, reason) = job_ended(&mut rx).await;
        assert_eq!(
            (state.as_str(), code, reason.as_deref()),
            ("Failed", Some(0), Some("no-media"))
        );
        if key == s.job_key() {
            break;
        }
    }
    let dir = e.rt.cache.rung_dir(
        s.owner.as_deref(),
        s.media_file_id,
        &s.cache_hash(JobKind::Main),
        "720p",
    );
    let left: Vec<_> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert!(left.is_empty(), "{left:?}");
    let base = "/api/stream/7/720p";
    let seg = format!("{base}/seg-0030.m4s?sid={sid}");
    let r = e.get(&seg, "alice-jwt", &[]).await;
    assert_eq!(r.status, 404);
}

#[tokio::test]
async fn a_playing_software_run_saturates_the_cpu_budget_and_a_paused_viewer_does_not() {
    let (e, file) = engine_of(&fake("hang"), json!({})).await;
    e.rt.slots.set_size(Some(1));
    let sid = open(
        &e,
        &file,
        json!({ "selection": { "requestedQuality": "720p" } }),
    )
    .await;
    primary(&e, &sid).await;
    let s = e.rt.peek(&sid).unwrap();
    let beat = |state: &str| fliks_engine_core::api::HeartbeatRequest {
        state: Some(state.into()),
        ..Default::default()
    };
    e.rt.heartbeat(&s, &beat("paused"));
    e.rt.throttle_tick().await;
    assert!(!e.rt.slots.cpu_saturated(now_ms()), "nobody plays");
    e.rt.heartbeat(&s, &beat("playing"));
    e.rt.throttle_tick().await;
    assert!(
        e.rt.slots.cpu_saturated(now_ms()),
        "one run on a budget of one"
    );
    assert!(
        !e.rt.slots.cpu_saturated(now_ms() + 30_001),
        "held 30 s, no more"
    );
    e.rt.shutdown().await;
}

#[tokio::test]
async fn replacing_a_sibling_session_removes_its_cache_and_spares_the_owners() {
    let (e, file) = engine_of(&fake("hang"), long_lived()).await;
    let owner_sid = open(&e, &file, resume()).await;
    let mut sid = open(&e, &file, resume()).await;
    for _ in 0..5 {
        let s = e.rt.peek(&sid).unwrap();
        assert!(s.hash.contains("~i"));
        e.rt.prewarm_remux(&s, 0.0);
        let key = s.key(JobKind::Remux);
        until("the remux run", 30, || e.rt.job(&key).is_some()).await;
        let job = e.rt.job(&key).unwrap();
        std::fs::create_dir_all(&job.dir).unwrap();
        sid = open(&e, &file, json!({ "replaces": sid })).await;
        until("the sibling's cache", 30, || !job.dir.exists()).await;
        assert!(!job.producing());
        assert!(e.rt.peek(&owner_sid).is_some());
    }
}

#[cfg(unix)]
async fn embedded_burn_in(mode: &str) -> (Engine, String) {
    let (e, file) = engine_of(&fake(mode), json!({})).await;
    let mut i = info();
    i["subtitles"] = json!([{ "streamIndex": 2, "codec": "subrip", "language": "eng",
        "forced": false, "hearingImpaired": false, "isImageBased": false }]);
    i["attachments"] = json!(1);
    let info = serde_json::from_value(i).unwrap();
    let extra = json!({
        "selection": { "requestedQuality": "720p", "burnInSubtitleId": 2, "burnInIsText": true },
        "burnIn": { "type": "text", "text": { "ordinal": 0 } },
    });
    let s = e.open(7, &file, &info, "alice", extra).await;
    (e, s["sessionId"].as_str().unwrap().into())
}

#[cfg(unix)]
#[tokio::test]
async fn an_embedded_text_burn_in_run_starts_on_the_extract_and_the_video_fonts() {
    let (e, _) = embedded_burn_in("sub").await;
    until("the burn-in run", 30, || !main_cmd(&e).is_empty()).await;
    let dir = e.root.join("subtitles/v4/7");
    let cmd = main_cmd(&e).join("\n");
    assert!(
        cmd.contains(&format!("subtitles='{}", dir.join("2.ass").display()))
            && cmd.contains(&format!(":fontsdir='{}'", dir.join("fonts").display()))
            && cmd.contains(":wrap_unicode=1"),
        "{cmd}"
    );
    assert_eq!(std::fs::read_to_string(dir.join("fonts/0")).unwrap(), "0");
    e.rt.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_extract_answers_500_and_starts_no_run() {
    let (e, sid) = embedded_burn_in("failsub").await;
    let r = e
        .get(
            &format!("/api/stream/7/720p/seg-0000.m4s?sid={sid}"),
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(r.status, 500, "{}", r.text());
    assert!(main_cmd(&e).is_empty());
    e.rt.shutdown().await;
}
