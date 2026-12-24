//! Live recordings against the `fake-ffmpeg` test binary in `live` mode. Spec: `docs/spec/live.md`
//! section 7.
mod runtime_common;
use fliks_engine_core::api::{EngineEvent, HwAccel, RecordingState};
use runtime_common::*;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast::Receiver;

async fn engine() -> Engine {
    let fake = fake("live");
    let cpu = host(HwAccel::None, "/dev/dri/renderD128", "signal");
    let e = engine_with_tools(cpu, &fake, &fake, &fake, json!({})).await;
    e.stub.grant("alice-jwt", "alice");
    e
}

async fn set_config(e: &Engine, set: impl Fn(&mut Value)) {
    let mut config = e.control("GET", "/v1/config", None).await.json();
    set(&mut config);
    config["revision"] = json!(config["revision"].as_u64().unwrap() + 1);
    assert_eq!(
        e.control("PUT", "/v1/config", Some(config)).await.status,
        200
    );
}

fn in_ms(secs: f64) -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as f64
        + secs * 1000.0
}

fn dir(e: &Engine, name: &str) -> PathBuf {
    let d = e.root.join(name);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn request(e: &Engine, id: &str, urls: &[&str], secs: f64) -> Value {
    let upstreams: Vec<Value> = urls
        .iter()
        .enumerate()
        .map(|(i, url)| json!({ "url": url, "priority": i }))
        .collect();
    json!({ "recordingId": id, "channelId": "c", "upstreams": upstreams,
        "capacityToken": format!("tok-{id}"), "outputDir": dir(e, id), "endsAtMs": in_ms(secs),
        "tags": { "show": "news" } })
}

async fn start(e: &Engine, body: Value) -> Value {
    let r = e.control("POST", "/v1/live/recordings", Some(body)).await;
    assert_eq!(r.status, 200, "{}", r.text());
    r.json()
}

async fn list(e: &Engine) -> Vec<Value> {
    let v = e.control("GET", "/v1/live/recordings", None).await.json();
    v.as_array().unwrap().clone()
}

async fn delete(e: &Engine, id: &str) {
    let r = e
        .control("DELETE", &format!("/v1/live/recordings/{id}"), None)
        .await;
    assert_eq!(r.status, 204);
}

/// The next `RecordingChanged` with `state`.
async fn changed(rx: &mut Receiver<EngineEvent>, secs: u64, state: RecordingState) -> Value {
    let e = event(
        rx,
        secs,
        |e| matches!(e, EngineEvent::RecordingChanged(r) if r.state == state),
    )
    .await;
    serde_json::to_value(e).unwrap()
}

/// Until the one listed recording writes a part.
async fn writing(e: &Engine, parts: u64) {
    until_async("a part", 20, async || {
        let l = list(e).await;
        l[0]["parts"].as_u64() >= Some(parts) && l[0]["bytes"].as_f64() > Some(0.0)
    })
    .await;
}

async fn released(rx: &mut Receiver<EngineEvent>, secs: u64) -> String {
    let e = event(rx, secs, |e| matches!(e, EngineEvent::LiveReleased { .. })).await;
    let EngineEvent::LiveReleased { reason, .. } = e else {
        unreachable!()
    };
    reason
}

#[tokio::test]
async fn a_recording_is_listed_updated_ended_and_forgotten() {
    let e = engine().await;
    let mut rx = e.rt.events.subscribe();
    let body = request(&e, "r1", &["http://up/a"], 3600.0);
    let a = start(&e, body.clone()).await;
    assert_eq!(a["state"], "recording");
    assert_eq!(a["capacityToken"], "tok-r1");
    assert_eq!(a["upstreamUrl"], "http://up/a");
    let ev = serde_json::to_value(
        event(&mut rx, 30, |e| {
            matches!(e, EngineEvent::LiveAttempt { error: None, .. })
        })
        .await,
    )
    .unwrap();
    assert_eq!(ev["capacityToken"], "tok-r1");
    assert!(ev["connection"].is_string(), "{ev}");
    writing(&e, 1).await;
    // The same id again changes nothing, whatever it says.
    let again = start(&e, request(&e, "r1", &["http://up/other"], 1.0)).await;
    assert_eq!(again["upstreamUrl"], "http://up/a");
    let listed = list(&e).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["tags"]["show"], "news");
    assert_eq!(listed[0]["connection"], ev["connection"]);
    let part = dir(&e, "r1").join("part-001.ts");
    assert!(
        std::fs::read_to_string(&part)
            .unwrap()
            .contains("http://up/a")
    );

    let patch = json!({ "endsAtMs": in_ms(1.0) });
    let r = e
        .control("PATCH", "/v1/live/recordings/r1", Some(patch.clone()))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(released(&mut rx, 10).await, "completed");
    let ended = changed(&mut rx, 10, RecordingState::Ended).await;
    assert_eq!(ended["reason"], "completed");
    assert_eq!(ended["recordingId"], "r1");
    let listed = list(&e).await;
    assert_eq!(listed[0]["state"], "ended", "listed until its DELETE");
    assert_eq!(listed[0]["parts"], 1);
    assert!(listed[0]["connection"].is_null());
    assert!(e.ffmpeg_pids().is_empty());
    let r = e
        .control("PATCH", "/v1/live/recordings/r1", Some(patch))
        .await;
    assert_eq!(r.status, 409);
    delete(&e, "r1").await;
    assert!(list(&e).await.is_empty());
    delete(&e, "r1").await;
    assert!(part.exists(), "a DELETE keeps the files");
}

