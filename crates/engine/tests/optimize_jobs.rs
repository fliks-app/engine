//! The `Optimize` and `Verify` jobs on lavfi-generated media with the real ffmpeg: remux with
//! retagging, verification of the output, refusal of a bad source, staged files, validation.
//! Skipped without ffmpeg; the re-encode needs libx265 and runs where it exists (CI).
mod runtime_common;
use fliks_engine_core::api::{EngineEvent, HwAccel};
use fliks_engine_core::jobs::optimize as opt;
use runtime_common::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn ok(bin: &str, args: &[&str]) -> bool {
    std::process::Command::new(bin)
        .args(["-v", "error"])
        .args(args)
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn encoder(bin: &str, name: &str) -> bool {
    std::process::Command::new(bin)
        .args(["-hide_banner", "-encoders"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(name))
}

/// Every MKV output goes through `mkvpropedit` (`MKVPROPEDIT_PATH`).
fn has_mkvpropedit() -> bool {
    let bin = std::env::var("MKVPROPEDIT_PATH").unwrap_or("mkvpropedit".into());
    ok(&bin, &["--version"])
}

struct Fixture {
    e: Engine,
    dir: TempDir,
    src: PathBuf,
    info: Value,
}

/// A 30 s MKV (H.264, one AAC track, one SRT) made by ffmpeg and probed by the engine.
async fn fixture(seconds: u32) -> Option<Fixture> {
    fixture_with(seconds, "mkv", false).await
}

/// `cover`: a JPEG picture embedded as MP4 `covr` or MKV image attachment.
async fn fixture_with(seconds: u32, ext: &str, cover: bool) -> Option<Fixture> {
    fixture_on(seconds, ext, cover, HwAccel::None).await
}

/// `fixture_with` on an engine whose host reports the GPU backend `hw`.
async fn fixture_on(seconds: u32, ext: &str, cover: bool, hw: HwAccel) -> Option<Fixture> {
    let ffprobe = fliks_engine::tool_path("FFPROBE_PATH", "ffprobe");
    if !ok(&ffmpeg(), &["-version"]) || !ok(&ffprobe, &["-version"]) {
        eprintln!("ffmpeg or ffprobe not available: skipped");
        return None;
    }
    if ext == "mkv" && !has_mkvpropedit() {
        eprintln!("mkvpropedit not available: skipped");
        return None;
    }
    let pause = if cfg!(unix) { "signal" } else { "stdin" };
    let e = engine_with_tools(
        host(hw, "/dev/dri/renderD128", pause),
        &ffmpeg(),
        &ffprobe,
        "fpcalc",
        json!({}),
    )
    .await;
    let dir = temp_dir("optimize");
    let srt = dir.join("in.srt");
    std::fs::write(&srt, "1\n00:00:01,000 --> 00:00:02,000\nhello\n").unwrap();
    let src = dir.join(format!("movie.{ext}"));
    let jpg = dir.join("cover.jpg");
    let d = seconds.to_string();
    let mkv = ext == "mkv";
    let picture = !cover
        || ok(
            &ffmpeg(),
            &[
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:size=64x64:rate=1",
                "-frames:v",
                "1",
                jpg.to_str().unwrap(),
            ],
        );
    let (video, tone) = (
        format!("testsrc2=size=320x180:rate=24:duration={d}"),
        format!("sine=frequency=440:duration={d}"),
    );
    let (srt, jpg) = (srt.to_str().unwrap(), jpg.to_str().unwrap());
    let mut args = vec![
        "-y", "-f", "lavfi", "-i", &video, "-f", "lavfi", "-i", &tone,
    ];
    args.extend(["-i", srt]);
    if cover && !mkv {
        args.extend(["-i", jpg]);
    }
    args.extend(["-map", "0:v", "-map", "1:a", "-map", "2:s"]);
    if cover && !mkv {
        args.extend([
            "-map",
            "3:v",
            "-c:v:1",
            "copy",
            "-disposition:v:1",
            "attached_pic",
        ]);
    }
    args.extend([
        "-c:v:0", "libx264", "-g", "24", "-pix_fmt", "yuv420p", "-c:a", "aac",
    ]);
    args.extend(["-c:s", if mkv { "copy" } else { "mov_text" }]);
    args.extend(["-metadata:s:a:0", "language=eng"]);
    if cover && mkv {
        args.extend(["-attach", jpg, "-metadata:s:t", "mimetype=image/jpeg"]);
    }
    let out = src.to_str().unwrap();
    args.push(out);
    let made = picture && ok(&ffmpeg(), &args);
    if !made {
        eprintln!("ffmpeg cannot make the synthetic file: skipped");
        return None;
    }
    let body = json!({ "media": { "mediaFileId": 1, "path": src } });
    let info = e.control("POST", "/v1/probe", Some(body)).await.json()["info"].clone();
    assert_eq!(info["audio"][0]["language"], "eng", "{info}");
    Some(Fixture { e, dir, src, info })
}

async fn run_kind(f: &Fixture, kind: Value) -> Value {
    let mut rx = f.e.rt.events.subscribe();
    let body = json!({ "kind": kind, "media": { "mediaFileId": 1, "path": f.src } });
    let r = f.e.control("POST", "/v1/jobs", Some(body)).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let id = r.json()["jobId"].as_str().unwrap().to_string();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(300), rx.recv())
            .await
            .expect("BgJobDone")
            .unwrap();
        if let EngineEvent::BgJobDone { job_id, .. } = &ev
            && *job_id == id
        {
            return serde_json::to_value(&ev).unwrap();
        }
    }
}

