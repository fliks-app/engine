#![cfg(unix)]
use std::{
    io::BufRead,
    process::Command,
    time::{Duration, Instant},
};

/// Deadline of every wait on a child process: generous, the polls return as soon as they hold.
const TIMEOUT: Duration = Duration::from_secs(60);

/// A cache root of its own: an engine locks it, and these tests run engines side by side.
fn cache_dir() -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("fliks-supervise-{}-{n}", std::process::id()))
}

#[test]
fn restarts_failing_host() {
    let dir = std::env::temp_dir().join(format!("fliks-sup-{}", std::process::id()));
    let log = dir.with_extension("log");
    let mut engine = Command::new(env!("CARGO_BIN_EXE_fliks-engine"))
        .env("FLIKS_TRANSCODE_DIR", cache_dir())
        .env("FLIKS_ENGINE_BACKOFF_MS", "20")
        .args(["--supervise", "--", "sh", "-c"])
        .arg(format!(
            "echo \"$FLIKS_ENGINE_URL\" >> {}; exit 1",
            log.display()
        ))
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let runs = loop {
        let n = std::fs::read_to_string(&log).map_or(0, |s| s.lines().count());
        if n >= 2 || start.elapsed() > TIMEOUT {
            break n;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    engine.kill().unwrap();
    engine.wait().unwrap();
    let urls = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    assert!(runs >= 2, "host not restarted");
    assert!(urls.starts_with("http://127.0.0.1:"));
}

#[test]
fn upstream_sets_the_host_port_and_serves_the_public_listener() {
    let out = std::env::temp_dir().join(format!("fliks-port-{}", std::process::id()));
    let mut engine = Command::new(env!("CARGO_BIN_EXE_fliks-engine"))
        .env("FLIKS_TRANSCODE_DIR", cache_dir())
        .args(["--supervise", "--upstream", "http://10.1.2.3:4321"])
        .args(["--public-listen", "127.0.0.1:0", "--", "sh", "-c"])
        .arg(format!(
            "echo \"$PORT $FLIKS_PUBLIC_PORT\" > {}; sleep 30",
            out.display()
        ))
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = std::io::BufReader::new(engine.stdout.take().unwrap()).lines();
    let public = lines.find_map(|l| {
        l.ok()?
            .strip_prefix("FLIKS_ENGINE_PUBLIC_LISTENING ")
            .map(String::from)
    });
    let start = Instant::now();
    // The shell creates the file before it writes the port.
    let port = loop {
        match std::fs::read_to_string(&out) {
            Ok(p) if !p.trim().is_empty() => break p,
            _ if start.elapsed() > TIMEOUT => break String::new(),
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    engine.kill().unwrap();
    engine.wait().unwrap();
    let _ = std::fs::remove_file(&out);
    let public = public.unwrap();
    assert!(public.starts_with("127.0.0.1:"));
    let public_port = public.rsplit(':').next().unwrap();
    assert_eq!(port.trim(), format!("4321 {public_port}"));
}

#[test]
fn the_front_door_counts_the_exits_of_the_host() {
    use std::io::{Read, Write};
    let mut engine = Command::new(env!("CARGO_BIN_EXE_fliks-engine"))
        .env("FLIKS_TRANSCODE_DIR", cache_dir())
        .env("FLIKS_ENGINE_BACKOFF_MS", "20")
        .args(["--supervise", "--upstream", "http://127.0.0.1:1"])
        .args(["--public-listen", "127.0.0.1:0", "--", "false"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = std::io::BufReader::new(engine.stdout.take().unwrap()).lines();
    let public = lines.find_map(|l| {
        l.ok()?
            .strip_prefix("FLIKS_ENGINE_PUBLIC_LISTENING ")
            .map(String::from)
    });
    let public = public.unwrap();
    let start = Instant::now();
    let exits = loop {
        let mut c = std::net::TcpStream::connect(&public).unwrap();
        c.write_all(b"GET /api/x HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
            .unwrap();
        let mut answer = String::new();
        c.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 502"), "{answer}");
        let n = answer
            .lines()
            .find_map(|l| l.strip_prefix("x-fliks-host-exits: ")?.parse::<u32>().ok());
        if n >= Some(3) || start.elapsed() > TIMEOUT {
            break n;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    engine.kill().unwrap();
    engine.wait().unwrap();
    assert!(exits >= Some(3), "{exits:?}");
}

/// A SIGKILLed engine runs no shutdown path: its ffmpeg children must die with it.
#[cfg(target_os = "linux")]
#[test]
fn a_killed_engine_leaves_no_ffmpeg() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("fliks-pdeath-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (fake, pids) = (dir.join("ffmpeg"), dir.join("pids"));
    std::fs::write(
        &fake,
        format!("#!/bin/sh\necho $$ >> {}\nexec sleep 600\n", pids.display()),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut engine = Command::new(env!("CARGO_BIN_EXE_fliks-engine"))
        .env("FLIKS_TRANSCODE_DIR", cache_dir())
        .env("FFMPEG_PATH", &fake)
        .args(["--supervise", "--", "sleep", "5"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let alive = |pid: &str| {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| s.rsplit(") ").next().is_some_and(|r| !r.starts_with('Z')))
    };
    let child = loop {
        match std::fs::read_to_string(&pids)
            .ok()
            .and_then(|s| s.lines().next().map(String::from))
        {
            Some(p) => break p,
            None if start.elapsed() > TIMEOUT => panic!("engine never ran ffmpeg"),
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    assert!(alive(&child));
    engine.kill().unwrap();
    engine.wait().unwrap();
    let start = Instant::now();
    while alive(&child) && start.elapsed() < TIMEOUT {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left = alive(&child);
    // Whatever the probes started is gone too.
    for p in std::fs::read_to_string(&pids).unwrap_or_default().lines() {
        if alive(p) {
            let _ = Command::new("kill").args(["-9", p]).status();
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!left, "ffmpeg {child} outlived the engine");
}

/// A SIGKILLed supervisor runs no shutdown path: the host it supervises must die with it.
#[cfg(target_os = "linux")]
#[test]
fn a_killed_supervisor_leaves_no_host() {
    let dir = std::env::temp_dir().join(format!("fliks-hostdeath-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pidfile = dir.join("pid");
    let mut engine = Command::new(env!("CARGO_BIN_EXE_fliks-engine"))
        .env("FLIKS_TRANSCODE_DIR", cache_dir())
        .args(["--supervise", "--", "sh", "-c"])
        .arg(format!("echo $$ > {}; exec sleep 600", pidfile.display()))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let alive = |pid: &str| {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| s.rsplit(") ").next().is_some_and(|r| !r.starts_with('Z')))
    };
    let start = Instant::now();
    let host = loop {
        match std::fs::read_to_string(&pidfile) {
            Ok(p) if !p.trim().is_empty() => break p.trim().to_string(),
            _ if start.elapsed() > TIMEOUT => panic!("supervisor never ran the host"),
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    assert!(alive(&host));
    engine.kill().unwrap();
    engine.wait().unwrap();
    let start = Instant::now();
    while alive(&host) && start.elapsed() < TIMEOUT {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left = alive(&host);
    if left {
        let _ = Command::new("kill").args(["-9", &host]).status();
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!left, "host {host} outlived the supervisor");
}
