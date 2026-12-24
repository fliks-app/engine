//! From a probed file to the ffmpeg command: which source reaches which GPU decoder.

use fliks_engine_core::api::{Decision, HostCaps, HwAccel, OpenSessionRequest, Platform};
use fliks_engine_core::hw::Device;
use fliks_engine_core::{args, decide, session};
use serde_json::json;

/// The argv converting an H.264 file, with `video` merged into its probed stream.
fn argv(
    hw: HwAccel,
    platform: Platform,
    disabled: &[&str],
    probes: &[&str],
    video: serde_json::Value,
) -> Vec<String> {
    let mut stream = json!({ "codec": "h264", "streamIndex": 0, "width": 1920, "height": 1080,
                             "frameRate": "24/1", "bitDepth": 8, "pixelFormat": "yuv420p" });
    stream
        .as_object_mut()
        .unwrap()
        .extend(video.as_object().unwrap().clone());
    let req: OpenSessionRequest = serde_json::from_value(json!({
        "client": {},
        "tags": {},
        "decide": {
            "media": { "mediaFileId": 1, "path": "/m/a.mkv", "ext": ".mkv", "contentType": "video/x-matroska" },
            "selection": { "tokenParam": "" },
            "device": { "directPlayProfiles": [] },
            "info": {
                "schemaVersion": 1,
                "durationSeconds": 60,
                "subtitles": [],
                "audio": [],
                "video": [stream]
            }
        }
    }))
    .unwrap();
    let caps = HostCaps {
        hw_accel: hw,
        platform,
        disabled_decoders: disabled.iter().map(|d| d.to_string()).collect(),
        probes: probes.iter().map(|p| p.to_string()).collect(),
        ..HostCaps::default()
    };
    let streaming = Default::default();
    let decision: Decision = decide::decide(&req.decide, &caps, &streaming);
    let plan = session::plan(&req, &decision, &streaming, &caps);
    let run = session::vod_args(&session::RunInput {
        req: &req,
        decision: &decision,
        streaming: &streaming,
        plan: &plan,
        input_path: "/m/a.mkv",
        output_dir: "/out",
        quality: "1080p",
        start_segment: 0,
        hw,
        early: false,
        encode_threads: 4,
    });
    let dev = Device {
        platform,
        render_node: None,
        opencl_device: None,
        cuda_index: None,
    };
    args::vod(&run, &caps, &dev).unwrap()
}

fn after<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    let at = argv.iter().position(|a| a == flag)?;
    Some(&argv[at + 1])
}

/// The `-hwaccel` of the run converting an H.264 file, `None` when it decodes on the CPU.
fn hwaccel(
    hw: HwAccel,
    platform: Platform,
    disabled: &[&str],
    pixel_format: &str,
    bit_depth: u32,
) -> Option<String> {
    let video = json!({ "pixelFormat": pixel_format, "bitDepth": bit_depth });
    let argv = argv(hw, platform, disabled, &[], video);
    after(&argv, "-hwaccel").map(String::from)
}

#[test]
fn h264_the_card_cannot_read_is_decoded_on_the_cpu() {
    use HwAccel::{Amf, Nvenc, Qsv, Vaapi, Videotoolbox};
    use Platform::{Darwin, Linux, Win32};
    for (hw, platform) in [
        (Qsv, Linux),
        (Qsv, Win32),
        (Vaapi, Linux),
        (Nvenc, Linux),
        (Amf, Win32),
        (Videotoolbox, Darwin),
    ] {
        // What the boot probe reports for a card that reads 8-bit 4:2:0 only.
        let limited: Vec<String> = [
            "h264_qsv_decode",
            "h264_qsv_d3d11_decode",
            "h264_vaapi_decode",
            "h264_cuda_decode",
            "h264_d3d11va_decode",
            "h264_d3d11va_native_decode",
            "h264_videotoolbox_decode",
        ]
        .iter()
        .flat_map(|id| [format!("{id}_10bit"), format!("{id}_422")])
        .collect();
        let limited: Vec<&str> = limited.iter().map(String::as_str).collect();
        let run = |fmt, depth| hwaccel(hw, platform, &limited, fmt, depth);
        for (fmt, depth) in [("yuv420p10le", 10), ("yuv422p", 8), ("yuv444p", 8)] {
            assert_eq!(run(fmt, depth), None, "{fmt} on {hw:?} {platform:?}");
        }
    }
    assert!(hwaccel(Qsv, Linux, &[], "yuv420p", 8).is_some());
}