fn optimize(f: &Fixture, plan: Value, staged: &Path) -> Value {
    json!({ "type": "Optimize", "payload": {
        "info": f.info, "plan": plan, "stagedPath": staged } })
}

fn dir_names(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(d)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[tokio::test]
async fn a_remux_retags_a_track_and_hands_back_a_verified_hashed_output() {
    let Some(f) = fixture(8).await else { return };
    let staged = f.dir.join(".fliks-opt-1-1.tmp");
    let plan = json!({ "level": "remux", "streams": [
        { "streamIndex": 1, "keep": true, "language": "fre", "title": "Français" }] });
    let before = std::fs::read(&f.src).unwrap();
    let v = run_kind(&f, optimize(&f, plan, &staged)).await;
    assert_eq!(v["state"], "done", "{v}");
    let m = &v["result"]["optimize"];
    assert_eq!(m["level"], "remux");
    assert_eq!(m["stagedPath"], staged.to_str().unwrap());
    assert_eq!(
        m["outSize"],
        std::fs::metadata(&staged).unwrap().len() as f64
    );
    assert_eq!(m["outSha256"].as_str().unwrap().len(), 64);
    assert_eq!(m["outInfo"]["audio"][0]["language"], "fre");
    assert_eq!(m["outInfo"]["audio"][0]["title"], "Français");
    assert_eq!(m["outInfo"]["subtitles"].as_array().unwrap().len(), 1);
    assert_eq!(
        std::fs::read(&f.src).unwrap(),
        before,
        "the source is untouched"
    );
    assert!(f.e.ffmpeg_pids().is_empty());
}

async fn cover_survives(ext: &str, id: u32, plan: Value) {
    if plan["container"] == "mkv" && !has_mkvpropedit() {
        eprintln!("mkvpropedit not available: skipped");
        return;
    }
    let Some(f) = fixture_with(4, ext, true).await else {
        return;
    };
    assert_eq!(f.info["cover"]["codec"], "mjpeg", "{}", f.info);
    let staged = f.dir.join(format!(".fliks-opt-{id}-1.tmp"));
    let v = run_kind(&f, optimize(&f, plan, &staged)).await;
    assert_eq!(v["state"], "done", "{v}");
    let out = &v["result"]["optimize"]["outInfo"];
    assert_eq!(out["video"].as_array().unwrap().len(), 1, "{out}");
    assert_eq!(out["cover"]["codec"], "mjpeg", "{out}");
    let pictures = std::process::Command::new(fliks_engine::tool_path("FFPROBE_PATH", "ffprobe"))
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name:stream_disposition=attached_pic",
            "-of",
            "csv=p=0",
        ])
        .arg(&staged)
        .output()
        .unwrap();
    let pictures = String::from_utf8_lossy(&pictures.stdout);
    assert_eq!(pictures.matches("mjpeg,1").count(), 1, "{pictures}");
    assert_eq!(pictures.matches("mjpeg").count(), 1, "{pictures}");
}

#[tokio::test]
async fn an_mp4_cover_survives_a_remux() {
    cover_survives("mp4", 20, json!({ "level": "remux" })).await;
}

#[tokio::test]
async fn an_mkv_image_attachment_survives_a_remux() {
    cover_survives("mkv", 21, json!({ "level": "remux" })).await;
}

#[tokio::test]
async fn an_mp4_cover_becomes_a_matroska_attachment() {
    cover_survives("mp4", 22, json!({ "level": "remux", "container": "mkv" })).await;
}

#[tokio::test]
async fn dropping_a_track_leaves_the_others_and_a_taken_staged_name_is_never_replaced() {
    let Some(f) = fixture(8).await else { return };
    let staged = f.dir.join(".fliks-opt-2-1.tmp");
    let plan = json!({ "level": "remux", "streams": [{ "streamIndex": 2, "keep": false }] });
    let v = run_kind(&f, optimize(&f, plan.clone(), &staged)).await;
    assert_eq!(v["state"], "done", "{v}");
    let out = &v["result"]["optimize"]["outInfo"];
    assert_eq!(out["subtitles"].as_array().unwrap().len(), 0, "{out}");
    assert_eq!(out["audio"].as_array().unwrap().len(), 1);
    // The name is now taken: the job fails and leaves that file alone.
    let size = std::fs::metadata(&staged).unwrap().len();
    let v = run_kind(&f, optimize(&f, plan, &staged)).await;
    assert_eq!(v["state"], "failed", "{v}");
    assert_eq!(std::fs::metadata(&staged).unwrap().len(), size);
}

#[tokio::test]
async fn a_failing_run_leaves_no_staged_file() {
    let Some(f) = fixture(8).await else { return };
    let staged = f.dir.join(".fliks-opt-3-1.tmp");
    // A subtitle file that does not exist makes ffmpeg fail after the staged file was created.
    let plan = json!({ "level": "remux", "extraSubtitles": [{ "path": f.dir.join("none.srt") }] });
    let before = dir_names(&f.dir);
    let v = run_kind(&f, optimize(&f, plan, &staged)).await;
    assert_eq!(v["state"], "failed", "{v}");
    assert!(v["error"].as_str().unwrap().contains(": "), "{v}");
    assert_eq!(dir_names(&f.dir), before);
}

