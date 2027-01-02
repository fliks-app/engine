//! Background jobs against the `fake-ffmpeg` test binary: a sprite job end to end, dedupe,
//! progress, cancel, shutdown, failures, the disk check and playback preempting a job; scan,
//! fingerprint and subtitle extraction jobs (success, failure, cancel, slots, pause).
mod runtime_common;
use fliks_engine_core::api::{EngineEvent, HwAccel};
use runtime_common::*;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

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

/// An engine whose ffmpeg, ffprobe and fpcalc are `mode`'s fake, with `streaming` merged into its
/// config, and a media file per id.
async fn engine_of(mode: &str, streaming: Value) -> (Engine, PathBuf) {
    engine_on(&fake(mode), streaming).await
}

/// `engine_of` over any tool binary, used for all three tools.
async fn engine_on(f: &str, streaming: Value) -> (Engine, PathBuf) {
    engine_on_host(f, streaming, HwAccel::None, &[]).await
}

/// `engine_on` on a host detected as `hw`, whose boot probe disabled the decoders `disabled`.
async fn engine_on_host(
    f: &str,
    streaming: Value,
    hw: HwAccel,
    disabled: &[&str],
) -> (Engine, PathBuf) {
    let pause = if cfg!(unix) { "signal" } else { "stdin" };
    let e = engine_with_tools(
        host_without(hw, "/dev/dri/renderD128", pause, disabled),
        f,
        f,
        f,
        json!({}),
    )
    .await;
    let mut config = e.control("GET", "/v1/config", None).await.json();
    config["revision"] = json!(2);
    for (k, v) in streaming.as_object().unwrap() {
        config["streaming"][k] = v.clone();
    }
    assert_eq!(
        e.control("PUT", "/v1/config", Some(config)).await.status,
        200
    );
    let file = e.root.join("movie.mkv");
    std::fs::write(&file, b"x").unwrap();
    for id in [7, 8, 9] {
        e.stub.file(id, &file);
    }
    e.stub.grant("alice-jwt", "alice");
    (e, file)
}

async fn submit(e: &Engine, id: u32, file: &std::path::Path, force: bool) -> String {
    submit_info(e, id, file, force, info()).await
}

async fn submit_info(
    e: &Engine,
    id: u32,
    file: &std::path::Path,
    force: bool,
    info: Value,
) -> String {
    let r = e
        .control(
            "POST",
            "/v1/jobs",
            Some(json!({
                "kind": { "type": "Sprite", "info": info },
                "media": { "mediaFileId": id, "path": file }, "force": force,
            })),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    r.json()["jobId"].as_str().unwrap().into()
}

async fn job(e: &Engine, id: &str) -> Value {
    e.control("GET", &format!("/v1/jobs/{id}"), None)
        .await
        .json()
}

/// The `BgJobProgress` percentages of `id` (the events a state or device change forces are left
/// out: they are not the 1/s ticks), then its `BgJobDone`.
async fn done(rx: &mut broadcast::Receiver<EngineEvent>, id: &str) -> (Vec<f64>, EngineEvent) {
    let mut progress = vec![];
    let mut last = None;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(120), rx.recv())
            .await
            .expect("BgJobDone")
            .unwrap();
        match &ev {
            EngineEvent::BgJobProgress {
                job_id,
                pct,
                state,
                device,
                ..
            } if job_id == id => {
                if last.replace((*state, *device)) == Some((*state, *device)) {
                    progress.push(*pct);
                }
            }
            EngineEvent::BgJobDone { job_id, .. } if job_id == id => return (progress, ev),
            _ => {}
        }
    }
}

fn done_json(ev: &EngineEvent) -> Value {
    serde_json::to_value(ev).unwrap()
}

