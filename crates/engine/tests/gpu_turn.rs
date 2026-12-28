//! The card's turn, run with the session's own ffmpeg arguments: its picture against the same
//! chain on the file already upright, and against the software path.
//! Needs an Intel or AMD card: `FLIKS_TEST_RENDER_NODE=/dev/dri/renderD129 ... -- --ignored`.
use fliks_engine::hw::ProcRunner;
use fliks_engine_core::api::{HostCaps, HwAccel, Platform};
use fliks_engine_core::args::{self, VodArgs};
use fliks_engine_core::hw::{Device, Turn, detect_only};
use fliks_engine_core::probe::args as probe_args;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

fn tool(var: &str, name: &str) -> String {
    fliks_engine::tool_path(var, name)
}

fn run(program: &str, args: &[String]) -> (String, String) {
    let out = Command::new(program).args(args).output().expect(program);
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    assert!(
        out.status.success(),
        "{program} {}\n{}",
        args.join(" "),
        text(&out.stderr)
    );
    (text(&out.stdout), text(&out.stderr))
}

fn ffmpeg(args: &str) {
    let mut a = vec!["-v".into(), "error".into(), "-y".into()];
    a.extend(args.split_whitespace().map(String::from));
    run(&tool("FFMPEG_PATH", "ffmpeg"), &a);
}

/// Worst frame's PSNR of `a` against `b`; sizes must match.
fn psnr(a: &Path, b: &Path) -> f64 {
    let args = format!(
        "-hide_banner -i {} -i {} -lavfi [0:v]format=yuv420p[a];[1:v]format=yuv420p[b];[a][b]psnr -f null -",
        a.display(),
        b.display()
    );
    let args: Vec<String> = args.split_whitespace().map(String::from).collect();
    let (_, err) = run(&tool("FFMPEG_PATH", "ffmpeg"), &args);
    let min = err.split("min:").nth(1).expect("a PSNR line");
    min.split_whitespace().next().unwrap().parse().unwrap()
}

/// A PGS track: a white box near the top left of a `w` x `h` plane, from the first frame.
fn sup(w: u16, h: u16) -> Vec<u8> {
    let (bw, bh) = (w / 3, h / 10);
    let be = |v: u16| v.to_be_bytes();
    let segment = |kind: u8, data: Vec<u8>| {
        let mut s = b"PG\0\0\0\0\0\0\0\0".to_vec();
        s.push(kind);
        s.extend(be(data.len() as u16));
        s.extend(data);
        s
    };
    let pcs = [
        &be(w)[..],
        &be(h),
        &[0x10, 0, 0, 0x80, 0, 0, 1, 0, 0, 0, 0],
        &be(w / 8),
        &be(h / 8),
    ]
    .concat();
    let wds = [&[1, 0][..], &be(w / 8), &be(h / 8), &be(bw), &be(bh)].concat();
    let pds = vec![0, 0, 1, 235, 128, 128, 255];
    let mut rle = vec![];
    for _ in 0..bh {
        rle.extend([0, 0xc0 | (bw >> 8) as u8, bw as u8, 1, 0, 0]);
    }
    let len = (rle.len() as u32 + 4).to_be_bytes();
    let ods = [&[0, 0, 0, 0xc0][..], &len[1..], &be(bw), &be(bh), &rle].concat();
    [
        segment(0x16, pcs),
        segment(0x17, wds),
        segment(0x14, pds),
        segment(0x15, ods),
        segment(0x80, vec![]),
    ]
    .concat()
}

struct Clip {
    /// Stored unturned, turned by its metadata.
    turned: PathBuf,
    /// The same picture with the turn applied, nearly losslessly.
    upright: PathBuf,
    turn: Turn,
}