#[tokio::test]
async fn an_ocr_srt_is_added_as_a_text_track() {
    let Some(f) = fixture(8).await else { return };
    let staged = f.dir.join(".fliks-opt-4-1.tmp");
    let srt = f.dir.join("ocr.srt");
    std::fs::write(&srt, "1\n00:00:01,000 --> 00:00:02,000\nbonjour\n").unwrap();
    let plan = json!({ "level": "remux", "streams": [{ "streamIndex": 2, "keep": false }],
        "extraSubtitles": [{ "path": srt, "language": "fre", "title": "OCR" }] });
    let v = run_kind(&f, optimize(&f, plan, &staged)).await;
    assert_eq!(v["state"], "done", "{v}");
    let subs = &v["result"]["optimize"]["outInfo"]["subtitles"];
    assert_eq!(subs[0]["language"], "fre", "{subs}");
    assert_eq!(subs[0]["title"], "OCR");
}

#[tokio::test]
async fn the_metadata_level_edits_a_copy_with_mkvpropedit() {
    let Some(f) = fixture(8).await else { return };
    if !ok("mkvpropedit", &["--version"]) {
        eprintln!("mkvpropedit not available: skipped");
        return;
    }
    let staged = f.dir.join(".fliks-opt-5-1.tmp");
    let plan = json!({ "level": "metadata", "streams": [
        { "streamIndex": 1, "keep": true, "language": "spa", "default": true }] });
    let v = run_kind(&f, optimize(&f, plan, &staged)).await;
    assert_eq!(v["state"], "done", "{v}");
    let m = &v["result"]["optimize"];
    assert_eq!(m["level"], "metadata");
    assert_eq!(m["outInfo"]["audio"][0]["language"], "spa");
    assert_eq!(m["outInfo"]["video"][0]["hasStatisticsTags"], true, "{m}");
    assert_eq!(
        f.info["audio"][0]["language"], "eng",
        "the source keeps its tag"
    );
}

#[tokio::test]
async fn a_hevc_reencode_is_verified_and_a_demanding_threshold_keeps_the_video() {
    let Some(f) = fixture(30).await else { return };
    if !encoder(&ffmpeg(), "libx265") {
        eprintln!("libx265 not available: skipped");
        return;
    }
    let staged = f.dir.join(".fliks-opt-6-1.tmp");
    let plan = json!({ "level": "reencode", "codec": "hevc", "software": true, "quality": "small",
        "qualityCheck": true });
    let v = run_kind(&f, optimize(&f, plan, &staged)).await;
    assert_eq!(v["state"], "done", "{v}");
    let m = &v["result"]["optimize"];
    assert_eq!(m["level"], "reencode");
    assert_eq!(m["outInfo"]["video"][0]["codec"], "hevc");
    assert!(
        m["sampledSavingsPct"].is_f64() && m["savingsPct"].is_f64(),
        "{m}"
    );
    assert!(m["ssim"].as_f64().is_some_and(|s| s > 0.9), "{m}");
    let staged = f.dir.join(".fliks-opt-6-2.tmp");
    let plan = json!({ "level": "reencode", "codec": "hevc", "software": true,
        "minSavingsPct": 99.99 });
    let v = run_kind(&f, optimize(&f, plan, &staged)).await;
    assert_eq!(v["state"], "done", "{v}");
    let m = &v["result"]["optimize"];
    assert_eq!(
        (m["level"].as_str(), m["copyReason"].as_str()),
        (Some("remux"), Some("low_savings"))
    );
    assert_eq!(m["outInfo"]["video"][0]["codec"], "h264");
}

#[test]
fn the_same_encode_scores_the_same_ssim_in_mkv_and_mp4() {
    if !encoder(&ffmpeg(), "libx264") {
        eprintln!("libx264 not available: skipped");
        return;
    }
    let dir = temp_dir("optimize-ssim");
    let path = |name: &str| dir.join(name).to_str().unwrap().to_owned();
    let make = |input: &[&str], out: &str| {
        let x264 = ["-c:v", "libx264", "-preset", "ultrafast", out];
        assert!(ok(&ffmpeg(), &[input, &x264].concat()), "{out}");
    };
    let (src, mkv, mp4) = (path("src.mkv"), path("out.mkv"), path("out.mp4"));
    let video = "testsrc2=size=320x180:rate=24000/1001:duration=25";
    make(&["-f", "lavfi", "-i", video], &src);
    make(&["-i", &src], &mkv);
    make(&["-i", &src], &mp4);
    let start = opt::sample_starts(25.0)[0];
    let score = |out: &str| {
        let r = std::process::Command::new(ffmpeg())
            .args(opt::ssim_args(&src, out, start, 5.0, 320, 180))
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&r.stderr);
        let lines: Vec<String> = log.lines().map(str::to_owned).collect();
        opt::parse_ssim(&lines).unwrap_or_else(|| panic!("{log}"))
    };
    let (a, b) = (score(&mkv), score(&mp4));
    assert!(a > 0.9 && (a - b).abs() < 0.001, "mkv {a}, mp4 {b}");
}

#[tokio::test]
async fn a_failing_hardware_run_ends_hardware_without_a_software_run() {
    let Some(f) = fixture_on(30, "mp4", false, HwAccel::Nvenc).await else {
        return;
    };
    let staged = f.dir.join(".fliks-opt-7-1.tmp");
    let plan = json!({ "level": "reencode", "codec": "hevc", "quality": "small" });
    let kind = optimize(&f, plan, &staged);
    let req = serde_json::from_value(
        json!({ "kind": kind, "media": { "mediaFileId": 0, "path": f.src } }),
    )
    .unwrap();
    let mut rx = f.e.rt.events.subscribe();
    let lane = fliks_engine::slots::Lane::new("gpu0");
    let job = fliks_engine::jobs::submit_leased(
        &f.e.rt,
        fliks_engine::jobs::Lease {
            req,
            input_token: None,
            stage: None,
        },
        lane,
        "lease:7:1",
    )
    .unwrap();
    let v = loop {
        let ev = tokio::time::timeout(Duration::from_secs(300), rx.recv())
            .await
            .expect("BgJobDone")
            .unwrap();
        if let EngineEvent::BgJobDone { job_id, .. } = &ev
            && *job_id == job.id
        {
            break serde_json::to_value(&ev).unwrap();
        }
    };
    assert_eq!(v["state"], "failed", "{v}");
    assert!(
        v["error"].as_str().unwrap().starts_with("hardware: "),
        "{v}"
    );
    assert!(!staged.exists(), "no software output was made");
}