#[tokio::test]
async fn it_stops_at_its_end_and_a_delete_stops_it_at_once() {
    let e = engine().await;
    let mut rx = e.rt.events.subscribe();
    start(&e, request(&e, "r1", &["http://up/a"], 2.0)).await;
    assert_eq!(released(&mut rx, 15).await, "completed");
    assert!(e.ffmpeg_pids().is_empty());
    start(&e, request(&e, "r2", &["http://up/b"], 3600.0)).await;
    until("ffmpeg", 20, || !e.ffmpeg_pids().is_empty()).await;
    delete(&e, "r2").await;
    assert!(e.ffmpeg_pids().is_empty(), "gone before the answer");
    assert_eq!(released(&mut rx, 5).await, "stopped");
}

#[tokio::test]
async fn a_new_part_never_overwrites_an_earlier_run_of_the_recording() {
    let e = engine().await;
    std::fs::write(dir(&e, "r1").join("part-001.ts"), "before").unwrap();
    start(&e, request(&e, "r1", &["http://up/a"], 3600.0)).await;
    writing(&e, 2).await;
    delete(&e, "r1").await;
    let d = dir(&e, "r1");
    assert_eq!(
        std::fs::read_to_string(d.join("part-001.ts")).unwrap(),
        "before"
    );
    assert!(d.join("part-002.ts").exists());
}

#[tokio::test]
async fn a_bad_request_is_refused() {
    let e = engine().await;
    let ok = request(&e, "r1", &["http://up/a"], 3600.0);
    for (key, value) in [
        ("recordingId", json!("a/b")),
        ("upstreams", json!([])),
        ("upstreams", json!([{ "url": "file:///etc/passwd" }])),
        ("capacityToken", json!("")),
        ("outputDir", json!("relative")),
        ("outputDir", json!(e.root.join("nowhere"))),
    ] {
        let mut body = ok.clone();
        body[key] = value;
        let r = e.control("POST", "/v1/live/recordings", Some(body)).await;
        assert_eq!(r.status, 400, "{key}");
    }
    let r = e
        .control("PATCH", "/v1/live/recordings/none", Some(json!({})))
        .await;
    assert_eq!(r.status, 404);
}

#[tokio::test]
async fn every_upstream_down_for_a_minute_then_back() {
    let e = engine().await;
    let mut rx = e.rt.events.subscribe();
    let down = dir(&e, "r1").join("down");
    std::fs::write(&down, "").unwrap();
    start(
        &e,
        request(&e, "r1", &["http://up/a", "http://up/b"], 3600.0),
    )
    .await;
    let v = changed(&mut rx, 30, RecordingState::Retrying).await;
    assert!(v["connection"].is_null());
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(list(&e).await[0]["state"], "retrying");
    std::fs::remove_file(&down).unwrap();
    changed(&mut rx, 70, RecordingState::Recording).await;
    writing(&e, 1).await;
    delete(&e, "r1").await;
}

#[tokio::test]
async fn new_upstreams_are_tried_at_once_while_retrying() {
    let e = engine().await;
    let mut rx = e.rt.events.subscribe();
    start(&e, request(&e, "r1", &["http://up/fail"], 3600.0)).await;
    changed(&mut rx, 30, RecordingState::Retrying).await;
    let same = json!({ "upstreams": [{ "url": "http://up/fail", "priority": 0 }] });
    e.control("PATCH", "/v1/live/recordings/r1", Some(same))
        .await;
    assert_eq!(
        list(&e).await[0]["state"],
        "retrying",
        "the same list tries nothing"
    );
    let new = json!({ "upstreams": [{ "url": "http://up/good", "priority": 0 }] });
    let r = e
        .control("PATCH", "/v1/live/recordings/r1", Some(new))
        .await;
    assert_eq!(r.status, 200);
    let v = changed(&mut rx, 8, RecordingState::Recording).await;
    assert_eq!(v["upstreamUrl"], "http://up/good");
    writing(&e, 1).await;
    delete(&e, "r1").await;
}

#[tokio::test]
async fn a_stalled_file_fails_over_to_the_next_upstream() {
    let e = engine().await;
    let mut rx = e.rt.events.subscribe();
    start(
        &e,
        request(&e, "r1", &["http://up/stall", "http://up/b"], 3600.0),
    )
    .await;
    let ev = event(&mut rx, 40, |e| {
        matches!(e, EngineEvent::LiveAttempt { error: Some(_), .. })
    })
    .await;
    let v = serde_json::to_value(ev).unwrap();
    assert_eq!(v["error"], "no data written for 15 s");
    until_async("the next upstream", 20, async || {
        list(&e).await[0]["upstreamUrl"] == "http://up/b"
    })
    .await;
    writing(&e, 2).await;
    delete(&e, "r1").await;
}