#[test]
fn h264_422_stays_on_the_card_that_passed_its_probe() {
    use HwAccel::{Nvenc, Qsv};
    let cuda = Some("cuda".to_string());
    assert_eq!(hwaccel(Nvenc, Platform::Linux, &[], "yuv422p", 8), cuda);
    let old = ["h264_cuda_decode_422"];
    assert_eq!(hwaccel(Nvenc, Platform::Linux, &old, "yuv422p", 8), None);
    assert_eq!(hwaccel(Nvenc, Platform::Linux, &[], "yuv444p", 8), None);
    // An Intel card beside an NVIDIA one: its run never borrows the other card's decoder.
    let intel = ["h264_qsv_decode_422", "h264_vaapi_decode_422"];
    assert_eq!(hwaccel(Qsv, Platform::Linux, &intel, "yuv422p", 8), None);
}

#[test]
fn a_turned_file_stays_on_a_card_that_proved_the_turn() {
    use HwAccel::{Nvenc, Qsv, Vaapi};
    use Platform::{Linux, Win32};
    let all = ["turn", "turn10bit", "mirror", "mirror10bit"];
    let run = |hw, platform, probes: &[&str], video| {
        let argv = argv(hw, platform, &[], probes, video);
        let vf = after(&argv, "-vf").unwrap_or_default();
        let turn = vf.split(',').next().filter(|f| f.starts_with("transpose"));
        (
            after(&argv, "-hwaccel").map(String::from),
            turn.map(String::from),
        )
    };
    let turned = |video: serde_json::Value| {
        let mut v = json!({ "rotation": -90, "mirrored": false });
        v.as_object_mut()
            .unwrap()
            .extend(video.as_object().unwrap().clone());
        v
    };
    let plain = || turned(json!({}));
    for (hw, accel, filter) in [
        (Vaapi, "vaapi", "transpose_vaapi=dir=clock"),
        (Qsv, "vaapi", "transpose_vaapi=dir=clock"),
        (Nvenc, "cuda", "transpose_cuda=dir=clock"),
    ] {
        let want = (Some(accel.to_string()), Some(filter.to_string()));
        assert_eq!(run(hw, Linux, &all, plain()), want, "{hw:?}");
    }
    let no_qsv = ["h264_qsv_decode"];
    let fallback = argv(Qsv, Linux, &no_qsv, &all, plain());
    let vf = after(&fallback, "-vf").unwrap_or_default();
    assert!(vf.starts_with("transpose_vaapi=dir=clock,"), "{vf}");
    let flipped = run(
        Vaapi,
        Linux,
        &all,
        json!({ "rotation": 0, "mirrored": true }),
    );
    assert_eq!(flipped.1.as_deref(), Some("transpose_vaapi=dir=vflip"));
    let software = (None, None);
    let rotations = ["turn", "turn10bit"];
    for (why, got) in [
        ("unproven", run(Vaapi, Linux, &[], plain())),
        (
            "no mirror",
            run(
                Vaapi,
                Linux,
                &rotations,
                json!({ "rotation": -180, "mirrored": true }),
            ),
        ),
        (
            "ten bits unproven",
            run(
                Vaapi,
                Linux,
                &["turn"],
                turned(json!({ "bitDepth": 10, "pixelFormat": "yuv420p10le" })),
            ),
        ),
        (
            "4:2:2",
            run(
                Vaapi,
                Linux,
                &all,
                turned(json!({ "pixelFormat": "yuv422p" })),
            ),
        ),
        (
            "interlaced",
            run(Vaapi, Linux, &all, turned(json!({ "fieldOrder": "tt" }))),
        ),
        ("Windows QSV", run(Qsv, Win32, &all, plain())),
        (
            "handedness unknown",
            run(Vaapi, Linux, &all, json!({ "rotation": -90 })),
        ),
        (
            "skewed",
            run(
                Vaapi,
                Linux,
                &all,
                json!({ "rotation": 45, "mirrored": false }),
            ),
        ),
    ] {
        assert_eq!(got, software, "{why}");
    }
}