#[tokio::test]
async fn an_unsampled_encode_short_of_the_savings_keeps_the_video_before_its_checks() {
    let Some(f) = fixture(15).await else { return };
    if !encoder(&ffmpeg(), "libx265") {
        eprintln!("libx265 not available: skipped");
        return;
    }
    let staged = f.dir.join(".fliks-opt-60-1.tmp");
    let plan = json!({ "level": "reencode", "codec": "hevc", "software": true,
        "minSavingsPct": 99.99 });
    let v = run_kind(&f, optimize(&f, plan, &staged)).await;
    assert_eq!(v["state"], "done", "{v}");
    let m = &v["result"]["optimize"];
    assert!(m["savingsPct"].as_f64().is_some_and(|s| s < 99.99), "{m}");
    assert!(
        m["sampledSavingsPct"].is_null() && m["ssim"].is_null(),
        "{m}"
    );
    assert_eq!(
        (m["level"].as_str(), m["copyReason"].as_str()),
        (Some("remux"), Some("low_savings"))
    );
    assert_eq!(m["outInfo"]["video"][0]["codec"], "h264");
}

#[tokio::test]
async fn verify_passes_a_clean_file_and_refuses_a_corrupt_one() {
    let Some(f) = fixture(8).await else { return };
    let v = run_kind(
        &f,
        json!({ "type": "Verify", "payload": { "info": f.info } }),
    )
    .await;
    assert_eq!(v["state"], "done", "{v}");
    assert!(v["result"]["verify"]["bytes"].as_f64().unwrap() > 0.0);
    std::fs::write(&f.src, vec![0x5au8; 4096]).unwrap();
    let v = run_kind(
        &f,
        json!({ "type": "Verify", "payload": { "info": f.info } }),
    )
    .await;
    assert_eq!(v["state"], "failed", "{v}");
    assert!(v["error"].as_str().unwrap().starts_with("corrupt: "), "{v}");
}

#[tokio::test]
async fn a_plan_the_executor_cannot_run_is_refused_at_submission() {
    let Some(f) = fixture(8).await else { return };
    let post = |plan: Value| {
        let body = json!({ "kind": optimize(&f, plan, &f.dir.join("x.tmp")),
            "media": { "mediaFileId": 1, "path": f.src } });
        f.e.control("POST", "/v1/jobs", Some(body))
    };
    assert_eq!(post(json!({ "level": "reencode" })).await.status, 400);
    let drop_audio =
        json!({ "level": "metadata", "streams": [{ "streamIndex": 1, "keep": false }] });
    assert_eq!(post(drop_audio).await.status, 400);
    let relative = json!({ "level": "remux", "extraSubtitles": [{ "path": "ocr.srt" }] });
    assert_eq!(post(relative).await.status, 400);
}

async fn probe(f: &Fixture) -> Value {
    let body = json!({ "media": { "mediaFileId": 1, "path": f.src } });
    f.e.control("POST", "/v1/probe", Some(body)).await.json()["info"].clone()
}

#[tokio::test]
async fn a_demoted_default_keeps_forced_and_clear_title_empties_the_title() {
    let Some(mut f) = fixture(8).await else {
        return;
    };
    let tagged = f.dir.join("tagged.mkv");
    let tagged_ok = ok(
        &ffmpeg(),
        &[
            "-y",
            "-i",
            f.src.to_str().unwrap(),
            "-map",
            "0",
            "-c",
            "copy",
            "-disposition:s:0",
            "+forced+default",
            "-metadata",
            "title=Movie.2024.1080p.x264-GRP",
            tagged.to_str().unwrap(),
        ],
    );
    assert!(tagged_ok, "ffmpeg tags the fixture");
    std::fs::rename(&tagged, &f.src).unwrap();
    f.info = probe(&f).await;
    assert_eq!(f.info["title"], "Movie.2024.1080p.x264-GRP", "{}", f.info);
    assert_eq!(f.info["subtitles"][0]["forced"], true);
    let staged = f.dir.join(".fliks-opt-7-1.tmp");
    let plan = json!({ "level": "remux", "clearTitle": true, "streams": [
        { "streamIndex": 2, "keep": true, "default": false }] });
    let v = run_kind(&f, optimize(&f, plan, &staged)).await;
    assert_eq!(v["state"], "done", "{v}");
    let out = &v["result"]["optimize"]["outInfo"];
    assert_eq!(out["subtitles"][0]["forced"], true, "{out}");
    let flags = std::process::Command::new(fliks_engine::tool_path("FFPROBE_PATH", "ffprobe"))
        .args(["-v", "error", "-select_streams", "s:0", "-show_entries"])
        .args(["stream_disposition=default,forced", "-of", "csv=p=0"])
        .arg(&staged)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&flags.stdout).trim(), "0,1");
    assert!(out.get("title").is_none(), "{out}");
}