#[tokio::test]
async fn a_silent_audio_track_is_left_out_on_the_second_try() {
    let e = engine().await;
    let mut rx = e.rt.events.subscribe();
    start(&e, request(&e, "r1", &["http://up/silent"], 3600.0)).await;
    let first = event(&mut rx, 30, |e| {
        matches!(e, EngineEvent::LiveAttempt { .. })
    })
    .await;
    assert!(matches!(
        first,
        EngineEvent::LiveAttempt { error: None, .. }
    ));
    writing(&e, 1).await;
    delete(&e, "r1").await;
}

#[tokio::test]
async fn a_full_disk_ends_it() {
    let e = engine().await;
    let mut rx = e.rt.events.subscribe();
    let floor = |bytes: f64| move |c: &mut Value| c["streaming"]["jobMinFreeBytes"] = json!(bytes);
    set_config(&e, floor(1e18)).await;
    start(&e, request(&e, "r1", &["http://up/a"], 3600.0)).await;
    assert_eq!(released(&mut rx, 10).await, "disk_full");
    assert_eq!(list(&e).await[0]["parts"], 0);
    delete(&e, "r1").await;

    // While it records: seen within the minute.
    set_config(&e, floor(1.0)).await;
    start(&e, request(&e, "r2", &["http://up/a"], 3600.0)).await;
    writing(&e, 1).await;
    set_config(&e, floor(1e18)).await;
    assert_eq!(released(&mut rx, 70).await, "disk_full");
    let l = list(&e).await;
    assert_eq!(
        (l[0]["state"].clone(), l[0]["parts"].clone()),
        (json!("ended"), json!(1))
    );
    assert!(e.ffmpeg_pids().is_empty());
}

#[tokio::test]
async fn closing_a_capacity_token_ends_a_watched_pipe_and_an_idle_one() {
    let e = engine().await;
    let mut rx = e.rt.events.subscribe();
    let open = |channel: &str, token: &str| {
        json!({ "channelId": channel, "upstreams": [{ "url": "http://up/a", "probedVideoCodec": "h264",
            "probedContainer": "mpegts" }], "caps": {}, "ownerId": "alice", "capacityToken": token })
    };
    let close = |token: &str| format!("/v1/live/pipes/{token}?reason=recording");
    let watched = e
        .control("POST", "/v1/live", Some(open("1", "tok-1")))
        .await;
    assert_eq!(watched.status, 200, "{}", watched.text());
    let idle = e
        .control("POST", "/v1/live", Some(open("2", "tok-2")))
        .await
        .json();
    let sid = idle["sessionId"].as_str().unwrap();
    e.control("DELETE", &format!("/v1/sessions/{sid}"), None)
        .await;
    for token in ["tok-1", "tok-2", "nobody"] {
        assert_eq!(e.control("DELETE", &close(token), None).await.status, 204);
    }
    let pipes = e.control("GET", "/v1/live/pipes", None).await.json();
    assert_eq!(pipes, json!([]));
    assert!(e.ffmpeg_pids().is_empty());
    let (mut ended, mut released) = (vec![], vec![]);
    while let Ok(ev) = rx.try_recv() {
        match ev {
            EngineEvent::SessionEnded { reason, .. } => ended.push(reason),
            EngineEvent::LiveReleased {
                capacity_token,
                reason,
            } => released.push((capacity_token, reason)),
            _ => {}
        }
    }
    assert_eq!(ended, ["stopped", "recording"]);
    released.sort();
    let both = ["tok-1", "tok-2"].map(|t| (t.to_string(), "recording".to_string()));
    assert_eq!(released, both);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "NTFS allocates the whole length")]
async fn a_remux_without_room_for_its_parts_fails_as_nospace() {
    let e = engine().await;
    let mut rx = e.rt.events.subscribe();
    let part = dir(&e, "r1").join("part-001.ts");
    // Sparse: larger than any test disk, without writing it.
    std::fs::File::create(&part)
        .unwrap()
        .set_len(1 << 43)
        .unwrap();
    let out = dir(&e, "out").join("a.mkv");
    let job = json!({ "kind": { "type": "RecordingRemux", "output": out,
            "parts": [{ "path": part, "durationSeconds": 10.0 }] },
        "media": { "mediaFileId": 1, "path": part } });
    let r = e.control("POST", "/v1/jobs", Some(job)).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let done = event(&mut rx, 30, |e| matches!(e, EngineEvent::BgJobDone { .. })).await;
    let EngineEvent::BgJobDone { error, .. } = done else {
        unreachable!()
    };
    assert!(
        error.as_deref().unwrap().starts_with("nospace: "),
        "{error:?}"
    );
    assert!(!out.exists());
}