fn clip(dir: &Path, name: &str, ten: bool, display: &str) -> Clip {
    let (stored, turned, upright) = (
        dir.join(format!("{name}-stored.mp4")),
        dir.join(format!("{name}-turned.mp4")),
        dir.join(format!("{name}-upright.mp4")),
    );
    let (codec, lossless): (String, String) = if ten {
        // ffmpeg takes an output's colour tags from the frames, not from `-color_trc`.
        let tags = "-vf setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc";
        (
            format!("-c:v libx265 -pix_fmt yuv420p10le {tags}"),
            "-c:v libx265 -pix_fmt yuv420p10le -x265-params qp=1".into(),
        )
    } else {
        (
            "-c:v libx264 -pix_fmt yuv420p".into(),
            "-c:v libx264 -pix_fmt yuv420p -qp 1".into(),
        )
    };
    ffmpeg(&format!(
        "-f lavfi -i testsrc2=size=1280x720:rate=24:duration=1 {codec} {}",
        stored.display()
    ));
    ffmpeg(&format!(
        "{display} -i {} -c copy {}",
        stored.display(),
        turned.display()
    ));
    ffmpeg(&format!(
        "-i {} {lossless} {}",
        turned.display(),
        upright.display()
    ));
    let args = probe_args::rotation(&turned.to_string_lossy(), 0);
    let (json, _) = run(&tool("FFPROBE_PATH", "ffprobe"), &args);
    let (degrees, mirrored) = probe_args::parse_rotation(&json);
    let turn = Turn::of(degrees, mirrored).expect("a turned clip");
    Clip {
        turned,
        upright,
        turn,
    }
}

/// The video `args::encode` makes of `input` on `hw`, with `extra` merged into the request.
#[allow(clippy::too_many_arguments)]
fn convert(
    hw: &str,
    caps: &HostCaps,
    dev: &Device,
    input: &Path,
    turn: Option<Turn>,
    ten: bool,
    extra: &Value,
    out: &Path,
) {
    let mut request = json!({
        "inputPath": input, "outputDir": "/unused", "hwAccel": hw,
        "profile": { "name": "p", "maxWidth": 480, "maxHeight": 854,
                     "videoBitrate": "8M", "audioBitrate": "192k" },
        "videoVariant": { "codec": "h264", "bitDepth": 8, "hdr": null },
        "sourceVideoCodec": if ten { "hevc" } else { "h264" },
        "sourcePixelFormat": if ten { "yuv420p10le" } else { "yuv420p" },
        "sourceBitDepth": if ten { 10 } else { 8 },
        "sourceFps": 24,
        "tonemap": ten, "trustedStreamInfo": true, "audioStreams": [], "audioTrackPlans": []
    });
    let map = request.as_object_mut().unwrap();
    map.extend(extra.as_object().unwrap().clone());
    let mut request: VodArgs = serde_json::from_value(request).unwrap();
    // The software run is asked as a session asks it: turned, with no card to turn it.
    request.turned = input.to_string_lossy().ends_with("-turned.mp4");
    request.turn = turn;
    let encoded = args::encode(&request, caps, dev).unwrap();
    let vf = encoded.args.join(" ");
    if let Some(t) = turn {
        assert!(
            vf.contains("-hwaccel ") && vf.contains("transpose_vaapi="),
            "{t:?} {vf}"
        );
    }
    eprintln!("{}: {vf}", out.display());
    let mut a = encoded.args;
    a.extend(["-map".into(), encoded.video_map, "-an".into()]);
    a.extend(["-frames:v".into(), "3".into(), "-y".into()]);
    a.push(out.to_string_lossy().into_owned());
    run(&tool("FFMPEG_PATH", "ffmpeg"), &a);
}