#[tokio::test]
async fn a_missing_staged_directory_is_not_created() {
    let Some(f) = fixture(8).await else { return };
    let gone = f.dir.join("renamed");
    let staged = gone.join(".fliks-opt-8-1.tmp");
    let v = run_kind(&f, optimize(&f, json!({ "level": "remux" }), &staged)).await;
    assert_eq!(v["state"], "failed", "{v}");
    assert!(v["error"].as_str().unwrap().starts_with("access: "), "{v}");
    assert!(!gone.exists(), "no create_dir_all in the library");
}

#[tokio::test]
async fn sdr_ten_bit_is_encoded_and_av1_is_always_ten_bit() {
    let Some(mut f) = fixture(10).await else {
        return;
    };
    let ten = f.dir.join("ten.mkv");
    let made = encoder(&ffmpeg(), "libx265")
        && ok(
            &ffmpeg(),
            &[
                "-y",
                "-i",
                f.src.to_str().unwrap(),
                "-map",
                "0",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p10le",
                "-c:a",
                "copy",
                "-c:s",
                "copy",
                ten.to_str().unwrap(),
            ],
        );
    if !made {
        eprintln!("10-bit x264 or libx265 not available: skipped");
        return;
    }
    std::fs::rename(&ten, &f.src).unwrap();
    f.info = probe(&f).await;
    assert_eq!(f.info["video"][0]["bitDepth"], 10, "{}", f.info);
    let staged = f.dir.join(".fliks-opt-9-1.tmp");
    let plan =
        json!({ "level": "reencode", "codec": "hevc", "software": true, "quality": "small" });
    let v = run_kind(&f, optimize(&f, plan, &staged)).await;
    assert_eq!(v["state"], "done", "{v}");
    let m = &v["result"]["optimize"];
    assert_eq!(
        m["level"], "reencode",
        "10-bit SDR is no longer copied: {m}"
    );
    assert_eq!(m["outInfo"]["video"][0]["codec"], "hevc");
    assert_eq!(
        m["outInfo"]["video"][0]["pixelFormat"], "yuv420p10le",
        "{m}"
    );
    if encoder(&ffmpeg(), "libsvtav1") {
        let staged = f.dir.join(".fliks-opt-9-2.tmp");
        let plan = json!({ "level": "reencode", "codec": "av1", "software": true });
        let v = run_kind(&f, optimize(&f, plan, &staged)).await;
        assert_eq!(v["state"], "done", "{v}");
        let out = &v["result"]["optimize"]["outInfo"]["video"][0];
        assert_eq!(
            (out["codec"].as_str(), out["pixelFormat"].as_str()),
            (Some("av1"), Some("yuv420p10le"))
        );
    }
}

#[tokio::test]
async fn a_source_without_default_tracks_verifies_and_stays_without() {
    let Some(mut f) = fixture(8).await else {
        return;
    };
    let plain = f.dir.join("plain.mkv");
    let made = ok(
        &ffmpeg(),
        &[
            "-y",
            "-i",
            f.src.to_str().unwrap(),
            "-map",
            "0:v",
            "-map",
            "0:a",
            "-map",
            "0:a",
            "-map",
            "0:s",
            "-map",
            "0:s",
            "-c",
            "copy",
            "-disposition:a",
            "0",
            "-disposition:s",
            "0",
            plain.to_str().unwrap(),
        ],
    );
    assert!(made, "ffmpeg writes the fixture");
    std::fs::rename(&plain, &f.src).unwrap();
    f.info = probe(&f).await;
    assert_eq!(
        f.info["subtitles"].as_array().unwrap().len(),
        2,
        "{}",
        f.info
    );
    let staged = f.dir.join(".fliks-opt-7-1.tmp");
    let v = run_kind(&f, optimize(&f, json!({ "level": "remux" }), &staged)).await;
    assert_eq!(v["state"], "done", "{v}");
    let out = &v["result"]["optimize"]["outInfo"];
    for kind in ["audio", "subtitles"] {
        assert!(
            out[kind]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t["isDefault"] != true),
            "{kind}: {out}"
        );
    }
}

/// HDR10+ and Dolby Vision sources made here: no such sample can be committed.
mod dynamic {
    use super::*;
    use dolby_vision::rpu::{
        ConversionMode, dovi_rpu::DoviRpu, extension_metadata::blocks::*, generate::GenerateConfig,
    };
    use fliks_engine_core::mp4::{
        Dovi, DynamicHdr, FrameHdr, PIPE_TIMESCALE, PipeTrack, inject_fragment, read_samples,
    };

    const FRAMES: usize = 96;

    /// An ST 2094-40 message whose peak is the frame's number.
    fn hdr10_plus(frame: usize) -> Vec<u8> {
        let mut bits = String::new();
        let mut put = |v: usize, n: usize| bits.push_str(&format!("{v:0n$b}"));
        for b in [0xb5, 0x00, 0x3c, 0x00, 0x01, 0x04, 0x01] {
            put(b, 8);
        }
        // One window, a 400-nit target, the peaks and the average, one percentile, no curve.
        for (v, n) in [(1, 2), (400, 27), (0, 1), (frame + 1, 17), (2, 17), (3, 17)] {
            put(v, n);
        }
        for (v, n) in [(100, 17), (1, 4), (50, 7), (200, 17), (0, 10), (0, 3)] {
            put(v, n);
        }
        while !bits.len().is_multiple_of(8) {
            bits.push('0');
        }
        let byte = |i: usize| u8::from_str_radix(&bits[i..i + 8], 2).unwrap();
        (0..bits.len()).step_by(8).map(byte).collect()
    }