#[tokio::test]
async fn an_ended_job_is_kept_for_ten_minutes_then_trimmed() {
    let (e, file) = engine_of("sprite", json!({ "ffmpegSlots": 3 })).await;
    let mut rx = e.rt.events.subscribe();
    let id = submit(&e, 7, &file, false).await;
    done(&mut rx, &id).await;
    let now = fliks_engine::runtime::now_ms();
    let kept = fliks_engine::jobs::KEEP_ENDED_FOR.as_millis() as i64;
    e.rt.jobs.trim_ended_at(now + kept - 5_000);
    assert_eq!(job(&e, &id).await["state"], "done");
    e.rt.jobs.trim_ended_at(now + kept + 5_000);
    assert_eq!(
        e.control("GET", &format!("/v1/jobs/{id}"), None)
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn sprite_job_runs_dedupes_reports_progress_and_is_served() {
    let (e, file) = engine_of("sprite", json!({ "ffmpegSlots": 3 })).await;
    let mut rx = e.rt.events.subscribe();
    let t0 = Instant::now();
    let id = submit(&e, 7, &file, false).await;
    assert_eq!(submit(&e, 7, &file, false).await, id, "in-flight dedupe");
    let (progress, ev) = done(&mut rx, &id).await;
    let meta =
        json!({ "interval": 2, "columns": 10, "thumbWidth": 240, "thumbHeight": 135, "count": 60 });
    assert_eq!(
        done_json(&ev),
        json!({ "type": "BgJobDone", "jobId": id, "state": "done",
            "result": { "type": "Sprite", "sprite": meta } })
    );
    assert!(!progress.is_empty() && progress.iter().all(|p| (0.0..=99.0).contains(p)));
    assert!(
        progress.len() as f64 <= t0.elapsed().as_secs_f64() + 1.0,
        "at most 1/s"
    );
    let snap = job(&e, &id).await;
    assert_eq!(
        (snap["state"].as_str(), snap["pct"].as_f64()),
        (Some("done"), Some(100.0))
    );
    assert_eq!(snap["kind"], "Sprite");
    let list = e.control("GET", "/v1/jobs", None).await.json();
    assert_eq!(list.as_array().unwrap().len(), 1);
    let j = e
        .get("/api/stream/7/thumbnails/sprite.json", "alice-jwt", &[])
        .await;
    assert_eq!((j.status, j.json()), (200, meta.clone()));
    let jpg = e
        .get("/api/stream/7/thumbnails/sprite.jpg", "alice-jwt", &[])
        .await;
    assert_eq!(jpg.header("content-type").as_deref(), Some("image/jpeg"));
    assert_eq!(
        jpg.header("cache-control").as_deref(),
        Some("private, max-age=86400")
    );
    assert_eq!(&jpg.body[..2], &[0xFF, 0xD8]);
    let dir = e.root.join("sprites/v1/7");
    let left: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|d| d.unwrap().file_name())
        .collect();
    assert_eq!(left.len(), 2, "frames removed: {left:?}");
    assert_eq!(
        std::fs::read_to_string(pass_log(&file)).unwrap(),
        "keyframes\n",
        "one pass; `auto` saw a keyframe every interval"
    );
    assert!(seek_log(&file).is_empty(), "the pass wrote every frame");
    // Already generated: answered from sprite.json without a run.
    let again = submit(&e, 7, &file, false).await;
    assert_ne!(again, id);
    let (_, ev) = done(&mut rx, &again).await;
    assert_eq!(done_json(&ev)["result"]["sprite"], meta);
    let r = e
        .control("POST", "/v1/invalidate", Some(json!({ "mediaFileId": 7 })))
        .await;
    assert_eq!(r.status, 200);
    let gone = e
        .get("/api/stream/7/thumbnails/sprite.json", "alice-jwt", &[])
        .await;
    assert_eq!(gone.status, 404);
    assert!(e.ffmpeg_pids().is_empty());
}

async fn submit_at(e: &Engine, id: u32, file: &std::path::Path, priority: &str) -> String {
    let r = e
        .control(
            "POST",
            "/v1/jobs",
            Some(json!({
                "kind": { "type": "Sprite", "info": info() },
                "media": { "mediaFileId": id, "path": file }, "priority": priority,
            })),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    r.json()["jobId"].as_str().unwrap().into()
}

#[tokio::test]
async fn a_more_urgent_job_starts_past_the_running_ones_and_a_queued_hit_is_raised() {
    let (e, file) = engine_of("hangsprite", json!({ "ffmpegSlots": 2 })).await;
    let (a, b) = (
        submit_at(&e, 7, &file, "low").await,
        submit_at(&e, 8, &file, "low").await,
    );
    until("frame runs", 30, || !e.ffmpeg_pids().is_empty()).await;
    let queued = submit_at(&e, 9, &file, "low").await;
    assert_eq!(job(&e, &queued).await["state"], "queued");
    let same = submit_at(&e, 9, &file, "normal").await;
    assert_eq!(same, queued, "an identical request is the same job");
    until_async("raised past the two low jobs", 30, || async {
        job(&e, &queued).await["state"] == "running"
    })
    .await;
    assert_eq!(job(&e, &queued).await["priority"], "normal");
    let high = submit_at(&e, 10, &file, "high").await;
    until_async("high past the three running", 30, || async {
        job(&e, &high).await["state"] == "running"
    })
    .await;
    for id in [a, b, queued, high] {
        e.control("DELETE", &format!("/v1/jobs/{id}"), None).await;
    }
}

/// Opens a direct-play session of file 7: a video session reading the library, which holds.
#[cfg(unix)]
async fn hold(e: &Engine, file: &std::path::Path) {
    let info = serde_json::from_value(info()).unwrap();
    let client = json!({ "device": {
        "directPlayProfiles": [{ "containers": ["mkv"], "videoCodecs": ["h264", ""], "audioCodecs": ["aac"] }],
        "rejectCopy": false, "deviceType": "desktop",
    } });
    e.open(7, file, &info, "alice", client).await;
    assert!(e.rt.slots.held());
}

#[cfg(unix)]
#[tokio::test]
async fn a_held_job_reports_paused_and_a_high_request_releases_it() {
    let (e, file) = engine_of("hangsprite", json!({ "ffmpegSlots": 2 })).await;
    hold(&e, &file).await;
    let id = submit_at(&e, 8, &file, "normal").await;
    until_async("paused by the hold before any run", 30, || async {
        job(&e, &id).await["state"] == "paused"
    })
    .await;
    assert!(frame_states(&e).is_empty(), "no run started");
    assert_eq!(submit_at(&e, 8, &file, "high").await, id);
    until("a frame run", 30, || frame_states(&e).len() == 1).await;
    let j = job(&e, &id).await;
    assert_eq!(
        (j["state"].as_str(), j["priority"].as_str()),
        (Some("running"), Some("high"))
    );
    e.control("DELETE", &format!("/v1/jobs/{id}"), None).await;
}

async fn raise_to(e: &Engine, id: &str, priority: &str) -> Res {
    let body = json!({ "priority": priority });
    e.control("POST", &format!("/v1/jobs/{id}/priority"), Some(body))
        .await
}

#[cfg(unix)]
#[tokio::test]
async fn raising_a_held_begun_job_resumes_it_without_a_restart() {
    let (e, file) = engine_of("hangsprite", json!({ "ffmpegSlots": 2 })).await;
    let id = submit_at(&e, 8, &file, "normal").await;
    until("a frame run", 30, || frame_states(&e).len() == 1).await;
    let pids = e.ffmpeg_pids();
    hold(&e, &file).await;
    until_async("paused by the hold", 30, || async {
        job(&e, &id).await["state"] == "paused"
    })
    .await;
    assert_eq!(raise_to(&e, &id, "low").await.json()["priority"], "normal");
    assert_eq!(job(&e, &id).await["state"], "paused", "lowering is a no-op");
    let r = raise_to(&e, &id, "high").await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json()["priority"], "high");
    until_async("resumed", 30, || async {
        job(&e, &id).await["state"] == "running"
    })
    .await;
    assert!(frame_states(&e).iter().all(|s| !s.starts_with('T')));
    assert_eq!(e.ffmpeg_pids(), pids, "the run was not restarted");
    e.control("DELETE", &format!("/v1/jobs/{id}"), None).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_raised_begun_job_takes_the_freed_slot_before_a_later_high_job() {
    let (e, file) = engine_of("hangsprite", json!({ "ffmpegSlots": 1 })).await;
    let a = submit_at(&e, 7, &file, "normal").await;
    until("a frame run", 30, || frame_states(&e).len() == 1).await;
    let b = submit_at(&e, 8, &file, "low").await;
    until("b waits for the slot", 30, || e.rt.slots.waiting() == 1).await;
    assert_eq!(raise_to(&e, &b, "high").await.status, 200);
    let c = submit_at(&e, 9, &file, "high").await;
    until("c waits for the slot", 30, || e.rt.slots.waiting() == 2).await;
    e.control("DELETE", &format!("/v1/jobs/{a}"), None).await;
    until("b's run", 30, || frame_states(&e).len() == 1).await;
    let cmds: Vec<String> = e.ffmpeg_procs().into_iter().map(|p| p.2).collect();
    assert!(cmds[0].contains("/sprites/v1/8/"), "b runs first: {cmds:?}");
    for id in [b, c] {
        e.control("DELETE", &format!("/v1/jobs/{id}"), None).await;
    }
}

#[tokio::test]
async fn raising_a_waiting_job_reorders_it_and_an_unknown_or_ended_one_is_404() {
    let (e, file) = engine_of("hangsprite", json!({ "ffmpegSlots": 2 })).await;
    let (a, b) = (
        submit_at(&e, 7, &file, "low").await,
        submit_at(&e, 8, &file, "low").await,
    );
    until("frame runs", 30, || !e.ffmpeg_pids().is_empty()).await;
    let queued = submit_at(&e, 9, &file, "low").await;
    assert_eq!(job(&e, &queued).await["state"], "queued");
    assert_eq!(raise_to(&e, &queued, "low").await.json()["state"], "queued");
    let r = raise_to(&e, &queued, "normal").await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json()["priority"], "normal");
    until_async("raised past the two low jobs", 30, || async {
        job(&e, &queued).await["state"] == "running"
    })
    .await;
    assert_eq!(raise_to(&e, "nope", "high").await.status, 404);
    e.control("DELETE", &format!("/v1/jobs/{a}"), None).await;
    assert_eq!(raise_to(&e, &a, "high").await.status, 404, "ended");
    for id in [b, queued] {
        e.control("DELETE", &format!("/v1/jobs/{id}"), None).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn held_jobs_do_not_serialise_the_high_ones_behind_a_long_high_job() {
    let (e, file) = engine_of("hangsprite", json!({ "ffmpegSlots": 2 })).await;
    hold(&e, &file).await;
    let normals = [
        submit_at(&e, 8, &file, "normal").await,
        submit_at(&e, 9, &file, "normal").await,
    ];
    let first = submit_at(&e, 10, &file, "high").await;
    until_async("the first high job runs", 30, || async {
        job(&e, &first).await["state"] == "running"
    })
    .await;
    let second = submit_at(&e, 11, &file, "high").await;
    until_async("the second high job starts", 30, || async {
        job(&e, &second).await["state"] == "running"
    })
    .await;
    for id in normals.iter().chain([&first, &second]) {
        e.control("DELETE", &format!("/v1/jobs/{id}"), None).await;
    }
}

#[tokio::test]
async fn a_forced_request_never_lands_on_a_plain_job() {
    let (e, file) = engine_of("hangsprite", json!({ "ffmpegSlots": 2 })).await;
    let plain = submit(&e, 7, &file, false).await;
    let forced = submit(&e, 7, &file, true).await;
    assert_ne!(plain, forced);
    assert_eq!(submit(&e, 7, &file, true).await, forced);
    e.rt.shutdown().await;
}

#[tokio::test]
async fn cancel_a_queued_and_a_running_job_then_shutdown() {
    let (e, file) = engine_of("hangsprite", json!({ "ffmpegSlots": 2 })).await;
    let mut rx = e.rt.events.subscribe();
    let a = submit(&e, 7, &file, false).await;
    let b = submit(&e, 8, &file, false).await;
    let c = submit(&e, 9, &file, false).await;
    until("frame runs", 30, || !e.ffmpeg_pids().is_empty()).await;
    assert_eq!(job(&e, &c).await["state"], "queued", "two jobs run at once");
    assert_eq!(
        e.control("DELETE", &format!("/v1/jobs/{c}"), None)
            .await
            .status,
        204
    );
    assert_eq!(job(&e, &c).await["state"], "cancelled");
    assert_eq!(
        e.control("DELETE", &format!("/v1/jobs/{a}"), None)
            .await
            .status,
        204
    );
    let (_, ev) = done(&mut rx, &a).await;
    assert_eq!(done_json(&ev)["state"], "cancelled");
    assert_eq!(job(&e, &a).await["error"], "cancelled");
    assert_eq!(e.control("DELETE", "/v1/jobs/nope", None).await.status, 404);
    e.rt.shutdown().await;
    assert_eq!(job(&e, &b).await["state"], "cancelled");
    assert!(e.ffmpeg_pids().is_empty(), "runs killed on shutdown");
}

#[tokio::test]
async fn a_remux_open_runs_the_queued_scan_it_needs_at_once() {
    // Two fingerprints whose fpcalc hangs hold both job places and the one background slot.
    let (e, file) = engine_of("hangfp", json!({ "ffmpegSlots": 1 })).await;
    let head = json!({ "type": "Fingerprint", "window": { "type": "head" } });
    let a = post(&e, 7, &file, head.clone()).await.json()["jobId"].clone();
    let b = post(&e, 8, &file, head).await.json()["jobId"].clone();
    until("fingerprint runs", 30, || !e.ffmpeg_pids().is_empty()).await;
    let scan = post(&e, 9, &file, json!({ "type": "Scan", "info": info() })).await;
    let scan = scan.json()["jobId"].as_str().unwrap().to_string();
    assert_eq!(
        job(&e, &scan).await["state"],
        "queued",
        "behind two jobs and the slot"
    );
    let info = serde_json::from_value(info()).unwrap();
    let copy = json!({ "device": {
        "directPlayProfiles": [{ "containers": ["mp4"], "videoCodecs": ["h264"], "audioCodecs": ["aac"] }],
        "rejectCopy": false } });
    let open = e.open(9, &file, &info, "alice", copy).await;
    assert_eq!(open["decision"]["response"]["playMethod"], "DirectStream");
    assert_eq!(open["hints"]["scanMissing"], true);
    assert_eq!(open["scan"]["keyframes"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        job(&e, &scan).await["state"],
        "done",
        "the queued job itself ran"
    );
    for id in [a, b] {
        let state = job(&e, id.as_str().unwrap()).await["state"].clone();
        assert!(state == "running" || state == "paused", "{state}");
    }
    e.rt.shutdown().await;
    assert!(e.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn failing_frames_and_a_full_disk_fail_the_job() {
    let (e, file) = engine_of("failsprite", json!({ "ffmpegSlots": 2 })).await;
    let mut rx = e.rt.events.subscribe();
    let id = submit(&e, 7, &file, false).await;
    let (_, ev) = done(&mut rx, &id).await;
    let v = done_json(&ev);
    assert_eq!(v["state"], "failed");
    // The pass, then frame runs until 16 failed with none done: not the 60 of the sheet.
    let tried = seek_log(&file).len();
    assert!((16..=17).contains(&tried), "{tried} frame runs");
    assert_eq!(
        v["error"],
        format!("Sprite failed: no frame could be extracted ({tried} attempts)"),
        "{v}"
    );
    let (e, file) = engine_of("sprite", json!({ "jobMinFreeBytes": 1e18 })).await;
    let mut rx = e.rt.events.subscribe();
    let id = submit(&e, 7, &file, false).await;
    let (_, ev) = done(&mut rx, &id).await;
    let err = done_json(&ev)["error"].as_str().unwrap().to_string();
    assert!(err.starts_with("not enough disk space: "), "{err}");
    let bad = e
        .control(
            "POST",
            "/v1/jobs",
            Some(json!({
                "kind": { "type": "Sprite", "info": { "video": [], "audio": [], "subtitles": [] } },
                "media": { "mediaFileId": 7, "path": file },
            })),
        )
        .await;
    assert_eq!(bad.status, 400, "no duration");
}

/// Waits for the main and early runs of `sid`: they launch after `open` returns, and a stop only
/// reaches the registered ones.
#[cfg(unix)]
async fn playback_runs(e: &Engine, sid: &str) {
    use fliks_engine::runtime::JobKind;
    let s = e.rt.peek(sid).unwrap();
    until("both playback runs", 30, || {
        [JobKind::Main, JobKind::Early]
            .iter()
            .all(|k| e.rt.job(&s.key(*k)).is_some_and(|j| j.producing()))
    })
    .await;
}

/// `ps` state of the sprite frame runs of `e`.
#[cfg(unix)]
fn frame_states(e: &Engine) -> Vec<String> {
    e.ffmpeg_procs()
        .into_iter()
        .filter(|(_, _, cmd)| cmd.contains("-frames:v"))
        .map(|(_, stat, _)| stat)
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn playback_preempts_a_background_job_then_it_resumes() {
    // A frame run that never ends: the preemption always meets a live run.
    let (e, file) = engine_of("hangsprite", json!({ "ffmpegSlots": 1 })).await;
    let id = submit(&e, 7, &file, false).await;
    until("a frame run", 30, || frame_states(&e).len() == 1).await;
    // A resume on a pinned rung: the main run and its early companion take playback slots.
    let info = serde_json::from_value(info()).unwrap();
    let open = json!({ "startAtS": 60.0, "selection": { "requestedQuality": "720p" } });
    let sid = e.open(7, &file, &info, "alice", open).await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    playback_runs(&e, &sid).await;
    assert_eq!(e.rt.slots.playback_in_use(), 2);
    until("frame paused", 30, || {
        let s = frame_states(&e);
        !s.is_empty() && s.iter().all(|s| s.starts_with('T'))
    })
    .await;
    until_async("job paused", 30, || async {
        job(&e, &id).await["state"] == "paused"
    })
    .await;
    let r = e
        .control("DELETE", &format!("/v1/sessions/{sid}"), None)
        .await;
    assert_eq!(r.status, 204);
    assert_eq!(
        e.rt.slots.playback_in_use(),
        0,
        "stop returns with the slots freed"
    );
    until("frame resumed", 30, || {
        let s = frame_states(&e);
        !s.is_empty() && s.iter().all(|s| !s.starts_with('T'))
    })
    .await;
    until_async("job running", 30, || async {
        job(&e, &id).await["state"] == "running"
    })
    .await;
    assert_eq!(
        e.control("DELETE", &format!("/v1/jobs/{id}"), None)
            .await
            .status,
        204
    );
    assert!(e.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn failed_frames_are_backfilled_and_the_sprite_still_tiles() {
    // Every 4th frame fails; the fake tiler refuses a gap in the frame sequence.
    let (e, file) = engine_of("flakysprite", json!({ "ffmpegSlots": 3 })).await;
    let mut rx = e.rt.events.subscribe();
    let id = submit(&e, 7, &file, false).await;
    let (_, ev) = done(&mut rx, &id).await;
    let v = done_json(&ev);
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["result"]["sprite"]["count"], 60);
    // The pass skipped every 4th frame; the seeks for those failed too, then the backfill.
    assert_eq!(read(&pass_log(&file)), "keyframes\n");
    let mut seeks = seek_log(&file);
    seeks.sort_unstable();
    assert_eq!(seeks, (1..=15).map(|k| k * 4).collect::<Vec<_>>());
    assert!(e.ffmpeg_pids().is_empty());
}

/// What the fake's single passes decoded, one line each (`keyframes`, `keyframes-bsf`, `full`).
fn pass_log(file: &std::path::Path) -> PathBuf {
    PathBuf::from(format!("{}.pass", file.display()))
}

/// The tiles the fake's frame runs were asked for (1-based), in run order.
fn seek_log(file: &std::path::Path) -> Vec<u32> {
    read(&PathBuf::from(format!("{}.seeks", file.display())))
        .lines()
        .map(|l| l.parse().unwrap())
        .collect()
}

fn read(p: &std::path::Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

/// A sprite job of `mode`'s fake over `info` with `streaming`, run to its end: its `BgJobDone`,
/// the media file (for the logs) and the engine, which holds the directory of both.
async fn sprite_run(mode: &str, streaming: Value, info: Value) -> (Value, PathBuf, Engine) {
    let (e, file) = engine_of(mode, streaming).await;
    let mut rx = e.rt.events.subscribe();
    let id = submit_info(&e, 7, &file, false, info).await;
    let (_, ev) = done(&mut rx, &id).await;
    assert!(e.ffmpeg_pids().is_empty());
    (done_json(&ev), file, e)
}

#[tokio::test]
async fn sparse_keyframes_decode_everything_in_auto_and_not_in_keyframes() {
    // A keyframe every 10 s for 2 s tiles: keyframes alone would repeat tiles.
    let (v, file, _e) = sprite_run("sparsesprite", json!({}), info()).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(read(&pass_log(&file)), "full\n");
    assert!(seek_log(&file).is_empty());
    let (v, file, _e) = sprite_run(
        "sparsesprite",
        json!({ "spriteDecode": "keyframes" }),
        info(),
    )
    .await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(read(&pass_log(&file)), "keyframes\n");
}

#[tokio::test]
async fn a_failed_keyframe_probe_fails_the_job() {
    let (v, file, _e) = sprite_run("probefailsprite", json!({}), info()).await;
    assert_eq!(v["state"], "failed", "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("keyframe probe"),
        "{v}"
    );
    assert_eq!(read(&pass_log(&file)), "", "no decode on a guess");
}

#[tokio::test]
async fn long_gop_hevc_is_never_keyframes_only() {
    let mut hevc_short = info();
    hevc_short["video"][0]["codec"] = json!("hevc");
    // 2 s GOPs at 24 fps (48 frames): in display order.
    let (v, file, _e) = sprite_run("sprite", json!({}), hevc_short.clone()).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(read(&pass_log(&file)), "keyframes\n");
    // 10 s GOPs (240 frames): shuffled keyframes, refused even when asked for; a 120 s file at
    // 2 s tiles decodes less in one pass (60 x 10 s of GOPs > 120 s).
    let (v, file, _e) = sprite_run(
        "sparsesprite",
        json!({ "spriteDecode": "keyframes" }),
        hevc_short.clone(),
    )
    .await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(read(&pass_log(&file)), "full\n");
    // A 2 h film at 30 s tiles: 241 seeks of half a 10 s GOP cost less than the full pass.
    let mut film = hevc_short;
    film["durationSeconds"] = json!(7201.0);
    let (v, file, _e) = sprite_run("sparsesprite", json!({ "ffmpegSlots": 4 }), film).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["result"]["sprite"]["count"], 241);
    assert_eq!(read(&pass_log(&file)), "");
    assert_eq!(seek_log(&file).len(), 241);
}

#[tokio::test]
async fn vp9_drops_packets_for_its_keyframes() {
    let mut vp9 = info();
    vp9["video"][0]["codec"] = json!("vp9");
    let (v, file, _e) = sprite_run("sprite", json!({}), vp9).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(read(&pass_log(&file)), "keyframes-bsf\n");
}

#[tokio::test]
async fn sprite_decode_full_skips_the_keyframe_shortcut() {
    let (e, file) = engine_of("sprite", json!({ "spriteDecode": "full" })).await;
    let mut rx = e.rt.events.subscribe();
    let id = submit(&e, 7, &file, false).await;
    let (_, ev) = done(&mut rx, &id).await;
    assert_eq!(done_json(&ev)["state"], "done");
    assert_eq!(std::fs::read_to_string(pass_log(&file)).unwrap(), "full\n");
}

#[tokio::test]
async fn a_failed_pass_falls_back_to_frame_runs() {
    let (e, file) = engine_of("passfailsprite", json!({ "ffmpegSlots": 3 })).await;
    let mut rx = e.rt.events.subscribe();
    let id = submit(&e, 7, &file, false).await;
    let (_, ev) = done(&mut rx, &id).await;
    let v = done_json(&ev);
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["result"]["sprite"]["count"], 60);
    assert_eq!(
        std::fs::read_to_string(pass_log(&file)).unwrap(),
        "keyframes\n"
    );
    // Its 8 half-written frames were cleared: the failed seeks 4 and 8 are backfilled from
    // their neighbours instead of reaching the tiler broken.
    assert_eq!(seek_log(&file).len(), 60);
    assert!(e.ffmpeg_pids().is_empty());
}

/// The hardware runs the fake refused (`hw*sprite` modes), one `-hwaccel` value each.
fn hw_log(file: &std::path::Path) -> String {
    read(&PathBuf::from(format!("{}.hw", file.display())))
}

/// A sprite job of `mode`'s fake over `info` on a VAAPI host, run to its end.
async fn sprite_on_vaapi(
    mode: &str,
    streaming: Value,
    disabled: &[&str],
    info: Value,
) -> (Value, PathBuf, Engine) {
    let (e, file) = engine_on_host(&fake(mode), streaming, HwAccel::Vaapi, disabled).await;
    let mut rx = e.rt.events.subscribe();
    let id = submit_info(&e, 7, &file, false, info).await;
    let (_, ev) = done(&mut rx, &id).await;
    assert!(e.ffmpeg_pids().is_empty());
    (done_json(&ev), file, e)
}

#[tokio::test]
async fn a_codec_the_gpu_cannot_decode_never_runs_on_it() {
    // The boot probe found no VAAPI H.264 decoder: the fake fails any hardware run, none is made.
    let (v, file, _e) =
        sprite_on_vaapi("hwsprite", json!({}), &["h264_vaapi_decode"], info()).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["result"]["sprite"]["count"], 60);
    assert_eq!(hw_log(&file), "");
    assert_eq!(read(&pass_log(&file)), "keyframes\n");
    assert_eq!(seek_log(&file).len(), 0);
}

#[tokio::test]
async fn a_run_the_gpu_fails_is_redone_in_software() {
    // The probe passed the codec, the GPU refuses this file: the pass again, in software.
    let (v, file, _e) = sprite_on_vaapi("hwsprite", json!({}), &[], info()).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(hw_log(&file), "vaapi\n");
    assert_eq!(read(&pass_log(&file)), "keyframes\n");
    assert_eq!(seek_log(&file).len(), 0);
    // Frame runs (a long-GOP film): the first ones fail on the GPU, each redone in software,
    // and the job stays there: a failed hardware run per worker at most, not one per frame.
    let mut film = info();
    film["video"][0]["codec"] = json!("hevc");
    film["durationSeconds"] = json!(7201.0);
    let (v, file, _e) =
        sprite_on_vaapi("hwsparsesprite", json!({ "ffmpegSlots": 4 }), &[], film).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["result"]["sprite"]["count"], 241);
    let refused = hw_log(&file).lines().count();
    assert!((1..=4).contains(&refused), "{refused} hardware runs");
    assert_eq!(seek_log(&file).len(), 241);
}

#[tokio::test]
async fn a_file_nothing_decodes_stops_after_a_few_frame_runs() {
    // The GPU fails the pass, software fails it too, then every frame run: all in software, and
    // the job gives up long before the 60 frames of the sheet.
    let (v, file, _e) =
        sprite_on_vaapi("hwfailsprite", json!({ "ffmpegSlots": 3 }), &[], info()).await;
    assert_eq!(v["state"], "failed", "{v}");
    assert_eq!(hw_log(&file), "vaapi\n");
    assert_eq!(read(&pass_log(&file)), "keyframes\n");
    let tried = seek_log(&file).len();
    assert!((16..=18).contains(&tried), "{tried} frame runs");
}

#[tokio::test]
async fn crop_samples_decode_on_the_gpu_only_for_a_codec_it_decodes() {
    // An iGPU without AV1 decode: AV1 is sampled in software, H.264 on the detected VAAPI.
    let igpu = ["av1_qsv_decode", "av1_vaapi_decode"];
    for (codec, gpu) in [("av1", false), ("h264", true)] {
        let (e, file) = engine_on_host(&fake("crop"), json!({}), HwAccel::Qsv, &igpu).await;
        std::fs::write(&file, codec).unwrap();
        let body = json!({ "media": { "mediaFileId": 7, "path": file }, "crop": true });
        let v = e.control("POST", "/v1/probe", Some(body)).await.json();
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["info"]["video"][0]["crop"]["height"], 190, "{v}");
        let runs = hw_log(&file);
        if gpu {
            assert!(
                !runs.is_empty() && runs.lines().all(|l| l == "vaapi"),
                "{runs}"
            );
        } else {
            assert_eq!(runs, "", "{codec}");
        }
    }
}

fn tool_info(extra: Value) -> Value {
    let mut i = info();
    for (k, v) in extra.as_object().unwrap() {
        i[k] = v.clone();
    }
    i
}

fn text_track(index: u32) -> Value {
    json!({ "streamIndex": index, "codec": "subrip", "language": "eng", "forced": false,
        "hearingImpaired": false, "isImageBased": false })
}

async fn post(e: &Engine, id: u32, file: &std::path::Path, kind: Value) -> Res {
    let body = json!({ "kind": kind, "media": { "mediaFileId": id, "path": file } });
    e.control("POST", "/v1/jobs", Some(body)).await
}

/// Submits `kind` and returns the `BgJobDone` of the job as JSON.
async fn run_kind(e: &Engine, id: u32, file: &std::path::Path, kind: Value) -> Value {
    let mut rx = e.rt.events.subscribe();
    let r = post(e, id, file, kind).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let job_id = r.json()["jobId"].as_str().unwrap().to_string();
    done_json(&done(&mut rx, &job_id).await.1)
}

/// Cancels a job whose tool hangs, and checks nothing is left running.
async fn hang_then_cancel(e: &Engine, file: &std::path::Path, kind: Value) {
    let mut rx = e.rt.events.subscribe();
    let id = post(e, 7, file, kind).await.json()["jobId"]
        .as_str()
        .unwrap()
        .to_string();
    until("a tool run", 30, || !e.ffmpeg_pids().is_empty()).await;
    let r = e.control("DELETE", &format!("/v1/jobs/{id}"), None).await;
    assert_eq!(r.status, 204);
    let v = done_json(&done(&mut rx, &id).await.1);
    assert_eq!(
        (v["state"].as_str(), v["error"].as_str()),
        (Some("cancelled"), Some("cancelled"))
    );
    assert!(
        e.ffmpeg_pids().is_empty(),
        "every process of the job is gone"
    );
}

fn near(v: &Value, want: f64) {
    assert!((v.as_f64().unwrap() - want).abs() < 1e-5, "{v} vs {want}");
}

#[tokio::test]
async fn scan_job_reads_packets_and_reports_progress() {
    let (e, file) = engine_of("scan", json!({})).await;
    let kind = json!({ "type": "Scan", "info": info() });
    let v = run_kind(&e, 7, &file, kind).await;
    assert_eq!(v["state"], "done", "{v}");
    let scan = &v["result"]["scan"];
    assert_eq!(v["result"]["type"], "Scan");
    assert_eq!(
        (
            scan["schemaVersion"].as_u64(),
            scan["audioConfigChanges"].clone()
        ),
        (Some(1), json!({}))
    );
    // The lead was read from the file (2 frames at 24 fps) because the probe did not know it.
    let keys = scan["keyframes"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    near(&keys[0]["dts"], -0.083333);
    near(&keys[1]["pts"], 0.125);
    near(&scan["end"], 0.166667);
    assert!(scan.get("breakSeconds").is_none());
    let snap = e.control("GET", "/v1/jobs", None).await.json();
    assert_eq!(
        (snap[0]["kind"].as_str(), snap[0]["pct"].as_f64()),
        (Some("Scan"), Some(100.0))
    );
    assert!(e.ffmpeg_pids().is_empty());
}

/// A MPEG-TS of 188-byte packets: PAT, a PMT with H.264 on 0x100 and ADTS on 0x101, and one PES
/// of 0x101 holding two frames (sampling index 4, then `second`).
fn ts_bytes(second: u8) -> Vec<u8> {
    let packet = |pid: u16, pusi: bool, cc: u8, payload: &[u8]| {
        let mut p = vec![0x47, u8::from(pusi) << 6 | (pid >> 8) as u8, pid as u8];
        let stuff = 183 - payload.len();
        p.extend([0x30 | cc, stuff as u8]);
        if stuff > 0 {
            p.extend([0]);
            p.extend(vec![0xff; stuff - 1]);
        }
        p.extend_from_slice(payload);
        p
    };
    let pat = [0, 0, 0xb0, 13, 0, 1, 0xc1, 0, 0, 0, 1, 0xf0, 0, 0, 0, 0, 0];
    let pmt = [
        0, 2, 0xb0, 23, 0, 1, 0xc1, 0, 0, 0xe1, 0, 0xf0, 0, 0x1b, 0xe1, 0, 0xf0, 0, 0x0f, 0xe1, 1,
        0xf0, 0, 0, 0, 0, 0,
    ];
    let frame = |sf: u8| [0xff, 0xf1, 0x40 | sf << 2, 0x80, 0x01, 0x1f, 0xfc, 0];
    let mut pes = vec![0, 0, 1, 0xc0, 0, 0, 0x80, 0, 0];
    pes.extend([frame(4), frame(second)].concat());
    [
        packet(0, true, 0, &pat),
        packet(0x1000, true, 0, &pmt),
        packet(0x101, true, 0, &pes),
    ]
    .concat()
}

#[tokio::test]
async fn scan_job_of_mpeg_ts_reads_the_adts_headers_from_the_same_bytes() {
    let ts = json!({ "formatName": "mpegts" });
    let (e, file) = engine_of("scan", json!({})).await;
    // Stream 2 has no PID in ffprobe's answer: it may change, whatever the bytes say.
    let mut info = tool_info(ts);
    let fra = json!({ "streamIndex": 2, "codec": "aac", "language": "fra" });
    info["audio"].as_array_mut().unwrap().push(fra);
    for (second, changed) in [(4, false), (3, true)] {
        std::fs::write(&file, ts_bytes(second)).unwrap();
        let kind = json!({ "type": "Scan", "info": info });
        let v = run_kind(&e, 7, &file, kind).await;
        assert_eq!(v["state"], "done", "{second}: {v}");
        assert_eq!(
            v["result"]["scan"]["audioConfigChanges"],
            json!({ "1": changed, "2": true }),
            "{second}"
        );
        assert!(e.ffmpeg_pids().is_empty());
    }
}

/// The nice values the fake packet run logged, one per run.
#[cfg(target_os = "linux")]
fn runs_of(file: &std::path::Path) -> Vec<String> {
    let log = format!("{}.runs", file.display());
    std::fs::read_to_string(log)
        .map(|t| t.lines().map(String::from).collect())
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_refused_promotion_leaves_the_run_to_finish() {
    // SAFETY: geteuid has no preconditions. A privileged engine renices in place.
    if unsafe { libc::geteuid() } == 0 || !fliks_engine::proc::background("x", &[]).0.eq("ionice") {
        return;
    }
    let (e, file) = engine_of("idlescan", json!({ "ffmpegSlots": 1 })).await;
    let req = |_| {
        serde_json::from_value(json!({
            "kind": { "type": "Scan", "info": info() },
            "media": { "mediaFileId": 7, "path": file },
        }))
        .unwrap()
    };
    let mut rx = e.rt.events.subscribe();
    let id = fliks_engine::jobs::submit(&e.rt, req(())).unwrap();
    until("the idle-class packet run", 30, || runs_of(&file) == ["19"]).await;
    assert_eq!(e.rt.slots.playback_in_use(), 0);
    let (again, _urgent) = fliks_engine::jobs::submit_urgent(&e.rt, req(())).unwrap();
    assert_eq!(again, id, "one job, one run key");
    std::fs::write(format!("{}.go", file.display()), b"").unwrap();
    let (_, ev) = done(&mut rx, &id).await;
    let v = done_json(&ev);
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(
        v["result"]["scan"]["keyframes"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(runs_of(&file), ["19"], "never started over");
    assert_eq!(
        e.control("GET", "/v1/jobs", None)
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(e.ffmpeg_pids().is_empty());
    until("slots released", 30, || e.rt.slots.playback_in_use() == 0).await;
}

#[tokio::test]
async fn scan_job_fails_cancels_and_is_validated() {
    let (e, file) = engine_of("failscan", json!({})).await;
    let kind = json!({ "type": "Scan", "info": info() });
    let v = run_kind(&e, 7, &file, kind).await;
    let err = v["error"].as_str().unwrap();
    assert_eq!(v["state"], "failed");
    assert!(
        err.starts_with("ffprobe exited 1:") && err.contains("fake ffprobe: boom"),
        "{err}"
    );
    let none = json!({ "type": "Scan", "info": { "video": [], "audio": [], "subtitles": [] } });
    assert_eq!(
        post(&e, 7, &file, none).await.status,
        400,
        "no video stream"
    );
    let (e, file) = engine_of("hangscan", json!({})).await;
    hang_then_cancel(&e, &file, json!({ "type": "Scan", "info": info() })).await;
    hang_then_cancel(
        &e,
        &file,
        json!({ "type": "Scan", "info": tool_info(json!({ "formatName": "mpegts" })) }),
    )
    .await;
}

#[tokio::test]
async fn fingerprint_job_head_and_outro_windows() {
    let (e, file) = engine_of("fp", json!({})).await;
    let hashes = json!([1, -2, -1294967296]);
    let head = json!({ "type": "Fingerprint", "window": { "type": "head" } });
    let v = run_kind(&e, 7, &file, head).await;
    let want = json!({ "type": "Fingerprint", "fingerprint":
        { "hashes": hashes, "durationSeconds": 12.5, "baseOffsetSec": 0.0 } });
    assert_eq!(
        (v["state"].as_str(), &v["result"]),
        (Some("done"), &want),
        "{v}"
    );
    // The last 5 minutes of a 25 minute file: ffmpeg piped into fpcalc, offset kept.
    let outro = json!({ "type": "Fingerprint", "maxLookupMinutes": 5,
        "window": { "type": "outro", "durationSeconds": 1500.0 } });
    let v = run_kind(&e, 7, &file, outro).await;
    assert_eq!(v["result"]["fingerprint"]["baseOffsetSec"], 1200.0, "{v}");
    assert_eq!(v["result"]["fingerprint"]["hashes"], hashes);
    let no_duration =
        json!({ "type": "Fingerprint", "window": { "type": "outro", "durationSeconds": 0.0 } });
    assert_eq!(post(&e, 7, &file, no_duration).await.status, 400);
    assert!(e.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn fingerprint_job_fails_and_cancels() {
    let (e, file) = engine_of("failfp", json!({})).await;
    let head = json!({ "type": "Fingerprint", "window": { "type": "head" } });
    let v = run_kind(&e, 7, &file, head).await;
    assert_eq!(
        (v["state"].as_str(), v["error"].as_str()),
        (Some("failed"), Some("fpcalc exited 2: fake fpcalc: boom"))
    );
    let outro =
        json!({ "type": "Fingerprint", "window": { "type": "outro", "durationSeconds": 900.0 } });
    let v = run_kind(&e, 7, &file, outro.clone()).await;
    assert_eq!(v["error"], "fpcalc exited 2: fake fpcalc: boom", "{v}");
    let (e, file) = engine_of("hangfp", json!({})).await;
    hang_then_cancel(
        &e,
        &file,
        json!({ "type": "Fingerprint", "window": { "type": "head" } }),
    )
    .await;
    hang_then_cancel(&e, &file, outro).await;
}

fn subtitle_kind(streams: &[u32]) -> Value {
    let tracks: Vec<Value> = streams.iter().map(|s| text_track(*s)).collect();
    json!({ "type": "SubtitleExtract", "info": tool_info(json!({ "subtitles": tracks })) })
}

/// `fixtures/jobs/subtitles/served.vtt`: the VTT both paths must produce from `served.ass`
/// (`BLESS=1` rewrites it).
fn golden_vtt() -> String {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/jobs/subtitles");
    let want = fliks_engine_core::jobs::subtitles::ass_to_vtt(
        &std::fs::read_to_string(dir.join("served.ass")).unwrap(),
    );
    if std::env::var("BLESS").is_ok_and(|v| v == "1") {
        std::fs::write(dir.join("served.vtt"), &want).unwrap();
    }
    let golden = std::fs::read_to_string(dir.join("served.vtt")).unwrap();
    assert_eq!(
        golden, want,
        "served.vtt is stale: BLESS=1 and review the diff"
    );
    golden
}

#[tokio::test]
async fn subtitle_job_stores_the_vtt_the_routes_serve() {
    let golden = golden_vtt();
    let (e, file) = engine_of("sub", json!({})).await;
    let v = run_kind(&e, 7, &file, subtitle_kind(&[2, 3])).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(
        v["result"],
        json!({ "type": "SubtitleExtract", "streams": [2, 3] })
    );
    for idx in [2, 3] {
        let path = e.root.join(format!("subtitles/v4/7/{idx}.vtt"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            golden,
            "job output {idx}"
        );
        let r = e
            .get(
                &format!("/api/stream/7/subtitles/embedded/{idx}"),
                "alice-jwt",
                &[],
            )
            .await;
        let served = fliks_engine::serve::with_timestamp_map(&golden, 0.0);
        assert_eq!(
            (r.status, r.text()),
            (200, served),
            "served from the job's file {idx}"
        );
    }
    let mut left: Vec<_> = std::fs::read_dir(e.root.join("subtitles/v4/7"))
        .unwrap()
        .map(|d| d.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        ["2.ass", "2.vtt", "3.ass", "3.vtt"],
        "raw ASS kept for burn-in"
    );
    // The route's own extraction (no job ran in this engine) is the same text.
    let (e2, _) = engine_of("sub", json!({})).await;
    let r = e2
        .get("/api/stream/7/subtitles/embedded/2", "alice-jwt", &[])
        .await;
    assert_eq!(
        r.text(),
        fliks_engine::serve::with_timestamp_map(&golden, 0.0)
    );
    assert_eq!(
        std::fs::read_to_string(e2.root.join("subtitles/v4/7/2.vtt")).unwrap(),
        golden
    );
    assert!(e.ffmpeg_pids().is_empty() && e2.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn a_failed_batch_extracts_each_track_alone() {
    let (e, file) = engine_of("batchfailsub", json!({})).await;
    let mut kind = subtitle_kind(&[2, 3]);
    kind["info"]["attachments"] = json!(2);
    let v = run_kind(&e, 7, &file, kind).await;
    assert_eq!(v["state"], "done", "{v}");
    let dir = e.root.join("subtitles/v4/7");
    for f in ["2.ass", "2.vtt", "3.ass", "3.vtt"] {
        assert!(dir.join(f).exists(), "{f}");
    }
    assert!(!dir.join("fonts").exists(), "fonts are the burn-in's");
}

#[tokio::test]
async fn concurrent_embedded_requests_extract_once() {
    let (e, file) = engine_of("slowsub", json!({})).await;
    let rs = futures_util::future::join_all(
        (0..6).map(|_| e.get("/api/stream/7/subtitles/embedded/2", "alice-jwt", &[])),
    )
    .await;
    assert!(
        rs.iter()
            .all(|r| r.status == 200 && r.text() == rs[0].text())
    );
    let runs = std::fs::read_to_string(format!("{}.runs", file.display())).unwrap();
    assert_eq!(runs.lines().count(), 1, "one ffmpeg run for six requests");
}

/// Pauses the session a segment URL belongs to, which lifts its hold on background work.
fn pause_session(e: &Engine, url: &str) {
    let sid = url.split("sid=").nth(1).unwrap();
    let s = e.rt.peek(sid.split('&').next().unwrap()).unwrap();
    let beat = fliks_engine_core::api::HeartbeatRequest {
        state: Some("paused".into()),
        ..Default::default()
    };
    e.rt.heartbeat(&s, &beat);
}

/// The segment URLs of track 2's playlist, for a new session on the 120 s file.
async fn subtitle_segments(e: &Engine, file: &std::path::Path, info: Value) -> Vec<String> {
    segments_of(e, file, info, json!({})).await
}

async fn segments_of(
    e: &Engine,
    file: &std::path::Path,
    info: Value,
    client: Value,
) -> Vec<String> {
    let info = serde_json::from_value(info).unwrap();
    let s = e.open(7, file, &info, "alice", client).await;
    let sid = s["sessionId"].as_str().unwrap();
    let list = format!("/api/stream/7/subtitles/embedded/2/index.m3u8?sid={sid}");
    let list = e.get(&list, "alice-jwt", &[]).await.text();
    list.lines()
        .filter(|l| !l.starts_with('#'))
        .map(String::from)
        .collect()
}

#[tokio::test]
async fn a_subtitle_window_is_served_while_playback_holds_the_extraction() {
    let (e, file) = engine_of("heldsub", json!({})).await;
    let windows = subtitle_segments(&e, &file, info()).await;
    let vtt = e.root.join("subtitles/v4/7/2.vtt");
    let read = async |url: &str| {
        let r = tokio::time::timeout(Duration::from_secs(10), e.get(url, "alice-jwt", &[]))
            .await
            .expect("waits for the whole file");
        assert_eq!(r.status, 200, "{url}");
        r.text()
    };
    let first = read(&windows[0]).await;
    assert_eq!(windows.len(), 2, "one a minute: {windows:?}");
    let golden = fliks_engine::serve::with_timestamp_map(&golden_vtt(), 0.0);
    assert_eq!(first, golden);
    let empty = fliks_engine::serve::with_timestamp_map("WEBVTT\n\n\n", 0.0);
    assert_eq!(
        read(&windows[1]).await,
        empty,
        "no cue in the second minute"
    );
    assert!(!vtt.exists(), "held while the session plays");
    assert!(e.ffmpeg_pids().is_empty(), "no whole-file read");
    // The job the first window queued fills the cache once playback lets go.
    std::fs::write(format!("{}.go", file.display()), b"").unwrap();
    pause_session(&e, &windows[0]);
    let cached = async {
        while !vtt.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), cached)
        .await
        .expect("the extraction outlives the request");
    assert_eq!(read(&windows[0]).await, golden);
    assert_eq!(read(&windows[1]).await, empty);
}

#[tokio::test]
async fn an_unreadable_window_is_answered_from_the_whole_extraction() {
    let (e, file) = engine_of("noindex", json!({})).await;
    let windows = subtitle_segments(&e, &file, info()).await;
    assert!(e.rt.slots.held(), "playing");
    let golden = fliks_engine::serve::with_timestamp_map(&golden_vtt(), 0.0);
    let empty = fliks_engine::serve::with_timestamp_map("WEBVTT\n\n\n", 0.0);
    let spans = || read(&PathBuf::from(format!("{}.spans", file.display())));
    let reading = async || until("the window read", 30, || !spans().is_empty()).await;
    let first = e.get(&windows[0], "alice-jwt", &[]);
    let second = async {
        reading().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        e.get(&windows[1], "alice-jwt", &[]).await
    };
    let release = async {
        reading().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        std::fs::write(format!("{}.go", file.display()), b"").unwrap();
    };
    let (first, second, ()) = tokio::join!(first, second, release);
    assert_eq!((first.status, first.text()), (200, golden));
    assert_eq!((second.status, second.text()), (200, empty));
    assert_eq!(spans().lines().count(), 1, "one window read for the file");
}

#[tokio::test]
async fn a_subtitle_request_that_goes_away_leaves_a_held_job() {
    let (e, file) = engine_of("heldsub", json!({})).await;
    let windows = subtitle_segments(&e, &file, info()).await;
    let whole = windows[0].replace("window=0000&", "");
    let state = async || {
        e.control("GET", "/v1/jobs", None).await.json()[0]["state"]
            .as_str()
            .map(String::from)
    };
    {
        let request = e.get(&whole, "alice-jwt", &[]);
        tokio::pin!(request);
        let running = until_async("runs for the request", 30, || async {
            state().await.as_deref() == Some("running")
        });
        tokio::select! {
            _ = &mut request => panic!("answered before the extraction ended"),
            () = running => {}
        }
    }
    until_async("held once it is gone", 30, || async {
        state().await.as_deref() == Some("paused")
    })
    .await;
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_forced_extraction_joining_a_failing_one_still_gets_its_pass() {
    let (e, file) = engine_of("failoncesub", json!({})).await;
    let mut rx = e.rt.events.subscribe();
    let id = post(&e, 7, &file, subtitle_kind(&[2])).await.json()["jobId"].clone();
    until("the first pass", 30, || !e.ffmpeg_pids().is_empty()).await;
    let body = json!({
        "kind": subtitle_kind(&[2]),
        "media": { "mediaFileId": 7, "path": file },
        "force": true,
    });
    let joined = e.control("POST", "/v1/jobs", Some(body)).await.json()["jobId"].clone();
    assert_eq!(joined, id);
    std::fs::write(format!("{}.go", file.display()), b"").unwrap();
    let (_, ev) = done(&mut rx, id.as_str().unwrap()).await;
    assert_eq!(done_json(&ev)["state"], "done");
    let stored = std::fs::read_to_string(e.root.join("subtitles/v4/7/2.vtt")).unwrap();
    assert_eq!(stored, golden_vtt());
}

#[tokio::test]
async fn srt_jobs_filling_the_queue_still_start_their_extractions() {
    let (e, file) = engine_of("srt", json!({})).await;
    *e.rt.jobs.disk_of.lock().unwrap() = Some(|_| None);
    let other = file.with_file_name("other.mkv");
    std::fs::write(&other, b"x").unwrap();
    let srt = json!({
        "type": "SubtitleToSrt",
        "info": tool_info(json!({ "subtitles": [text_track(2)] })),
        "source": { "type": "stream", "index": 2 },
    });
    let mut ids = vec![];
    for (media, path) in [(7, &file), (8, &other)] {
        let id = post(&e, media, path, srt.clone()).await.json()["jobId"].clone();
        ids.push(id.as_str().unwrap().to_string());
    }
    until_async("both converted", 30, || async {
        job(&e, &ids[0]).await["state"] == "done" && job(&e, &ids[1]).await["state"] == "done"
    })
    .await;
}

#[tokio::test]
async fn a_whole_track_is_answered_while_its_own_session_plays() {
    let (e, file) = engine_of("heldsub", json!({})).await;
    let windows = subtitle_segments(&e, &file, info()).await;
    std::fs::write(format!("{}.go", file.display()), b"").unwrap();
    assert!(e.rt.slots.held(), "playing");
    let whole = windows[0].replace("window=0000&", "");
    let r = tokio::time::timeout(Duration::from_secs(10), e.get(&whole, "alice-jwt", &[]))
        .await
        .expect("runs through the hold");
    let golden = fliks_engine::serve::with_timestamp_map(&golden_vtt(), 0.0);
    assert_eq!((r.status, r.text()), (200, golden));
}

#[tokio::test]
async fn a_forced_extraction_joining_an_open_one_rewrites_every_track() {
    let (e, file) = engine_of("heldsub", json!({})).await;
    let dir = e.root.join("subtitles/v4/7");
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["2.vtt", "2.ass"] {
        std::fs::write(dir.join(name), "stale").unwrap();
    }
    let mut rx = e.rt.events.subscribe();
    let id = post(&e, 7, &file, subtitle_kind(&[2, 3])).await.json()["jobId"].clone();
    until("the first pass", 30, || !e.ffmpeg_pids().is_empty()).await;
    let body = json!({
        "kind": subtitle_kind(&[2, 3]),
        "media": { "mediaFileId": 7, "path": file },
        "force": true,
    });
    let joined = e.control("POST", "/v1/jobs", Some(body)).await.json()["jobId"].clone();
    assert_eq!(joined, id, "one job per file");
    std::fs::write(format!("{}.go", file.display()), b"").unwrap();
    let (_, ev) = done(&mut rx, id.as_str().unwrap()).await;
    assert_eq!(done_json(&ev)["state"], "done");
    let stored = std::fs::read_to_string(dir.join("2.vtt")).unwrap();
    assert_eq!(stored, golden_vtt());
}

#[tokio::test]
async fn an_srt_conversion_joins_the_held_extraction_and_raises_it() {
    let (e, file) = engine_of("srt", json!({})).await;
    let windows = subtitle_segments(&e, &file, info()).await;
    assert!(e.rt.slots.held(), "playing");
    let extract = post(&e, 7, &file, subtitle_kind(&[2])).await.json()["jobId"]
        .as_str()
        .unwrap()
        .to_string();
    until_async("held by playback", 30, || async {
        job(&e, &extract).await["state"] == "paused"
    })
    .await;
    let srt = json!({
        "type": "SubtitleToSrt",
        "info": tool_info(json!({ "subtitles": [text_track(2)] })),
        "source": { "type": "stream", "index": 2 },
    });
    let body = json!({
        "kind": srt,
        "media": { "mediaFileId": 7, "path": file },
        "priority": "high",
    });
    let id = e.control("POST", "/v1/jobs", Some(body)).await.json()["jobId"].clone();
    until_async("both done", 30, || async {
        job(&e, id.as_str().unwrap()).await["state"] == "done"
    })
    .await;
    let v = job(&e, &extract).await;
    assert_eq!(
        (v["state"].as_str(), v["priority"].as_str()),
        (Some("done"), Some("high"))
    );
    drop(windows);
}

/// Content 0 is the first frame, at 6 s on a container starting at 1 s: cue time 5 s.
#[tokio::test]
async fn a_window_follows_the_picture_of_a_late_start() {
    let (e, file) = engine_of("heldsub", json!({})).await;
    let mut late = info();
    late["formatStartSeconds"] = json!(1.0);
    late["video"][0]["firstFrameSeconds"] = json!(6.0);
    let windows = subtitle_segments(&e, &file, late).await;
    let first = e.get(&windows[0], "alice-jwt", &[]).await.text();
    assert!(first.contains("MPEGTS:90000,"), "{first}");
    assert!(!first.contains("Hello"), "over at 3.5 s: {first}");
    assert!(first.contains("00:00:04.000 --> 00:00:06.000"), "{first}");
    e.get(&windows[1], "alice-jwt", &[]).await;
    let spans = std::fs::read_to_string(format!("{}.spans", file.display())).unwrap();
    assert_eq!(spans, "1.000000 76.000000\n36.000000 136.000000\n");
    std::fs::write(format!("{}.go", file.display()), b"").unwrap();
}

#[tokio::test]
async fn a_failed_extraction_is_not_tried_again_by_each_window() {
    let (e, file) = engine_of("failsub", json!({})).await;
    let runs = || {
        std::fs::read_to_string(format!("{}.runs", file.display())).map_or(0, |t| t.lines().count())
    };
    let failed = || e.rt.extracts_failed.lock().unwrap().len();
    let windows = subtitle_segments(&e, &file, info()).await;
    pause_session(&e, &windows[0]);
    for n in 0..6 {
        let r = e.get(&windows[n % 2], "alice-jwt", &[]).await;
        assert_eq!(r.status, 200, "read alone");
        // The next window comes once the whole-file extraction has failed.
        tokio::time::timeout(Duration::from_secs(10), async {
            while failed() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("remembered");
    }
    let whole = windows[0].replace("window=0000&", "");
    assert_eq!(e.get(&whole, "alice-jwt", &[]).await.status, 404);
    assert_eq!(runs(), 3, "every track, then each alone");
    // A new playback tries once more.
    tokio::time::sleep(Duration::from_millis(5)).await;
    let again = subtitle_segments(&e, &file, info()).await;
    pause_session(&e, &again[0]);
    let whole = again[0].replace("window=0000&", "");
    for _ in 0..2 {
        assert_eq!(e.get(&whole, "alice-jwt", &[]).await.status, 404);
    }
    assert_eq!(runs(), 6);
}

#[tokio::test]
async fn a_download_gets_the_whole_extract_in_one_segment() {
    let (e, file) = engine_of("slowsub", json!({})).await;
    let segments = segments_of(&e, &file, info(), json!({ "pinned": true })).await;
    assert_eq!(segments.len(), 1, "{segments:?}");
    assert!(!segments[0].contains("window="), "{segments:?}");
    let r = e.get(&segments[0], "alice-jwt", &[]).await;
    let golden = fliks_engine::serve::with_timestamp_map(&golden_vtt(), 0.0);
    assert_eq!((r.status, r.text()), (200, golden));
}

#[tokio::test]
async fn one_embedded_request_extracts_every_text_track() {
    let (e, file) = engine_of("slowsub", json!({})).await;
    for idx in [2, 3] {
        let r = e
            .get(
                &format!("/api/stream/7/subtitles/embedded/{idx}"),
                "alice-jwt",
                &[],
            )
            .await;
        assert_eq!(r.status, 200, "track {idx}");
    }
    let runs = std::fs::read_to_string(format!("{}.runs", file.display())).unwrap();
    assert_eq!(runs.lines().count(), 1, "one ffmpeg run for two tracks");
    let r = e
        .get("/api/stream/7/subtitles/embedded/4", "alice-jwt", &[])
        .await;
    assert_eq!(r.status, 404, "a bitmap track is not extracted");
}

#[tokio::test]
async fn a_bitmap_track_downloads_as_its_own_matroska_file() {
    let (e, _) = engine_of("sub", json!({})).await;
    let url = "/api/stream/7/subtitles/embedded/4/download";
    let r = e.get(url, "alice-jwt", &[]).await;
    assert_eq!((r.status, r.text()), (200, "MKS".to_string()));
    assert_eq!(
        r.header("content-type").as_deref(),
        Some("video/x-matroska")
    );
    assert!(
        r.header("content-disposition")
            .is_some_and(|d| d.contains("movie.track-4.mks"))
    );
    assert!(e.root.join("subtitles/v4/7/4.mks").exists(), "cached");
    let text = e
        .get(
            "/api/stream/7/subtitles/embedded/2/download",
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(
        text.header("content-type").as_deref(),
        Some("text/vtt; charset=utf-8")
    );
    let other = e
        .get(
            "/api/stream/7/subtitles/embedded/9/download",
            "alice-jwt",
            &[],
        )
        .await;
    assert_eq!(other.status, 404, "neither a text nor a bitmap track");
}

#[tokio::test]
async fn subtitle_job_skips_cached_tracks_fails_and_cancels() {
    // `failsub` fails any ffmpeg run: a cached track needs none.
    let (e, file) = engine_of("failsub", json!({})).await;
    let dir = e.root.join("subtitles/v4/7");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("2.vtt"), "WEBVTT\n").unwrap();
    std::fs::write(dir.join("2.ass"), "[Script Info]\n").unwrap();
    let v = run_kind(&e, 7, &file, subtitle_kind(&[2])).await;
    assert_eq!(v["state"], "done", "{v}");
    let v = run_kind(&e, 7, &file, subtitle_kind(&[2, 3])).await;
    assert_eq!(v["state"], "failed");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .starts_with("ffmpeg exited with Some(1)"),
        "{v}"
    );
    let no_text = tool_info(
        json!({ "subtitles": [{ "streamIndex": 4, "codec": "hdmv_pgs_subtitle",
        "language": "eng", "forced": false, "hearingImpaired": false, "isImageBased": true }] }),
    );
    let bad = json!({ "type": "SubtitleExtract", "info": no_text });
    assert_eq!(post(&e, 7, &file, bad).await.status, 400, "no text track");
    assert_eq!(
        post(&e, 7, &file, subtitle_kind(&[1000])).await.status,
        400,
        "index above 999"
    );
    let (e, file) = engine_of("emptysub", json!({})).await;
    let v = run_kind(&e, 7, &file, subtitle_kind(&[2])).await;
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .starts_with("stream 2: ffmpeg wrote an empty subtitle file"),
        "{v}"
    );
    assert!(!e.root.join("subtitles/v4/7/2.vtt").exists());
    let (e, file) = engine_of("sub", json!({ "jobMinFreeBytes": 1e18 })).await;
    let v = run_kind(&e, 7, &file, subtitle_kind(&[2])).await;
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .starts_with("not enough disk space: "),
        "{v}"
    );
    let (e, file) = engine_of("hangsub", json!({})).await;
    hang_then_cancel(&e, &file, subtitle_kind(&[2])).await;
}

#[tokio::test]
async fn new_kinds_share_the_slot_budget() {
    // One slot: the second job waits for the first one's run.
    let (e, file) = engine_of("hangfp", json!({ "ffmpegSlots": 1 })).await;
    let head = json!({ "type": "Fingerprint", "window": { "type": "head" } });
    let a = post(&e, 7, &file, head.clone()).await.json()["jobId"]
        .as_str()
        .unwrap()
        .to_string();
    let b = post(&e, 8, &file, head).await.json()["jobId"]
        .as_str()
        .unwrap()
        .to_string();
    until("the first run", 30, || !e.ffmpeg_pids().is_empty()).await;
    until("the second waits for the slot", 30, || {
        e.rt.slots.waiting() == 1
    })
    .await;
    assert_eq!(e.ffmpeg_pids().len(), 1, "one tool run for one slot");
    assert_eq!(
        (
            job(&e, &a).await["state"].as_str(),
            job(&e, &b).await["state"].as_str()
        ),
        (Some("running"), Some("running"))
    );
    e.rt.shutdown().await;
    assert!(e.ffmpeg_pids().is_empty());
}

const OCR_SRT: &str = "1\n00:00:00,000 --> 00:00:01,000\nhello\n";

fn pgs_track(index: u32) -> Value {
    json!({ "streamIndex": index, "codec": "hdmv_pgs_subtitle", "language": "und",
        "forced": false, "hearingImpaired": false, "isImageBased": true })
}

fn vobsub_track(index: u32) -> Value {
    json!({ "streamIndex": index, "codec": "dvd_subtitle", "language": "en",
        "forced": false, "hearingImpaired": false, "isImageBased": true })
}

async fn engine_ocr() -> (Engine, PathBuf) {
    let fake = fake("ocr");
    let dir = PathBuf::from(&fake).parent().unwrap().to_path_buf();
    for name in ["pgsrip", "mkvextract", "subtile-ocr"] {
        let link = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        if !link.exists() {
            std::fs::hard_link(&fake, &link).unwrap();
        }
    }
    let sep = if cfg!(windows) { ";" } else { ":" };
    unsafe {
        std::env::set_var(
            "PATH",
            format!(
                "{}{}{}",
                dir.display(),
                sep,
                std::env::var("PATH").unwrap_or_default()
            ),
        );
    }
    let pause = if cfg!(unix) { "signal" } else { "stdin" };
    let e = engine_with_tools(
        host(HwAccel::None, "/dev/dri/renderD128", pause),
        &fake,
        &fake,
        &fake,
        json!({}),
    )
    .await;
    let file = e.root.join("movie.mkv");
    std::fs::write(&file, b"x").unwrap();
    e.stub.file(7, &file);
    e.stub.grant("alice-jwt", "alice");
    (e, file)
}

#[tokio::test]
async fn subtitle_ocr_job_pgs_and_vobsub() {
    let (e, file) = engine_ocr().await;
    let pgs = json!({ "type": "SubtitleOcr", "info": tool_info(json!({ "subtitles": [pgs_track(4)] })),
        "streamIndex": 4 });
    let v = run_kind(&e, 7, &file, pgs).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["result"]["type"], "SubtitleOcr");
    assert_eq!(v["result"]["srt"], OCR_SRT);
    let vob = json!({ "type": "SubtitleOcr", "info": tool_info(json!({ "subtitles": [vobsub_track(6)] })),
        "streamIndex": 6 });
    let v = run_kind(&e, 7, &file, vob).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["result"]["srt"], OCR_SRT);
    assert!(e.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn a_leased_ocr_reads_both_codecs_from_a_url() {
    let (e, _file) = engine_ocr().await;
    for track in [pgs_track(4), vobsub_track(4)] {
        let kind = json!({ "type": "SubtitleOcr", "streamIndex": 4,
            "info": tool_info(json!({ "subtitles": [track] })) });
        let body = json!({ "kind": kind,
            "media": { "mediaFileId": 0, "path": "http://h/api/stream/7?download=1" } });
        let mut rx = e.rt.events.subscribe();
        let job = fliks_engine::jobs::submit_leased(
            &e.rt,
            fliks_engine::jobs::Lease {
                req: serde_json::from_value(body).unwrap(),
                input_token: Some("tk".into()),
                stage: None,
            },
            fliks_engine::slots::Lane::cpu(),
            "lease:3:1",
        )
        .unwrap();
        let (_, ev) = done(&mut rx, &job.id).await;
        let v = done_json(&ev);
        assert_eq!(v["state"], "done", "{v}");
        assert_eq!(v["result"]["srt"], OCR_SRT);
    }
    assert!(e.ffmpeg_pids().is_empty());
}

async fn engine_sync() -> (Engine, PathBuf) {
    let fake_bin = fake("sync");
    let dir = PathBuf::from(&fake_bin).parent().unwrap().to_path_buf();
    let link = dir.join(format!("ffsubsync{}", std::env::consts::EXE_SUFFIX));
    if !link.exists() {
        std::fs::hard_link(&fake_bin, &link).unwrap();
    }
    let sep = if cfg!(windows) { ";" } else { ":" };
    unsafe {
        std::env::set_var(
            "PATH",
            format!(
                "{}{}{}",
                dir.display(),
                sep,
                std::env::var("PATH").unwrap_or_default()
            ),
        );
    }
    let pause = if cfg!(unix) { "signal" } else { "stdin" };
    let e = engine_with_tools(
        host(HwAccel::None, "/dev/dri/renderD128", pause),
        &fake_bin,
        &fake_bin,
        &fake_bin,
        json!({}),
    )
    .await;
    let file = e.root.join("movie.mkv");
    std::fs::write(&file, b"x").unwrap();
    e.stub.file(7, &file);
    e.stub.grant("alice-jwt", "alice");
    (e, file)
}

fn sync_kind(text: &str) -> Value {
    json!({
        "type": "SubtitleSync",
        "info": info(),
        "subtitle": { "format": "srt", "text": text },
        "reference": { "type": "auto" },
        "maxOffsetSeconds": 12,
        "noFixFramerate": true,
        "gss": true
    })
}

#[tokio::test]
async fn subtitle_sync_ffsubsync_then_speech_retry() {
    let (e, file) = engine_sync().await;
    let late = "1\n00:00:10,000 --> 00:00:12,000\nLATE\n";
    let v = run_kind(&e, 7, &file, sync_kind(late)).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(
        v["result"]["subtitle"]["text"],
        "1\n00:00:10,000 --> 00:00:12,000\nSYNCED\n"
    );
    let noisy = "1\n00:00:10,000 --> 00:00:12,000\nNOSPEECH LATE\n";
    let v = run_kind(&e, 7, &file, sync_kind(noisy)).await;
    assert_eq!(v["state"], "done", "{v}");
    assert!(
        v["result"]["subtitle"]["text"]
            .as_str()
            .unwrap()
            .contains("SYNCED"),
        "{v}"
    );
    let v = run_kind(
        &e,
        7,
        &file,
        sync_kind("1\n00:00:01,000 --> 00:00:02,000\nFAIL\n"),
    )
    .await;
    assert_eq!(v["state"], "failed", "{v}");
    let err = v["error"].as_str().unwrap();
    assert!(err.contains("ffsubsync stderr:"), "{err}");
    assert!(err.contains("ffsubsync boom"), "{err}");
    assert!(err.contains("alass error:"), "{err}");
}

#[tokio::test]
async fn subtitle_to_srt_reads_ffmpeg_stdout() {
    let (e, file) = engine_of("srt", json!({})).await;
    let mut probed = info();
    probed["subtitles"] = json!([{
        "streamIndex": 3, "codec": "ass", "language": "eng",
        "forced": false, "hearingImpaired": false, "isImageBased": false
    }]);
    let kind = json!({
        "type": "SubtitleToSrt",
        "info": probed,
        "source": { "type": "stream", "index": 3 }
    });
    let v = run_kind(&e, 7, &file, kind).await;
    assert_eq!(v["state"], "done", "{v}");
    assert!(
        v["result"]["srt"].as_str().unwrap().contains("hello"),
        "{v}"
    );
    assert!(
        e.root.join("subtitles/v4/7/3.ass").exists(),
        "converted from the cached extract"
    );
    let file_kind = json!({
        "type": "SubtitleToSrt",
        "info": info(),
        "source": { "type": "file", "path": file.with_extension("ass").display().to_string() }
    });
    let v = run_kind(&e, 7, &file, file_kind).await;
    assert_eq!(v["state"], "done", "{v}");
}

#[cfg(unix)]
#[tokio::test]
async fn playback_pauses_a_fingerprint_job() {
    let (e, file) = engine_of("hangfp", json!({ "ffmpegSlots": 1 })).await;
    let head = json!({ "type": "Fingerprint", "window": { "type": "head" } });
    let id = post(&e, 8, &file, head).await.json()["jobId"]
        .as_str()
        .unwrap()
        .to_string();
    until("the tool run", 30, || !e.ffmpeg_pids().is_empty()).await;
    let info = serde_json::from_value(info()).unwrap();
    let open = json!({ "startAtS": 60.0, "selection": { "requestedQuality": "720p" } });
    let sid = e.open(7, &file, &info, "alice", open).await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    playback_runs(&e, &sid).await;
    until_async("job paused", 30, || async {
        job(&e, &id).await["state"] == "paused"
    })
    .await;
    let r = e
        .control("DELETE", &format!("/v1/sessions/{sid}"), None)
        .await;
    assert_eq!(r.status, 204);
    e.rt.shutdown().await;
    assert!(e.ffmpeg_pids().is_empty());
}

fn audio_book() -> Value {
    json!({
        "video": [],
        "audio": [{ "streamIndex": 0, "codec": "aac", "language": "und", "channels": 1, "sampleRate": 48000 }],
        "subtitles": [], "formatName": "mov,mp4,m4a,3gp,3g2,mj2", "durationSeconds": 3.0,
        "cover": { "streamIndex": 2, "codec": "mjpeg", "width": 64, "height": 64 },
    })
}

#[tokio::test]
async fn cover_job_stores_the_picture_and_the_control_plane_reads_it() {
    let (e, file) = engine_of("cover", json!({})).await;
    let kind = json!({ "type": "Cover", "info": audio_book() });
    let v = run_kind(&e, 7, &file, kind.clone()).await;
    let want = json!({ "type": "Cover", "cover": { "mime": "image/jpeg", "bytes": 9 } });
    assert_eq!(
        (v["state"].as_str(), &v["result"]),
        (Some("done"), &want),
        "{v}"
    );
    let r = e.control("GET", "/v1/covers/7", None).await;
    assert_eq!(
        (r.status, r.header("content-type")),
        (200, Some("image/jpeg".into()))
    );
    assert_eq!(&r.body[..], b"\xFF\xD8cover\xFF\xD9");
    // A stored cover answers a second job without a run.
    let v = run_kind(&e, 7, &file, kind).await;
    assert_eq!(v["result"], want, "{v}");
    assert_eq!(e.control("GET", "/v1/covers/8", None).await.status, 404);
    let r = e
        .control("POST", "/v1/invalidate", Some(json!({ "mediaFileId": 7 })))
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(e.control("GET", "/v1/covers/7", None).await.status, 404);
    assert!(e.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn cover_job_fails_on_an_empty_picture() {
    let (e, file) = engine_of("emptycover", json!({})).await;
    let kind = json!({ "type": "Cover", "info": audio_book() });
    let v = run_kind(&e, 7, &file, kind).await;
    assert_eq!(
        (v["state"].as_str(), v["error"].as_str()),
        (Some("failed"), Some("ffmpeg wrote no picture"))
    );
    assert_eq!(e.control("GET", "/v1/covers/7", None).await.status, 404);
}

#[tokio::test]
async fn cover_job_refuses_a_picture_over_the_cap() {
    let (e, file) = engine_of("bigcover", json!({})).await;
    let kind = json!({ "type": "Cover", "info": audio_book() });
    let v = run_kind(&e, 7, &file, kind).await;
    assert_eq!(
        (v["state"].as_str(), v["error"].as_str()),
        (Some("failed"), Some("cover too large"))
    );
    assert_eq!(e.control("GET", "/v1/covers/7", None).await.status, 404);
    let dir = std::fs::read_dir(e.root.join("covers/v1/7"));
    assert_eq!(dir.map_or(0, |d| d.count()), 0, "no temporary file is left");
}

/// The real ffmpeg on a BMP picture, which is neither copied nor stored as is: skipped without ffmpeg.
#[tokio::test]
async fn cover_job_re_encodes_a_bmp_picture_to_jpeg() {
    let dir = temp_dir("cover-real");
    let mp3 = dir.join("bmp.mp3");
    let made = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=1",
            "-f",
            "lavfi",
        ])
        .args([
            "-i",
            "color=c=green:size=16x16:duration=1:rate=1",
            "-map",
            "0:a",
        ])
        .args([
            "-map",
            "1:v",
            "-frames:v",
            "1",
            "-c:a",
            "libmp3lame",
            "-c:v",
            "bmp",
        ])
        .args(["-disposition:v", "attached_pic"])
        .arg(&mp3)
        .status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("ffmpeg with libmp3lame not available: skipped");
        return;
    }
    let (e, _) = engine_on("ffmpeg", json!({})).await;
    e.stub.file(7, &mp3);
    let mut info = audio_book();
    info["cover"] = json!({ "streamIndex": 1, "codec": "bmp", "width": 16, "height": 16 });
    let v = run_kind(&e, 7, &mp3, json!({ "type": "Cover", "info": info })).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["result"]["cover"]["mime"], "image/jpeg");
    let r = e.control("GET", "/v1/covers/7", None).await;
    assert_eq!(&r.body[..3], b"\xFF\xD8\xFF", "a JPEG");
}

#[tokio::test]
async fn jobs_are_filtered_by_the_family_of_the_file() {
    let (e, file) = engine_of("cover", json!({})).await;
    let book = audio_book();
    let info_without_duration = || {
        let mut i = info();
        i.as_object_mut().unwrap().remove("durationSeconds");
        i
    };
    let empty = json!({ "video": [], "audio": [], "subtitles": [] });
    for (kind, why) in [
        (
            json!({ "type": "Sprite", "info": book }),
            "Sprite does not apply to audio files",
        ),
        (
            json!({ "type": "SubtitleExtract", "info": book }),
            "SubtitleExtract does not apply to audio files",
        ),
        (
            json!({ "type": "Still", "info": book }),
            "Still does not apply to audio files",
        ),
        (
            json!({ "type": "Still", "info": info_without_duration() }),
            "Still needs atSeconds or a positive info.durationSeconds",
        ),
        (
            json!({ "type": "Cover", "info": empty }),
            "Cover needs info.cover",
        ),
    ] {
        let r = post(&e, 7, &file, kind).await;
        assert_eq!((r.status, r.text().as_str()), (400, why));
    }
    let hello = e.control("GET", "/v1/hello", None).await.json();
    let has = |v: Value| hello["jobFamilies"].as_array().unwrap().contains(&v);
    assert!(
        hello["features"]
            .as_array()
            .unwrap()
            .contains(&json!("cover"))
    );
    assert!(
        hello["features"]
            .as_array()
            .unwrap()
            .contains(&json!("still"))
    );
    assert!(has(json!({ "kind": "Sprite", "families": ["video"] })));
    assert!(has(
        json!({ "kind": "Cover", "families": ["video", "audio"] })
    ));
    assert!(has(json!({ "kind": "Still", "families": ["video"] })));
}

#[tokio::test]
async fn still_job_stores_a_frame_and_the_control_plane_reads_it() {
    let (e, file) = engine_of("cover", json!({})).await;
    let v = run_kind(&e, 7, &file, json!({ "type": "Still", "info": info() })).await;
    let want = json!({ "type": "Still", "still":
        { "mime": "image/jpeg", "bytes": 9, "atSeconds": 12.0 } });
    assert_eq!(
        (v["state"].as_str(), &v["result"]),
        (Some("done"), &want),
        "{v}"
    );
    let job = v["jobId"].as_str().unwrap();
    let r = e.control("GET", &format!("/v1/stills/7/{job}"), None).await;
    assert_eq!(
        (r.status, r.header("content-type")),
        (200, Some("image/jpeg".into()))
    );
    assert_eq!(&r.body[..], b"\xFF\xD8cover\xFF\xD9");
    assert_eq!(
        e.control("GET", "/v1/stills/7/nope", None).await.status,
        404
    );
    assert_eq!(
        e.control("GET", "/v1/stills/8/nope", None).await.status,
        404
    );
    let kind = json!({ "type": "Still", "info": info(), "atSeconds": 3.5 });
    let v = run_kind(&e, 7, &file, kind).await;
    assert_eq!(v["result"]["still"]["atSeconds"], 3.5, "{v}");
    std::fs::write(e.rt.cache.still_dir(7).with_file_name("x.jpg"), b"x").unwrap();
    assert_eq!(
        e.control("GET", "/v1/stills/7/..%2Fx", None).await.status,
        404
    );
    let r = e
        .control("POST", "/v1/invalidate", Some(json!({ "mediaFileId": 7 })))
        .await;
    assert_eq!(r.status, 200);
    let gone = format!("/v1/stills/7/{job}");
    assert_eq!(e.control("GET", &gone, None).await.status, 404);
}

#[tokio::test]
async fn concurrent_stills_of_one_file_each_keep_their_own_frame() {
    let (e, file) = engine_of("still", json!({})).await;
    let mut jobs = vec![];
    for at in [3.0, 40.0] {
        let rx = e.rt.events.subscribe();
        let kind = json!({ "type": "Still", "info": info(), "atSeconds": at });
        let r = post(&e, 7, &file, kind).await;
        assert_eq!(r.status, 200, "{}", r.text());
        jobs.push((r.json()["jobId"].as_str().unwrap().to_string(), at, rx));
    }
    for (job, _, rx) in &mut jobs {
        let v = done_json(&done(rx, job).await.1);
        assert_eq!(v["state"], "done", "{v}");
    }
    for (job, at, _) in &jobs {
        let r = e.control("GET", &format!("/v1/stills/7/{job}"), None).await;
        assert_eq!(r.status, 200);
        let want = format!("still@{at}");
        assert_eq!(&r.body[..], want.as_bytes(), "frame of the {at}s job");
    }
}

#[tokio::test]
async fn the_sweep_leaves_the_directory_of_a_still_waiting_for_a_slot() {
    let (e, file) = engine_of("still", json!({ "ffmpegSlots": 1 })).await;
    let mut ids = vec![];
    for (media, rx) in [(8, e.rt.events.subscribe()), (9, e.rt.events.subscribe())] {
        let kind = json!({ "type": "Still", "info": info() });
        let r = post(&e, media, &file, kind).await;
        assert_eq!(r.status, 200, "{}", r.text());
        ids.push((r.json()["jobId"].as_str().unwrap().to_string(), rx));
        if media == 8 {
            until("the first run", 30, || !e.ffmpeg_pids().is_empty()).await;
        }
    }
    let waiting = e.rt.cache.still_dir(9);
    until("the queued job's directory", 30, || waiting.is_dir()).await;
    e.rt.cache.sweep_stills(std::time::SystemTime::now());
    for ((id, rx), media) in ids.iter_mut().zip([8, 9]) {
        let v = done_json(&done(rx, id).await.1);
        assert_eq!(v["state"], "done", "{v}");
        let r = e
            .control("GET", &format!("/v1/stills/{media}/{id}"), None)
            .await;
        assert_eq!(r.status, 200, "{id}");
    }
}

fn aac_part(path: &std::path::Path, seconds: f64, title: &str) -> Value {
    json!({ "path": path, "info": {
        "video": [], "audio": [{ "streamIndex": 0, "codec": "aac", "language": "und", "channels": 1,
            "sampleRate": 44100, "profile": "LC" }],
        "subtitles": [], "durationSeconds": seconds, "formatName": "mov,mp4,m4a,3gp,3g2,mj2",
        "tags": { "title": title, "album": "Synthetic Book", "narrator": "Nar Rator" } } })
}

fn merge_kind(dir: &std::path::Path, output: &std::path::Path) -> Value {
    json!({ "type": "Merge", "output": output, "parts": [
        aac_part(&dir.join("a.m4a"), 100.0, "One"), aac_part(&dir.join("b.m4a"), 50.5, "Two")] })
}

fn files_in(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|d| {
            d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[tokio::test]
async fn merge_job_publishes_the_m4b_reports_progress_and_never_overwrites() {
    let (e, file) = engine_of("merge", json!({})).await;
    let out = e.root.join("books/Book.m4b");
    let mut rx = e.rt.events.subscribe();
    let r = post(&e, 7, &file, merge_kind(&e.root, &out)).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let id = r.json()["jobId"].as_str().unwrap().to_string();
    let (progress, ev) = done(&mut rx, &id).await;
    let v = done_json(&ev);
    let bytes = std::fs::metadata(&out).unwrap().len() as f64;
    let want = json!({ "type": "Merge", "merge": { "path": out, "bytes": bytes,
        "durationSeconds": 150.5, "reencoded": false, "chapters": [
            { "startSeconds": 0.0, "endSeconds": 100.0, "title": "One" },
            { "startSeconds": 100.0, "endSeconds": 150.5, "title": "Two" }] } });
    assert_eq!(
        (v["state"].as_str(), &v["result"]),
        (Some("done"), &want),
        "{v}"
    );
    assert!(!progress.is_empty() && progress.iter().all(|p| (0.0..=99.0).contains(p)));
    let written = std::fs::read(&out).unwrap();
    assert!(
        written.windows(8).any(|w| w == b"narrator") && written.ends_with(b"Nar Rator"),
        "the free-form tags are in the moov"
    );
    assert_eq!(
        files_in(&e.root.join("books")),
        ["Book.m4b"],
        "no temporary file"
    );
    assert_eq!(
        files_in(&e.root.join("merge/v1")),
        Vec::<String>::new(),
        "no scratch"
    );
    // The name is taken: the job fails and the file is untouched.
    let v = run_kind(&e, 7, &file, merge_kind(&e.root, &out)).await;
    assert_eq!(v["state"], "failed", "{v}");
    assert!(
        v["error"].as_str().unwrap().starts_with("output exists: "),
        "{v}"
    );
    assert_eq!(std::fs::read(&out).unwrap(), written);
    assert_eq!(files_in(&e.root.join("books")), ["Book.m4b"]);
}

#[tokio::test]
async fn merge_job_leaves_nothing_behind_when_ffmpeg_fails_or_it_is_cancelled() {
    let (e, file) = engine_of("failmerge", json!({})).await;
    let out = e.root.join("books/Book.m4b");
    let v = run_kind(&e, 7, &file, merge_kind(&e.root, &out)).await;
    assert_eq!(v["state"], "failed", "{v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .starts_with("ffmpeg exited with Some(1)"),
        "{v}"
    );
    assert_eq!(files_in(&e.root.join("books")), Vec::<String>::new());
    let (e, file) = engine_of("hangmerge", json!({})).await;
    let out = e.root.join("books/Book.m4b");
    hang_then_cancel(&e, &file, merge_kind(&e.root, &out)).await;
    assert_eq!(files_in(&e.root.join("books")), Vec::<String>::new());
    assert_eq!(files_in(&e.root.join("merge/v1")), Vec::<String>::new());
}

#[tokio::test]
async fn merge_job_respects_the_disk_threshold_and_validates_its_request() {
    let (e, file) = engine_of("merge", json!({ "jobMinFreeBytes": 1e18 })).await;
    let out = e.root.join("books/Book.m4b");
    let v = run_kind(&e, 7, &file, merge_kind(&e.root, &out)).await;
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .starts_with("not enough disk space: "),
        "{v}"
    );
    let book = |f: &dyn Fn(&mut Value)| {
        let mut k = merge_kind(&e.root, &out);
        f(&mut k);
        k
    };
    let video = info();
    for (kind, why) in [
        (
            book(&|k| k["parts"] = json!([])),
            "Merge needs 1 to 500 parts",
        ),
        (
            book(&|k| k["output"] = json!("/books/Book.mp3")),
            "Merge output must be an absolute .m4b path without control characters",
        ),
        (
            book(&|k| k["parts"][1]["path"] = json!("b.m4a")),
            "Merge part 2 path must be absolute, without control characters",
        ),
        (
            book(&|k| k["parts"][1]["path"] = json!("/x/b.m4a\nfile '/etc/passwd'")),
            "Merge part 2 path must be absolute, without control characters",
        ),
        (
            book(&|k| k["parts"][0]["info"] = video.clone()),
            "Merge part 1 is not an audio file",
        ),
        (
            book(&|k| k["parts"][1]["info"]["durationSeconds"] = json!(0)),
            "Merge part 2 has no duration",
        ),
    ] {
        let r = post(&e, 7, &file, kind).await;
        assert_eq!((r.status, r.text().as_str()), (400, why));
    }
    let hello = e.control("GET", "/v1/hello", None).await.json();
    assert!(
        hello["features"]
            .as_array()
            .unwrap()
            .contains(&json!("merge"))
    );
    assert!(
        hello["jobFamilies"]
            .as_array()
            .unwrap()
            .contains(&json!({ "kind": "Merge", "families": ["audio"] }))
    );
}

fn tool_ok(bin: &str, args: &[&std::ffi::OsStr]) -> bool {
    std::process::Command::new(bin)
        .args(["-v", "error"])
        .args(args)
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Synthetic sine-tone parts of an audiobook, probed by the engine: a cover and tags, own
/// chapters, a plain AAC part and a WAV in another format.
async fn real_parts(e: &Engine, dir: &std::path::Path) -> Option<Vec<Value>> {
    let ff = |args: &[&str]| {
        let args: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
        tool_ok(&e.ffmpeg, &args)
    };
    let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
    let chapters = dir.join("chapters.txt");
    std::fs::write(
        &chapters,
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1000\ntitle=Inner A\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=1000\nEND=2500\ntitle=Inner B\n",
    )
    .unwrap();
    let sine = |hz: &str, secs: &str, rate: &str| {
        format!("sine=frequency={hz}:duration={secs}:sample_rate={rate}")
    };
    let made = ff(&[
        "-y",
        "-f",
        "lavfi",
        "-i",
        "color=c=red:size=64x64:rate=1:duration=1",
        "-frames:v",
        "1",
        &p("cover.jpg"),
    ]) && ff(&[
        "-y",
        "-f",
        "lavfi",
        "-i",
        &sine("440", "2", "44100"),
        "-i",
        &p("cover.jpg"),
        "-map",
        "0:a",
        "-map",
        "1:v",
        "-c:a",
        "aac",
        "-b:a",
        "64k",
        "-c:v",
        "copy",
        "-disposition:v",
        "attached_pic",
        "-metadata",
        "title=Part One",
        "-metadata",
        "album=Synth Book",
        "-metadata",
        "artist=Au Thor",
        "-metadata",
        "date=2020",
        &p("p1.m4a"),
    ]) && ff(&[
        "-y",
        "-f",
        "lavfi",
        "-i",
        &sine("550", "2.5", "44100"),
        "-i",
        &chapters.to_string_lossy(),
        "-map",
        "0:a",
        "-map_chapters",
        "1",
        "-c:a",
        "aac",
        "-b:a",
        "64k",
        "-movflags",
        "use_metadata_tags",
        "-metadata",
        "asin=B000TEST00",
        &p("p2.m4a"),
    ]) && ff(&[
        "-y",
        "-f",
        "lavfi",
        "-i",
        &sine("660", "1.5", "44100"),
        "-c:a",
        "aac",
        "-b:a",
        "64k",
        &p("p3.m4a"),
    ]) && ff(&[
        "-y",
        "-f",
        "lavfi",
        "-i",
        &sine("770", "1.5", "22050"),
        "-c:a",
        "pcm_s16le",
        &p("p4.wav"),
    ]);
    if !made {
        return None;
    }
    let mut parts = vec![];
    for (i, n) in ["p1.m4a", "p2.m4a", "p3.m4a", "p4.wav"].iter().enumerate() {
        let body = json!({ "media": { "mediaFileId": i + 1, "path": p(n) } });
        let probed = e.control("POST", "/v1/probe", Some(body)).await.json();
        assert_eq!(probed["ok"], true, "{probed}");
        parts.push(json!({ "path": p(n), "info": probed["info"] }));
    }
    Some(parts)
}

fn ffprobe_json(bin: &str, file: &std::path::Path) -> Value {
    let out = std::process::Command::new(bin)
        .args([
            "-v",
            "error",
            "-show_chapters",
            "-show_entries",
            "format=duration:format_tags",
        ])
        .args(["-of", "json"])
        .arg(file)
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The real ffmpeg on an AVI whose B-frame packets carry no pts: skipped without libx264.
#[tokio::test]
async fn scan_job_with_the_real_ffprobe_times_avi_packets_without_pts() {
    let ffprobe = fliks_engine::tool_path("FFPROBE_PATH", "ffprobe");
    let dir = temp_dir("scan-avi");
    let avi = dir.join("bframes.avi");
    let made = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x240:rate=25",
        "-t",
        "4",
    ]
    .iter()
    .map(std::ffi::OsStr::new)
    .chain(
        [
            "-c:v",
            "libx264",
            "-bf",
            "2",
            "-g",
            "50",
            "-sc_threshold",
            "0",
            "-y",
        ]
        .iter()
        .map(std::ffi::OsStr::new),
    )
    .chain([avi.as_os_str()])
    .collect::<Vec<_>>();
    if !tool_ok(&ffmpeg(), &made) || !tool_ok(&ffprobe, &[std::ffi::OsStr::new("-version")]) {
        eprintln!("ffmpeg with libx264 or ffprobe not available: skipped");
        return;
    }
    let hw = host(HwAccel::None, "/dev/dri/renderD128", "signal");
    let e = engine_with_tools(hw, &ffmpeg(), &ffprobe, "fpcalc", json!({})).await;
    let info = json!({
        "video": [{ "streamIndex": 0, "codec": "h264", "width": 320, "height": 240,
            "frameRate": "25/1", "avgFrameRate": "25/1", "pixelFormat": "yuv420p", "bitDepth": 8 }],
        "audio": [], "subtitles": [],
        "formatName": "avi", "durationSeconds": 4.0, "schemaVersion": 1
    });
    let v = run_kind(&e, 1, &avi, json!({ "type": "Scan", "info": info })).await;
    assert_eq!(v["state"], "done", "{v}");
    let scan = &v["result"]["scan"];
    let keys = scan["keyframes"].as_array().unwrap();
    assert_eq!(keys.len(), 2, "{scan}");
    assert!(
        (keys[1]["pts"].as_f64().unwrap() - 2.0).abs() < 0.1,
        "{scan}"
    );
    assert!((scan["end"].as_f64().unwrap() - 4.0).abs() < 0.1, "{scan}");
}

/// The real ffprobe on a FLAC: a whole file ends at its duration, one cut in the middle short of it.
#[tokio::test]
async fn scan_job_on_an_audio_file_reports_where_a_cut_copy_ends() {
    let ffprobe = fliks_engine::tool_path("FFPROBE_PATH", "ffprobe");
    let dir = temp_dir("scan-flac");
    let whole = dir.join("whole.flac");
    let made = ["-f", "lavfi", "-i", "sine=frequency=440:duration=8", "-y"]
        .iter()
        .map(std::ffi::OsStr::new)
        .chain([whole.as_os_str()])
        .collect::<Vec<_>>();
    if !tool_ok(&ffmpeg(), &made) || !tool_ok(&ffprobe, &[std::ffi::OsStr::new("-version")]) {
        eprintln!("ffmpeg or ffprobe not available: skipped");
        return;
    }
    let bytes = std::fs::read(&whole).unwrap();
    let cut = dir.join("cut.flac");
    std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
    let hw = host(HwAccel::None, "/dev/dri/renderD128", "signal");
    let e = engine_with_tools(hw, &ffmpeg(), &ffprobe, "fpcalc", json!({})).await;
    let info = json!({
        "video": [],
        "audio": [{ "streamIndex": 0, "codec": "flac", "language": "und", "channels": 1, "sampleRate": 44100 }],
        "subtitles": [], "formatName": "flac", "durationSeconds": 8.0, "schemaVersion": 1
    });
    let end_of = |v: &Value| v["result"]["scan"]["end"].as_f64().unwrap();
    let v = run_kind(&e, 1, &whole, json!({ "type": "Scan", "info": info })).await;
    assert_eq!(v["state"], "done", "{v}");
    assert!((end_of(&v) - 8.0).abs() < 0.1, "{v}");
    assert!(
        v["result"]["scan"]["keyframes"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let v = run_kind(&e, 2, &cut, json!({ "type": "Scan", "info": info })).await;
    assert_eq!(v["state"], "done", "{v}");
    assert!(end_of(&v) < 7.0, "{v}");
}

/// The real ffmpeg on synthetic parts, once copied and once encoded: skipped without ffmpeg.
#[tokio::test]
async fn merge_job_with_the_real_ffmpeg_copies_or_encodes_and_chapters_the_parts() {
    let ffprobe = fliks_engine::tool_path("FFPROBE_PATH", "ffprobe");
    if !tool_ok(&ffmpeg(), &[std::ffi::OsStr::new("-version")])
        || !tool_ok(&ffprobe, &[std::ffi::OsStr::new("-version")])
    {
        eprintln!("ffmpeg or ffprobe not available: skipped");
        return;
    }
    let pause = if cfg!(unix) { "signal" } else { "stdin" };
    let hw = host(HwAccel::None, "/dev/dri/renderD128", pause);
    let e = engine_with_tools(hw, &ffmpeg(), &ffprobe, "fpcalc", json!({})).await;
    let dir = temp_dir("merge-real");
    let Some(parts) = real_parts(&e, &dir).await else {
        eprintln!("ffmpeg cannot make the synthetic parts: skipped");
        return;
    };
    let first = PathBuf::from(parts[0]["path"].as_str().unwrap());
    let tags = json!({ "narrator": "Nar Rator", "series": "Series X" });
    let cases = [
        (
            "copy.m4b",
            &parts[..3],
            false,
            6.0,
            vec![
                ("Part One", 0.0),
                ("Inner A", 2.0),
                ("Inner B", 3.0),
                ("Part 3", 4.5),
            ],
        ),
        (
            "encode.m4b",
            &[&parts[..2], &parts[3..]].concat()[..],
            true,
            6.0,
            vec![
                ("Part One", 0.0),
                ("Inner A", 2.0),
                ("Inner B", 3.0),
                ("Part 3", 4.5),
            ],
        ),
    ];
    for (name, set, reencoded, total, chapters) in cases {
        let out = dir.join(name);
        let kind = json!({ "type": "Merge", "parts": set, "output": out, "tags": tags });
        let v = run_kind(&e, 1, &first, kind).await;
        assert_eq!(v["state"], "done", "{name}: {v}");
        assert_eq!(v["result"]["merge"]["reencoded"], reencoded, "{name}");
        let probed = ffprobe_json(&ffprobe, &out);
        let got: Vec<(String, f64)> = probed["chapters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["tags"]["title"].as_str().unwrap().into(),
                    c["start_time"].as_str().unwrap().parse().unwrap(),
                )
            })
            .collect();
        assert_eq!(got.len(), chapters.len(), "{name}: {probed}");
        for ((title, at), (want, want_at)) in got.iter().zip(&chapters) {
            assert!(
                title == want && (at - want_at).abs() < 0.05,
                "{name}: {title} {at}"
            );
        }
        let seconds: f64 = probed["format"]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((seconds - total).abs() < 0.15, "{name}: {seconds}s");
        let t = &probed["format"]["tags"];
        let tag = |k: &str| t[k].as_str().unwrap_or_default().to_string();
        assert_eq!(
            [
                tag("title"),
                tag("album"),
                tag("artist"),
                tag("date"),
                tag("narrator"),
                tag("series"),
                tag("asin")
            ],
            [
                "Synth Book",
                "Synth Book",
                "Au Thor",
                "2020",
                "Nar Rator",
                "Series X",
                "B000TEST00"
            ],
            "{name}: {t}"
        );
        let body = json!({ "media": { "mediaFileId": 9, "path": out } });
        let info = e.control("POST", "/v1/probe", Some(body)).await.json()["info"].clone();
        assert_eq!(info["cover"]["codec"], "mjpeg", "{name}: the cover is kept");
        assert_eq!(info["audio"][0]["codec"], "aac", "{name}");
    }
    assert!(e.ffmpeg_pids().is_empty());
}

fn pcm_kind(output: &std::path::Path) -> Value {
    json!({ "type": "Pcm", "output": output })
}

#[tokio::test]
async fn pcm_job_publishes_the_file_never_overwrites_and_cleans_up_on_failure() {
    let (e, file) = engine_of("pcm", json!({})).await;
    let out = e.root.join("stems/v.pcm");
    let v = run_kind(&e, 7, &file, pcm_kind(&out)).await;
    let want = json!({ "type": "Pcm", "pcm": { "path": out, "bytes": 100.0,
        "rate": 24000, "channels": 1 } });
    assert_eq!(
        (v["state"].as_str(), &v["result"]),
        (Some("done"), &want),
        "{v}"
    );
    assert_eq!(
        files_in(&e.root.join("stems")),
        ["v.pcm"],
        "no temporary file"
    );
    let v = run_kind(&e, 7, &file, pcm_kind(&out)).await;
    assert_eq!(v["state"], "failed", "{v}");
    assert_eq!(std::fs::read(&out).unwrap().len(), 100);
    let r = post(&e, 7, &file, json!({ "type": "Pcm", "output": "v.pcm" })).await;
    assert_eq!(r.status, 400, "{}", r.text());

    let (e, file) = engine_of("failpcm", json!({})).await;
    let out = e.root.join("stems/f.pcm");
    let v = run_kind(&e, 7, &file, pcm_kind(&out)).await;
    assert_eq!(v["state"], "failed", "{v}");
    assert_eq!(files_in(&e.root.join("stems")), Vec::<String>::new());
}

#[tokio::test]
async fn pcm_job_with_the_real_ffmpeg_writes_rate_channels_and_two_bytes_per_sample() {
    let ffprobe = fliks_engine::tool_path("FFPROBE_PATH", "ffprobe");
    let pause = if cfg!(unix) { "signal" } else { "stdin" };
    let hw = host(HwAccel::None, "/dev/dri/renderD128", pause);
    let e = engine_with_tools(hw, &ffmpeg(), &ffprobe, "fpcalc", json!({})).await;
    let dir = temp_dir("pcm-real");
    let src = dir.join("tone.flac");
    let made = tool_ok(
        &e.ffmpeg,
        &[
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2:sample_rate=44100",
        ]
        .iter()
        .chain(&[src.to_str().unwrap()])
        .map(std::ffi::OsStr::new)
        .collect::<Vec<_>>(),
    );
    if !made {
        eprintln!("ffmpeg not available: skipped");
        return;
    }
    e.stub.file(7, &src);
    for (name, rate, channels) in [("a.pcm", None, None), ("b.pcm", Some(16000), Some(2))] {
        let out = dir.join(name);
        let mut kind = pcm_kind(&out);
        kind["rate"] = json!(rate);
        kind["channels"] = json!(channels);
        let v = run_kind(&e, 7, &src, kind).await;
        assert_eq!(v["state"], "done", "{name}: {v}");
        let (r, c) = (rate.unwrap_or(24000), channels.unwrap_or(1));
        assert_eq!(v["result"]["pcm"]["rate"], r);
        assert_eq!(v["result"]["pcm"]["channels"], c);
        let got = std::fs::metadata(&out).unwrap().len() as i64;
        let want = i64::from(r * c * 2 * 2);
        assert!(
            (got - want).abs() <= i64::from(c * 2 * 1024),
            "{name}: {got} vs {want}"
        );
    }
}

/// The real ffmpeg on synthetic audio: a duration ffprobe guesses from the bitrate is flagged
/// (ADTS, VBR MP3 without Xing), a FLAC's is not, and an MP3 with a cover scans as audio.
#[tokio::test]
async fn probe_flags_a_duration_estimated_from_the_bitrate() {
    let ffprobe = fliks_engine::tool_path("FFPROBE_PATH", "ffprobe");
    let dir = temp_dir("probe-estimated");
    let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
    let ff = |args: &[&str]| {
        let args: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
        tool_ok(&ffmpeg(), &args)
    };
    let sine = ["-f", "lavfi", "-i", "sine=frequency=440:duration=20"];
    let made = ff(&[
        "-y",
        "-f",
        "lavfi",
        "-i",
        "color=c=red:size=64x64:rate=1:duration=1",
        "-frames:v",
        "1",
        &p("cover.jpg"),
    ]) && ff(&[&["-y"], &sine[..], &["-c:a", "aac", &p("a.aac")]].concat())
        && ff(&[
            &["-y"],
            &sine[..],
            &[
                "-c:a",
                "libmp3lame",
                "-q:a",
                "4",
                "-write_xing",
                "0",
                &p("v.mp3"),
            ],
        ]
        .concat())
        && ff(&[&["-y"], &sine[..], &["-c:a", "flac", &p("f.flac")]].concat())
        && ff(&[
            &["-y"],
            &sine[..],
            &["-i", &p("cover.jpg"), "-map", "0:a", "-map", "1:v"],
            &[
                "-c:a",
                "libmp3lame",
                "-q:a",
                "4",
                "-write_xing",
                "0",
                "-c:v",
                "copy",
            ],
            &["-disposition:v", "attached_pic", &p("c.mp3")],
        ]
        .concat());
    if !made || !tool_ok(&ffprobe, &[std::ffi::OsStr::new("-version")]) {
        eprintln!("ffmpeg or ffprobe not available: skipped");
        return;
    }
    let hw = host(HwAccel::None, "/dev/dri/renderD128", "signal");
    let e = engine_with_tools(hw, &ffmpeg(), &ffprobe, "fpcalc", json!({})).await;
    let mut infos = vec![];
    for (i, (n, estimated)) in [
        ("a.aac", true),
        ("v.mp3", true),
        ("f.flac", false),
        ("c.mp3", true),
    ]
    .iter()
    .enumerate()
    {
        let body = json!({ "media": { "mediaFileId": i + 1, "path": p(n) } });
        let probed = e.control("POST", "/v1/probe", Some(body)).await.json();
        assert_eq!(probed["ok"], true, "{n}: {probed}");
        let flag = &probed["info"]["durationEstimated"];
        assert_eq!(flag.as_bool().unwrap_or(false), *estimated, "{n}: {probed}");
        infos.push(probed["info"].clone());
    }
    let v = run_kind(
        &e,
        9,
        &dir.join("c.mp3"),
        json!({ "type": "Scan", "info": infos[3] }),
    )
    .await;
    assert_eq!(v["state"], "done", "{v}");
    let scan = &v["result"]["scan"];
    assert!(scan["keyframes"].as_array().unwrap().is_empty(), "{v}");
    assert!((scan["end"].as_f64().unwrap() - 20.0).abs() < 0.5, "{v}");
}

#[cfg(unix)]
fn copy_device() -> Value {
    json!({ "device": {
        "directPlayProfiles": [{ "containers": ["mp4"], "videoCodecs": ["h264"], "audioCodecs": ["aac"] }],
        "rejectCopy": false } })
}

#[cfg(unix)]
#[tokio::test]
async fn an_open_shares_one_deadline_and_leaves_its_scan_a_held_job() {
    // The rotation probe and the packet scan both hang.
    let (e, file) = engine_of("hangscan", json!({})).await;
    let info = serde_json::from_value(info()).unwrap();
    let started = std::time::Instant::now();
    let open = e.open(9, &file, &info, "alice", copy_device()).await;
    assert!(
        started.elapsed() < std::time::Duration::from_millis(9500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(open["hints"]["scanMissing"], true);
    until_async("the scan is held behind the session", 30, || async {
        let jobs = e.control("GET", "/v1/jobs", None).await.json();
        jobs[0]["state"] == "paused" && jobs[0]["pauseReason"] == "session"
    })
    .await;
    e.rt.shutdown().await;
}

#[tokio::test]
async fn one_file_at_a_time_is_read_from_a_rotational_disk() {
    let (e, file) = engine_of("hangscan", json!({ "ffmpegSlots": 4 })).await;
    *e.rt.jobs.disk_of.lock().unwrap() = Some(|_| Some("8:0".into()));
    let other = file.with_file_name("other.mkv");
    std::fs::write(&other, b"x").unwrap();
    let scan = json!({ "type": "Scan", "info": info() });
    let id = |r: Res| r.json()["jobId"].as_str().unwrap().to_string();
    let first = id(post(&e, 7, &file, scan.clone()).await);
    let second = id(post(&e, 8, &other, scan).await);
    until("the first scan runs", 30, || !e.ffmpeg_pids().is_empty()).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(job(&e, &second).await["state"], "queued");
    // The same file's next job reads behind the first.
    let head = json!({ "type": "Fingerprint", "window": { "type": "head" } });
    let same = id(post(&e, 7, &file, head).await);
    until_async("same file, same time", 30, || async {
        job(&e, &same).await["state"] == "running"
    })
    .await;
    for j in [first, same] {
        e.control("DELETE", &format!("/v1/jobs/{j}"), None).await;
    }
    until_async("the disk is free", 30, || async {
        job(&e, &second).await["state"] == "running"
    })
    .await;
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_disk_lookup_that_never_answers_does_not_keep_the_job_queued() {
    let (e, file) = engine_of("hangscan", json!({})).await;
    *e.rt.jobs.disk_of.lock().unwrap() = Some(|_| {
        loop {
            std::thread::park();
        }
    });
    let scan = json!({ "type": "Scan", "info": info() });
    let id = post(&e, 7, &file, scan).await.json()["jobId"].clone();
    until("the scan runs", 30, || !e.ffmpeg_pids().is_empty()).await;
    assert_eq!(job(&e, id.as_str().unwrap()).await["state"], "running");
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_late_disk_answer_still_gates_the_jobs_after_it() {
    let (e, file) = engine_of("hangscan", json!({ "ffmpegSlots": 4 })).await;
    *e.rt.jobs.disk_of.lock().unwrap() = Some(|path| {
        if path.ends_with("other.mkv") {
            return Some("8:0".into());
        }
        std::thread::sleep(std::time::Duration::from_secs(7));
        Some("8:0".into())
    });
    let other = file.with_file_name("other.mkv");
    std::fs::write(&other, b"x").unwrap();
    let scan = json!({ "type": "Scan", "info": info() });
    post(&e, 7, &file, scan.clone()).await;
    until("starts ungated", 30, || !e.ffmpeg_pids().is_empty()).await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let id = post(&e, 8, &other, scan).await.json()["jobId"].clone();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(job(&e, id.as_str().unwrap()).await["state"], "queued");
    e.rt.shutdown().await;
}

#[tokio::test]
async fn a_verify_reads_nothing_while_playback_holds_the_disk() {
    let (e, file) = engine_of("sub", json!({})).await;
    let windows = subtitle_segments(&e, &file, info()).await;
    // A file that cannot be opened: a read outside the slot would fail the job at once.
    let missing = file.with_file_name("missing.mkv");
    let verify = json!({ "type": "Verify", "payload": { "info": info() } });
    let id = post(&e, 8, &missing, verify).await.json()["jobId"]
        .as_str()
        .unwrap()
        .to_string();
    until_async("held before its read", 30, || async {
        job(&e, &id).await["state"] == "paused"
    })
    .await;
    pause_session(&e, &windows[0]);
    until_async("read once playback lets go", 30, || async {
        job(&e, &id).await["state"] == "failed"
    })
    .await;
    assert!(
        job(&e, &id).await["error"]
            .as_str()
            .unwrap()
            .starts_with("access:")
    );
}