#[tokio::test]
#[ignore = "needs a VAAPI device"]
async fn the_card_turns_the_picture_as_software_does() {
    let node =
        std::env::var("FLIKS_TEST_RENDER_NODE").unwrap_or_else(|_| "/dev/dri/renderD128".into());
    let dir = std::env::temp_dir().join(format!("fliks-turn-{}", fliks_engine::random_hex(4)));
    std::fs::create_dir_all(&dir).unwrap();
    let dev = Device {
        platform: Platform::Linux,
        render_node: Some(node),
        opencl_device: None,
        cuda_index: None,
    };
    let runner = ProcRunner {
        ffmpeg: tool("FFMPEG_PATH", "ffmpeg"),
    };
    let srt = dir.join("s.srt");
    std::fs::write(&srt, "1\n00:00:00,000 --> 00:00:05,000\nHELLO TOP\n").unwrap();
    let pgs = dir.join("s.sup");
    std::fs::write(&pgs, sup(720, 1280)).unwrap();
    let hdr10 = json!({ "videoVariant": { "codec": "hevc", "bitDepth": 10, "hdr": "HDR10" },
                        "tonemap": false });
    let crop = json!({ "crop": { "width": 720, "height": 960, "x": 0, "y": 200 } });
    let text = json!({ "burnIn": { "type": "text",
                       "filter": format!("subtitles=filename={}", srt.display()) } });
    let image = json!({ "burnIn": { "type": "image", "path": pgs } });
    let none = json!({});
    let cases: [(&str, bool, &str, &Value); 11] = [
        ("clock", false, "-display_rotation -90", &none),
        ("cclock", false, "-display_rotation 90", &none),
        ("reversal", false, "-display_rotation 180", &none),
        ("hflip", false, "-display_rotation 0 -display_hflip", &none),
        (
            "clock-flip",
            false,
            "-display_rotation 90 -display_hflip",
            &none,
        ),
        ("tonemap", true, "-display_rotation -90", &none),
        ("hdr", true, "-display_rotation -90", &hdr10),
        ("hdr-reversal", true, "-display_rotation 180", &none),
        ("crop", false, "-display_rotation -90", &crop),
        ("text", false, "-display_rotation -90", &text),
        ("image", false, "-display_rotation -90", &image),
    ];
    let mut wrong = vec![];
    for (hw, name) in [(HwAccel::Qsv, "qsv"), (HwAccel::Vaapi, "vaapi")] {
        let tmp = dir.to_string_lossy().into_owned();
        let detected = detect_only(&dev, &tmp, std::process::id(), &runner, Some(hw), false).await;
        if detected.hw_accel != hw {
            eprintln!("{name}: not on this card");
            continue;
        }
        for probe in ["turn", "turn10bit", "mirror", "mirror10bit"] {
            assert!(
                detected.probes.iter().any(|p| p == probe),
                "{name}: {probe}"
            );
        }
        let caps = detected.host_caps();
        for (case, ten, display, extra) in &cases {
            let c = clip(&dir, &format!("{name}-{case}"), *ten, display);
            let out = |k: &str| dir.join(format!("{name}-{case}-{k}.mp4"));
            let (gpu, same, soft) = (out("gpu"), out("same"), out("soft"));
            // The displayed size, as a probe reports it: swapped by a quarter turn.
            let (w, h) = match c.turn {
                Turn::Reversal | Turn::Hflip | Turn::Vflip => (1280, 720),
                _ => (720, 1280),
            };
            let mut extra = (*extra).clone();
            (extra["sourceWidth"], extra["sourceHeight"]) = (w.into(), h.into());
            let on = |input, turn, hw: &str, out: &Path| {
                convert(hw, &caps, &dev, input, turn, *ten, &extra, out)
            };
            on(&c.turned, Some(c.turn), name, &gpu);
            on(&c.upright, None, name, &same);
            on(&c.turned, None, "none", &soft);
            let (chain, software) = (psnr(&gpu, &same), psnr(&gpu, &soft));
            eprintln!("RESULT {name} {case}: same chain {chain:.1} dB, software {software:.1} dB");
            // The card's tone-mapper and software's differ by design: only the same chain judges those.
            let floor = if *ten && *case != "hdr" { 0.0 } else { 28.0 };
            if chain < 40.0 || software < floor {
                wrong.push(format!("{name} {case}: {chain:.1} {software:.1}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    std::fs::remove_dir_all(&dir).unwrap();
}