    /// An RPU NAL whose L1 average is the frame's number.
    fn rpu(frame: usize, profile: u32) -> Vec<u8> {
        let mut rpu = DoviRpu::profile81_config(&GenerateConfig::default()).unwrap();
        let l1 = ExtMetadataBlockLevel1::new(0, 3000, 1000 + frame as u16);
        let dm = rpu.vdr_dm_data.as_mut().unwrap();
        dm.replace_metadata_block(ExtMetadataBlock::Level1(l1))
            .unwrap();
        if profile == 7 {
            rpu.convert_with_mode(ConversionMode::ToMel).unwrap();
        }
        rpu.write_hevc_unspec62_nalu().unwrap()
    }

    fn top_boxes(b: &[u8]) -> Vec<&[u8]> {
        let (mut at, mut out) = (0, vec![]);
        while at < b.len() {
            let n = u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as usize;
            out.push(&b[at..at + n]);
            at += n;
        }
        out
    }

    fn fragmented(out: &Path, args: &[&str]) -> bool {
        let timescale = PIPE_TIMESCALE.to_string();
        let mut a = vec!["-y"];
        a.extend(args);
        a.extend(["-an", "-sn", "-map_chapters", "-1", "-f", "mp4"]);
        a.extend([
            "-video_track_timescale",
            &timescale,
            "-frag_duration",
            "1000000",
        ]);
        a.extend(["-movflags", "+delay_moov+default_base_moof+frag_discont"]);
        a.push(out.to_str().unwrap());
        ok(&ffmpeg(), &a)
    }

    /// The metadata of every frame of `file`, in display order.
    fn metadata(dir: &Path, file: &Path, hdr: &DynamicHdr) -> Vec<FrameHdr> {
        let tmp = dir.join("read.mp4");
        let file = file.to_str().unwrap();
        assert!(fragmented(
            &tmp,
            &["-i", file, "-map", "0:v:0", "-c:v", "copy"]
        ));
        let bytes = std::fs::read(&tmp).unwrap();
        let b = top_boxes(&bytes);
        let moov = b.iter().find(|b| &b[4..8] == b"moov").unwrap();
        let track = PipeTrack::parse(moov).unwrap();
        let mut all = vec![];
        for w in b.windows(2).filter(|w| &w[0][4..8] == b"moof") {
            all.extend(read_samples(&track, w[0], &w[1][8..], hdr).unwrap().0);
        }
        all.sort_by_key(|(pts, _)| *pts);
        all.into_iter().map(|(_, f)| f).collect()
    }

    /// A 4 s HDR10 HEVC file with B-frames in Matroska (its times rounded to the ms), one audio track,
    /// and metadata of its own on every frame but `bare`.
    async fn source(dv: Option<u32>, plus: bool, bare: Option<usize>) -> Option<Fixture> {
        source_on(&ffmpeg(), dv, plus, bare).await
    }

    /// `source` on an engine whose ffmpeg is `bin`; the media is made with the real one.
    async fn source_on(
        bin: &str,
        dv: Option<u32>,
        plus: bool,
        bare: Option<usize>,
    ) -> Option<Fixture> {
        let ffprobe = fliks_engine::tool_path("FFPROBE_PATH", "ffprobe");
        if !ok(&ffmpeg(), &["-version"]) || !encoder(&ffmpeg(), "libx265") {
            eprintln!("ffmpeg with libx265 not available: skipped");
            return None;
        }
        let pause = if cfg!(unix) { "signal" } else { "stdin" };
        let host = host(HwAccel::None, "/dev/dri/renderD128", pause);
        let e = engine_with_tools(host, bin, &ffprobe, "fpcalc", json!({})).await;
        let dir = temp_dir("dynamic-hdr");
        let (plain, tagged, src) = (dir.join("a.mp4"), dir.join("b.mp4"), dir.join("movie.mkv"));
        let params = "log-level=error:keyint=24:bframes=3:hdr10=1:colorprim=bt2020:transfer=smpte2084:\
                      colormatrix=bt2020nc:range=limited:max-cll=1000,400:master-display=\
                      G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1)";
        let frames = FRAMES.to_string();
        assert!(fragmented(
            &plain,
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=24000/1001",
                "-frames:v",
                &frames,
                "-pix_fmt",
                "yuv420p10le",
                "-c:v",
                "libx265",
                "-preset",
                "ultrafast",
                "-crf",
                "8",
                "-x265-params",
                params,
            ],
        ));
        let dovi = dv.map(|_| Dovi {
            level: 1,
            compat: 1,
            to_81: false,
        });
        let hdr = DynamicHdr {
            dovi,
            hdr10_plus: plus,
        };
        let bytes = std::fs::read(&plain).unwrap();
        let (mut out, mut moof, mut track) = (vec![], vec![], None);
        for b in top_boxes(&bytes) {
            match &b[4..8] {
                b"ftyp" => out.extend_from_slice(b),
                b"moov" => {
                    track = Some(PipeTrack::parse(b).unwrap());
                    let mut init = hdr.init(b).unwrap();
                    if dv == Some(7) {
                        // Profile 7, its enhancement layer present, compatibility 6.
                        let at = init.windows(4).position(|w| w == b"dvvC").unwrap();
                        init[at..at + 4].copy_from_slice(b"dvcC");
                        init[at + 6..at + 9].copy_from_slice(&[7 << 1, (1 << 3) | 7, 6 << 4]);
                    }
                    out.extend(init);
                }
                b"moof" => moof = b.to_vec(),
                b"mdat" => {
                    let f = inject_fragment(track.as_ref().unwrap(), &moof, &b[8..], |pts| {
                        let n = (pts as f64 / f64::from(PIPE_TIMESCALE) * 24000.0 / 1001.0).round();
                        let n = n as usize;
                        let on = bare != Some(n);
                        Ok(FrameHdr {
                            rpu: dv.filter(|_| on).map(|p| rpu(n, p)),
                            hdr10_plus: (plus && on).then(|| hdr10_plus(n)),
                        })
                    })
                    .unwrap();
                    out.extend([f.moof, f.mdat_header].concat());
                    out.extend(f.samples.concat());
                }
                _ => {}
            }
        }
        std::fs::write(&tagged, out).unwrap();
        let args = [
            "-y",
            "-i",
            tagged.to_str().unwrap(),
            "-f",
            "lavfi",
            "-i",
            "sine=duration=4",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-metadata:s:a:0",
            "language=eng",
            "-strict",
            "unofficial",
            src.to_str().unwrap(),
        ];
        assert!(ok(&ffmpeg(), &args));
        let body = json!({ "media": { "mediaFileId": 1, "path": src } });
        let info = e.control("POST", "/v1/probe", Some(body)).await.json()["info"].clone();
        let v = &info["video"][0];
        assert_eq!(v["dvProfile"].as_u64(), dv.map(u64::from), "{v}");
        assert_eq!(
            v["hdr10Plus"].as_bool(),
            Some(plus && bare != Some(0)),
            "{v}"
        );
        Some(Fixture { e, dir, src, info })
    }

    fn plan(container: &str) -> Value {
        json!({ "level": "reencode", "codec": "hevc", "software": true, "quality": "small",
            "skipHdr10plusDv": false, "container": container, "hvc1Tag": container == "mp4" })
    }

    /// Every frame of the output carries what the same frame of the source did.
    async fn carried(dv: Option<u32>, plus: bool, container: &str) {
        if container == "mkv" && !has_mkvpropedit() {
            eprintln!("mkvpropedit not available: skipped");
            return;
        }
        let Some(f) = source(dv, plus, None).await else {
            return;
        };
        let staged = f.dir.join(".fliks-opt-70-1.tmp");
        let v = run_kind(&f, optimize(&f, plan(container), &staged)).await;
        assert_eq!(v["state"], "done", "{v}");
        let m = &v["result"]["optimize"];
        assert_eq!(m["level"], "reencode", "{m}");
        let out = &m["outInfo"]["video"][0];
        assert_eq!(out["dvProfile"].as_u64(), dv.map(|_| 8), "{out}");
        assert_eq!(out["dvBlSignalCompatId"].as_u64(), dv.map(|_| 1), "{out}");
        assert_eq!(out["hdr10Plus"], plus, "{out}");
        assert_eq!(m["outInfo"]["audio"].as_array().unwrap().len(), 1);
        let hdr = |to_81| DynamicHdr {
            dovi: dv.map(|_| Dovi {
                level: 1,
                compat: 1,
                to_81,
            }),
            hdr10_plus: plus,
        };
        let want = metadata(&f.dir, &f.src, &hdr(dv == Some(7)));
        assert_eq!(want.len(), FRAMES);
        assert!(
            want.windows(2).all(|w| w[0] != w[1]),
            "each frame has its own"
        );
        assert!(
            metadata(&f.dir, &staged, &hdr(false)) == want,
            "frames differ"
        );
    }

    #[tokio::test]
    async fn dolby_vision_8_and_hdr10_plus_survive_a_reencode_to_mkv() {
        carried(Some(8), true, "mkv").await;
    }

    #[tokio::test]
    async fn dolby_vision_8_and_hdr10_plus_survive_a_reencode_to_mp4() {
        carried(Some(8), true, "mp4").await;
    }

    #[tokio::test]
    async fn dolby_vision_7_becomes_8_1() {
        carried(Some(7), false, "mp4").await;
    }

    #[tokio::test]
    async fn hdr10_plus_alone_survives_a_reencode() {
        carried(None, true, "mp4").await;
    }

    #[tokio::test]
    async fn a_frame_without_metadata_keeps_the_video() {
        let Some(f) = source(Some(8), false, Some(40)).await else {
            return;
        };
        let staged = f.dir.join(".fliks-opt-71-1.tmp");
        let v = run_kind(&f, optimize(&f, plan("mp4"), &staged)).await;
        assert_eq!(v["state"], "done", "{v}");
        let m = &v["result"]["optimize"];
        assert_eq!(
            (&m["level"], &m["copyReason"]),
            (&json!("remux"), &json!("unsupported_source"))
        );
    }

    /// An ffmpeg whose muxer never ends once it has read its pipe; `encoder` runs before the
    /// HEVC encoder does.
    #[cfg(unix)]
    async fn stuck_mux(encoder: &str, bare: Option<usize>) -> Option<Value> {
        use std::os::unix::fs::PermissionsExt;
        let tools = temp_dir("stuck-mux");
        let script = tools.join("ffmpeg");
        let real = ffmpeg();
        let text = format!(
            "#!/bin/sh\ncase \"$*\" in\n*pipe:0*) {real} \"$@\"; exec sleep 600;;\n\
             *libx265*pipe:1) {encoder};;\nesac\nexec {real} \"$@\"\n"
        );
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let f = source_on(script.to_str().unwrap(), Some(8), false, bare).await?;
        let staged = f.dir.join(".fliks-opt-72-1.tmp");
        let job = run_kind(&f, optimize(&f, plan("mp4"), &staged));
        let done = tokio::time::timeout(Duration::from_secs(60), job).await;
        Some(done.expect("the job waited for the mux"))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_frame_without_metadata_does_not_wait_for_the_mux() {
        let Some(v) = stuck_mux(":", Some(40)).await else {
            return;
        };
        assert_eq!(v["state"], "done", "{v}");
        assert_eq!(v["result"]["optimize"]["level"], "remux", "{v}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dead_encoder_does_not_wait_for_the_mux() {
        let Some(v) = stuck_mux("exit 1", None).await else {
            return;
        };
        assert_eq!(v["state"], "failed", "{v}");
        // The watchdog would end it too, much later.
        assert!(!v["error"].as_str().unwrap().contains("stalled"), "{v}");
    }
}

/// Serves `file` at `/m` to the bearer `tk` only, whole or by range, as the host's data plane does.
async fn source_server(file: PathBuf) -> String {
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::IntoResponse;
    let bytes = std::sync::Arc::new(std::fs::read(file).unwrap());
    let get = move |h: HeaderMap| async move {
        let text = |k: header::HeaderName| h.get(k).and_then(|v| v.to_str().ok());
        if text(header::AUTHORIZATION) != Some("Bearer tk") {
            return StatusCode::FORBIDDEN.into_response();
        }
        let from = text(header::RANGE)
            .and_then(|r| r.strip_prefix("bytes=")?.split('-').next()?.parse().ok())
            .unwrap_or(0usize)
            .min(bytes.len() - 1);
        let range = format!("bytes {from}-{}/{}", bytes.len() - 1, bytes.len());
        (
            StatusCode::PARTIAL_CONTENT,
            [
                (header::CONTENT_RANGE, range),
                (header::ACCEPT_RANGES, "bytes".into()),
            ],
            bytes[from..].to_vec(),
        )
            .into_response()
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/m", l.local_addr().unwrap());
    let app = axum::Router::new().route("/m", axum::routing::get(get));
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    url
}

/// The `BgJobDone` of a job leased over `url`, a sprite staged in `stage`.
async fn leased(f: &Fixture, kind: Value, url: &str, token: &str, stage: Option<&Path>) -> Value {
    let body = json!({ "kind": kind, "media": { "mediaFileId": 0, "path": url } });
    let mut rx = f.e.rt.events.subscribe();
    let job = fliks_engine::jobs::submit_leased(
        &f.e.rt,
        fliks_engine::jobs::Lease {
            req: serde_json::from_value(body).unwrap(),
            input_token: Some(token.into()),
            stage: stage.map(Path::to_path_buf),
        },
        fliks_engine::slots::Lane::cpu(),
        "lease:9:1",
    )
    .unwrap();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(120), rx.recv())
            .await
            .expect("BgJobDone")
            .unwrap();
        if let EngineEvent::BgJobDone { job_id, .. } = &ev
            && *job_id == job.id
        {
            return serde_json::to_value(&ev).unwrap();
        }
    }
}

#[tokio::test]
async fn an_analysis_over_http_makes_what_a_local_one_does() {
    let Some(f) = fixture_with(60, "mp4", false).await else {
        return;
    };
    let url = source_server(f.src.clone()).await;
    let sprite = json!({ "type": "Sprite", "info": f.info });
    let local = run_kind(&f, sprite.clone()).await;
    let stage = f.dir.join("stage");
    let v = leased(&f, sprite.clone(), &url, "tk", Some(&stage)).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["result"], local["result"]);
    let ours = f.e.root.join("sprites/v1/1/sprite.jpg");
    let sheet = stage.join("sprite.jpg");
    assert_eq!(std::fs::read(&sheet).unwrap(), std::fs::read(ours).unwrap());
    assert!(!f.e.root.join("sprites/v1/0").exists(), "staged only");

    let head = json!({ "type": "Fingerprint", "window": { "type": "head" } });
    if ok("fpcalc", &["-version"]) {
        let local = run_kind(&f, head.clone()).await;
        let v = leased(&f, head.clone(), &url, "tk", None).await;
        assert_eq!(v["state"], "done", "{v}");
        let hashes = |v: &Value| -> Vec<i64> {
            serde_json::from_value(v["result"]["fingerprint"]["hashes"].clone()).unwrap()
        };
        let (a, b) = (hashes(&local), hashes(&v));
        assert_eq!(a.len(), b.len());
        let bits: u32 = a
            .iter()
            .zip(&b)
            .map(|(a, b)| ((a ^ b) as u32).count_ones())
            .sum();
        assert!(
            (bits as usize) < a.len(),
            "{bits} bits over {} hashes",
            a.len()
        );
    }

    for (kind, stage) in [(sprite, Some(f.dir.join("denied"))), (head, None)] {
        let v = leased(&f, kind, &url, "other", stage.as_deref()).await;
        assert_eq!(v["state"], "failed", "{v}");
    }

    // Another engine's sheet is served once imported, and only if it is the one described.
    let put = |sprite: Value| {
        let body = json!({ "path": sheet, "sprite": sprite });
        f.e.control("PUT", "/v1/sprites/5", Some(body))
    };
    let meta = v_sprite(&local);
    let mut wrong = meta.clone();
    wrong["count"] = json!(300);
    assert_eq!(put(wrong).await.status, 400);
    assert_eq!(f.e.control("GET", "/v1/sprites/5", None).await.status, 404);
    assert_eq!(put(meta.clone()).await.status, 204);
    let r = f.e.control("GET", "/v1/sprites/5", None).await;
    assert_eq!((r.status, r.json()), (200, meta));
    let left = std::fs::read_dir(f.e.root.join("sprites/v1/5"))
        .unwrap()
        .count();
    assert_eq!(left, 2, "no temporary file left");
}

fn v_sprite(done: &Value) -> Value {
    done["result"]["sprite"].clone()
}
