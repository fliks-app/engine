//! Child process helpers shared by every ffmpeg/ffprobe/mkvmerge caller, and the lifecycle of
//! long ffmpeg runs (`docs/spec/runtime.md` section 1).
use crate::lock::Locked;
use fliks_engine_core::jobs::optimize::{failure_excerpt, is_decode_error};
use fliks_engine_core::session::{PauseCapability, PauseCommand, pause_command};
use std::collections::VecDeque;
use std::io;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, watch};

/// Pids of the children `spawn` started: their exit status belongs to tokio, not to a PID 1 reaper.
#[cfg(unix)]
static OWN: Mutex<std::collections::BTreeSet<u32>> = Mutex::new(std::collections::BTreeSet::new());

/// Only PID 1 runs the reaper that consults it.
#[cfg(unix)]
fn track(pid: u32) {
    OWN.locked().insert(pid);
}

/// Whether `pid` is still a child `spawn` started; forgets it once tokio has reaped it.
#[cfg(unix)]
pub fn is_own(pid: u32) -> bool {
    let mut own = OWN.locked();
    if !own.contains(&pid) {
        return false;
    }
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let r = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if r != 0 {
        own.remove(&pid);
    }
    r == 0
}

/// `Command::spawn`, retried briefly on ETXTBSY: a concurrent fork can still hold a just-written binary open.
pub async fn spawn(cmd: &mut Command) -> io::Result<Child> {
    // CUDA's ordinals then match the PCI-bus ranks `cuda_index` computes.
    cmd.env("CUDA_DEVICE_ORDER", "PCI_BUS_ID");
    // No tool or Python helper needs the control-plane token.
    cmd.env_remove("FLIKS_ENGINE_TOKEN");
    let child = spawn_retry(cmd).await?;
    #[cfg(unix)]
    if let Some(pid) = child.id().filter(|_| std::process::id() == 1) {
        track(pid);
    }
    Ok(child)
}

async fn spawn_retry(cmd: &mut Command) -> io::Result<Child> {
    // A SIGKILLed or crashed engine runs no shutdown path: the kernel kills the child instead.
    // PDEATHSIG tracks the forking thread: callers spawn from the runtime's own threads, never the blocking pool.
    #[cfg(target_os = "linux")]
    {
        let parent = unsafe { libc::getpid() };
        // SAFETY: prctl, getppid and _exit are async-signal-safe and touch no memory.
        unsafe {
            cmd.pre_exec(move || {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                // The parent may have died before the prctl took effect.
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
    }
    // macOS has no kernel parent-death mechanism: the child outlives a hard-killed supervisor.
    for _ in 0..5 {
        match cmd.spawn() {
            Err(e) if e.raw_os_error() == Some(26) => {
                tokio::time::sleep(Duration::from_millis(20)).await
            }
            r => return r,
        }
    }
    cmd.spawn()
}

#[cfg(target_os = "linux")]
fn on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
}

/// `ionice -c3 nice -n19` in front of a background run, where the host has them.
pub fn background(cmd: &str, args: &[String]) -> (String, Vec<String>) {
    #[cfg(target_os = "linux")]
    if on_path("ionice") && on_path("nice") {
        let rest = ["-c3", "nice", "-n19", cmd].map(String::from);
        return (
            "ionice".into(),
            rest.into_iter().chain(args.iter().cloned()).collect(),
        );
    }
    (cmd.into(), args.to_vec())
}

/// Puts the calling thread at the lowest priority the OS offers, best effort: nice 19 and the idle
/// I/O class (Linux), background QoS (macOS), idle thread priority (Windows).
pub fn lower_this_thread() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: plain syscalls on the calling thread; IOPRIO_WHO_PROCESS = 1, idle class 3.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::id_t;
        let nice = unsafe { libc::setpriority(libc::PRIO_PROCESS, tid, 19) };
        let io = unsafe { libc::syscall(libc::SYS_ioprio_set, 1, tid as i32, 3 << 13) };
        if nice != 0 || io != 0 {
            tracing::debug!(nice, io, "could not lower the model thread");
        }
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: sets the QoS class of the calling thread.
        let r = unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0)
        };
        if r != 0 {
            tracing::debug!(r, "could not lower the model thread");
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_IDLE,
        };
        // SAFETY: the pseudo handle of the calling thread.
        if unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_IDLE) } == 0 {
            tracing::debug!("could not lower the model thread");
        }
    }
}

/// The nice value of the calling thread.
#[cfg(all(test, target_os = "linux"))]
pub fn thread_nice() -> i64 {
    std::fs::read_to_string("/proc/thread-self/stat")
        .unwrap()
        .rsplit(')')
        .next()
        .unwrap()
        .split(' ')
        .nth(17)
        .unwrap()
        .parse()
        .unwrap()
}

/// Kill-on-close job: the child tree dies with the engine. The handle is intentionally never closed.
#[cfg(windows)]
pub fn assign_to_job(child: &Child) {
    use std::sync::OnceLock;
    use windows_sys::Win32::System::JobObjects::*;
    static JOB: OnceLock<usize> = OnceLock::new();
    let job = *JOB.get_or_init(|| unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of_val(&info) as u32,
        );
        job as usize
    });
    if let Some(h) = child.raw_handle()
        && unsafe { AssignProcessToJobObject(job as _, h as _) } == 0
    {
        tracing::warn!(
            "job object assign failed: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// Between the polite stop (SIGTERM, `q`) and the kill.
pub const STOP_GRACE: Duration = Duration::from_secs(2);
const RING_LINES: usize = 40;
const RING_LINE_BYTES: usize = 300;
/// Longest stretch of stderr read as one line.
const MAX_LINE: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exit {
    pub code: Option<i32>,
    /// The signal that ended it (unix).
    pub signal: Option<i32>,
}

type Ring = (Arc<Mutex<VecDeque<String>>>, Arc<AtomicU64>, Arc<AtomicU64>);

/// Reads `r` line by line into the tail `ring`, counting lines (and decode errors if asked).
fn drain_into(
    r: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    (ring, count, errors): Ring,
    count_errors: bool,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (mut r, mut buf) = (BufReader::new(r), Vec::new());
        // A line past MAX_LINE bytes counts as several; invalid UTF-8 must not stop the drain.
        while let Ok(1..) = (&mut r).take(MAX_LINE).read_until(b'\n', &mut buf).await {
            count.fetch_add(1, Ordering::Relaxed);
            let l = String::from_utf8_lossy(&buf);
            if count_errors && is_decode_error(&l) {
                errors.fetch_add(1, Ordering::Relaxed);
            }
            let mut q = ring.locked();
            if q.len() == RING_LINES {
                q.pop_front();
            }
            q.push_back(clip(l.trim_end_matches(['\r', '\n']).to_string()));
            buf.clear();
        }
    })
}

/// What a run exposes besides stderr.
#[derive(Clone, Copy, Default)]
pub struct Pipes {
    pub stdout: bool,
    /// Count the stderr lines that report a damaged stream (`decode_errors()`).
    pub decode_errors: bool,
}

impl Pipes {
    pub const fn stdout() -> Self {
        Self {
            stdout: true,
            decode_errors: false,
        }
    }
}

/// One running ffmpeg: its own process group (unix) or the kill-on-close job (windows).
/// Dropping the handle kills it.
pub struct Ffmpeg {
    // Signalled on unix; windows only reads its CPU time and stops through the job and stdin.
    pid: Option<u32>,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    stdout: Mutex<Option<ChildStdout>>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    stderr_lines: Arc<AtomicU64>,
    decode_errors: Arc<AtomicU64>,
    exit: watch::Receiver<Option<Exit>>,
    kill: mpsc::Sender<()>,
    /// The engine itself stopped or killed the run.
    ended_by_us: AtomicBool,
    /// The process group's members and when /proc was last scanned for them.
    #[cfg(target_os = "linux")]
    group: Mutex<(Option<std::time::Instant>, Vec<u32>)>,
}

/// How long a scan of /proc for a run's process group serves the CPU time reads after it.
#[cfg(target_os = "linux")]
const GROUP_RESCAN: Duration = Duration::from_secs(10);

fn to_exit(s: io::Result<std::process::ExitStatus>) -> Exit {
    let Ok(s) = s else {
        return Exit {
            code: None,
            signal: None,
        };
    };
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&s);
    #[cfg(not(unix))]
    let signal = None;
    Exit {
        code: s.code(),
        signal,
    }
}

fn signal_name(n: i32) -> String {
    let name = match n {
        1 => "SIGHUP",
        2 => "SIGINT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        15 => "SIGTERM",
        _ => return format!("signal {n}"),
    };
    name.into()
}

fn clip(mut line: String) -> String {
    if line.len() > RING_LINE_BYTES {
        let mut cut = RING_LINE_BYTES;
        while !line.is_char_boundary(cut) {
            cut -= 1;
        }
        line.truncate(cut);
    }
    line
}

impl Ffmpeg {
    pub async fn spawn(bin: &str, args: &[String]) -> io::Result<Self> {
        Self::spawn_with(bin, args, Pipes::default()).await
    }

    pub async fn spawn_with(bin: &str, args: &[String], pipes: Pipes) -> io::Result<Self> {
        Self::spawn_env(bin, args, pipes, &[]).await
    }

    /// A run whose `-http_proxy` must see every request: ffmpeg's `no_proxy` env would skip it.
    pub async fn spawn_vetted(bin: &str, args: &[String]) -> io::Result<Self> {
        let env = [("no_proxy", None), ("NO_PROXY", None)];
        Self::spawn_env(bin, args, Pipes::default(), &env).await
    }

    /// A run reading the engine's own loopback listener: never through the environment's proxy.
    pub async fn spawn_loopback(bin: &str, args: &[String]) -> io::Result<Self> {
        let env = [("no_proxy", Some("127.0.0.1"))];
        Self::spawn_env(bin, args, Pipes::default(), &env).await
    }

    async fn spawn_env(
        bin: &str,
        args: &[String],
        pipes: Pipes,
        env: &[(&str, Option<&str>)],
    ) -> io::Result<Self> {
        let mut cmd = Command::new(bin);
        for (name, value) in env {
            match value {
                Some(v) => cmd.env(name, v),
                None => cmd.env_remove(name),
            };
        }
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = spawn(&mut cmd).await?;
        #[cfg(windows)]
        assign_to_job(&child);
        let stderr = Arc::new(Mutex::new(VecDeque::new()));
        let stderr_lines = Arc::new(AtomicU64::new(0));
        let decode_errors = Arc::new(AtomicU64::new(0));
        let ring = (stderr.clone(), stderr_lines.clone(), decode_errors.clone());
        let drain = child
            .stderr
            .take()
            .map(|err| drain_into(err, ring.clone(), pipes.decode_errors));
        // A stdout nobody reads lands in the tail too: mkvtoolnix reports its errors there.
        let drain_out = match pipes.stdout {
            true => None,
            false => child.stdout.take().map(|out| drain_into(out, ring, false)),
        };
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let (exit_tx, exit) = watch::channel(None);
        let (kill, mut kill_rx) = mpsc::channel::<()>(1);
        tokio::spawn(async move {
            let status = tokio::select! {
                s = child.wait() => s,
                // A request or a dropped handle: kill.
                _ = kill_rx.recv() => {
                    #[cfg(unix)]
                    if let Some(pid) = pid { group_signal(pid, libc::SIGKILL) }
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            // The exit is published once stderr is fully read: its tail is part of the verdict.
            for d in [drain, drain_out].into_iter().flatten() {
                let _ = d.await;
            }
            let _ = exit_tx.send(Some(to_exit(status)));
        });
        Ok(Self {
            pid,
            stdin: tokio::sync::Mutex::new(stdin),
            stdout: Mutex::new(stdout),
            stderr,
            stderr_lines,
            decode_errors,
            exit,
            kill,
            ended_by_us: AtomicBool::new(false),
            #[cfg(target_os = "linux")]
            group: Mutex::new((None, vec![])),
        })
    }

    /// The stdin the run reads its input from (no key writes after this: no stdin pause).
    pub async fn take_stdin(&self) -> Option<ChildStdin> {
        self.stdin.lock().await.take()
    }

    pub fn take_stdout(&self) -> Option<ChildStdout> {
        self.stdout.locked().take()
    }

    pub fn exited(&self) -> Option<Exit> {
        *self.exit.borrow()
    }

    pub async fn wait(&self) -> Exit {
        let mut rx = self.exit.clone();
        match rx.wait_for(|e| e.is_some()).await {
            Ok(e) => e.unwrap(),
            Err(_) => Exit {
                code: None,
                signal: None,
            },
        }
    }

    /// Lines written to stderr so far: a progress signal for the watchdog.
    pub fn stderr_lines(&self) -> u64 {
        self.stderr_lines.load(Ordering::Relaxed)
    }

    /// Stderr lines so far that report a damaged stream (`jobs::optimize::is_decode_error`).
    pub fn decode_errors(&self) -> u32 {
        self.decode_errors.load(Ordering::Relaxed) as u32
    }

    /// CPU time (user + system) of the run's process group: a tool's live workers count before
    /// they exit, the exited ones through their parent's reaped-children time.
    #[cfg(target_os = "linux")]
    pub fn cpu_time_ms(&self) -> Option<u64> {
        let pid = self.pid?;
        let (_, mut ticks) =
            stat_group_ticks(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?;
        // Scanning all of /proc finds the members; a read between two scans only reads those.
        let mut group = self.group.locked();
        if group.0.is_none_or(|at| at.elapsed() >= GROUP_RESCAN) {
            group.1 = std::fs::read_dir("/proc")
                .ok()?
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
                .filter(|&p| p != pid)
                .filter(|p| {
                    std::fs::read_to_string(format!("/proc/{p}/stat"))
                        .ok()
                        .and_then(|s| stat_group_ticks(&s))
                        .is_some_and(|(pgrp, _)| pgrp == pid)
                })
                .collect();
            group.0 = Some(std::time::Instant::now());
        }
        for p in &group.1 {
            let stat = std::fs::read_to_string(format!("/proc/{p}/stat")).unwrap_or_default();
            if let Some((pgrp, t)) = stat_group_ticks(&stat)
                && pgrp == pid
            {
                ticks += t;
            }
        }
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
        Some(ticks * 1000 / hz)
    }

    /// CPU time of the run's process group, live workers included (as on Linux).
    #[cfg(target_os = "macos")]
    pub fn cpu_time_ms(&self) -> Option<u64> {
        let pid = self.pid? as libc::pid_t;
        let mut pids = [0 as libc::pid_t; 512];
        let n = unsafe {
            libc::proc_listpgrppids(
                pid,
                pids.as_mut_ptr().cast(),
                std::mem::size_of_val(&pids) as i32,
            )
        };
        let own = rusage_ms(pid)?;
        let others = pids[..n.clamp(0, pids.len() as i32) as usize]
            .iter()
            .filter(|&&p| p != pid && p > 0)
            .filter_map(|&p| rusage_ms(p));
        Some(own + others.sum::<u64>())
    }

    /// CPU time (user + kernel) burnt so far, from `GetProcessTimes`.
    #[cfg(windows)]
    pub fn cpu_time_ms(&self) -> Option<u64> {
        use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
        use windows_sys::Win32::System::Threading::*;
        let ticks = |t: FILETIME| (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64;
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, self.pid?);
            if h.is_null() {
                return None;
            }
            let mut t: [FILETIME; 4] = std::mem::zeroed();
            let ok = GetProcessTimes(h, &mut t[0], &mut t[1], &mut t[2], &mut t[3]);
            CloseHandle(h);
            // FILETIME counts 100 ns.
            (ok != 0).then(|| (ticks(t[2]) + ticks(t[3])) / 10_000)
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub fn cpu_time_ms(&self) -> Option<u64> {
        None
    }

    /// Why a finished run failed, with the last `n` lines that explain it.
    pub fn failure(&self, tool: &str, n: usize) -> String {
        let e = self.exited().unwrap_or(Exit {
            code: None,
            signal: None,
        });
        let why = match e.signal {
            // The engine never SIGKILLs a run it did not stop itself: the kernel's OOM killer does.
            Some(9) if !self.ended_by_us.load(Ordering::Relaxed) => {
                format!("{tool} was killed by SIGKILL (out of memory?)")
            }
            Some(n) => format!("{tool} was killed by {}", signal_name(n)),
            // `exited with Some(n)` is what hosts match a real failure on.
            None => format!("{tool} exited with {:?}", e.code),
        };
        format!("{why}: {}", failure_excerpt(&self.stderr_tail(), n))
    }

    pub fn stderr_tail(&self) -> Vec<String> {
        self.stderr.locked().iter().cloned().collect()
    }

    async fn write_key(&self, key: u8) -> bool {
        let mut stdin = self.stdin.lock().await;
        match stdin.as_mut() {
            // A dead-but-unreaped ffmpeg fails the write (EPIPE): ignored.
            Some(s) => s.write_all(&[key]).await.is_ok() && s.flush().await.is_ok(),
            None => false,
        }
    }

    /// Kills the process (no polite stop) and returns once it is gone.
    pub async fn kill(&self) -> Exit {
        self.ended_by_us.store(true, Ordering::Relaxed);
        let _ = self.kill.try_send(());
        self.wait().await
    }

    /// Polite stop then kill after `STOP_GRACE`; returns once the process is gone.
    pub async fn stop(&self) -> Exit {
        if let Some(e) = self.exited() {
            return e;
        }
        self.ended_by_us.store(true, Ordering::Relaxed);
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            // A stopped process only handles SIGTERM once continued.
            group_signal(pid, libc::SIGCONT);
            group_signal(pid, libc::SIGTERM);
        }
        #[cfg(not(unix))]
        self.write_key(b'q').await;
        match tokio::time::timeout(STOP_GRACE, self.wait()).await {
            Ok(e) => e,
            Err(_) => self.kill().await,
        }
    }

    /// Lifts the run and its group out of `background`'s idle class; false when the OS refuses
    /// (raising a nice value needs CAP_SYS_NICE or RLIMIT_NICE).
    pub fn restore_priority(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(pid) = self.pid {
            // SAFETY: plain syscalls on a pid of ours. IOPRIO_WHO_PGRP, best-effort class, level 4.
            unsafe { libc::syscall(libc::SYS_ioprio_set, 2, pid as i32, (2 << 13) | 4) };
            return unsafe { libc::setpriority(libc::PRIO_PGRP, pid as libc::id_t, 0) } == 0;
        }
        true
    }

    /// Puts the run and its group back in `background`'s idle class.
    pub fn lower_priority(&self) {
        #[cfg(target_os = "linux")]
        if let Some(pid) = self.pid {
            // SAFETY: plain syscalls on a pid of ours. IOPRIO_WHO_PGRP, idle class.
            unsafe {
                libc::syscall(libc::SYS_ioprio_set, 2, pid as i32, 3 << 13);
                libc::setpriority(libc::PRIO_PGRP, pid as libc::id_t, 19);
            }
        }
    }

    /// Pause or resume per the host's capability; false when nothing was sent.
    pub async fn pause(&self, cap: PauseCapability, pause: bool) -> bool {
        if self.exited().is_some() {
            return false;
        }
        match pause_command(cap, pause) {
            PauseCommand::Stdin { key } => self.write_key(key as u8).await,
            #[cfg(unix)]
            PauseCommand::Signal { name } => match self.pid {
                Some(pid) => {
                    let sig = if name == "SIGSTOP" {
                        libc::SIGSTOP
                    } else {
                        libc::SIGCONT
                    };
                    group_signal(pid, sig);
                    true
                }
                None => false,
            },
            _ => false,
        }
    }
}

/// pgrp and utime + stime + cutime + cstime of a `/proc/<pid>/stat` line (the name may hold spaces).
#[cfg(target_os = "linux")]
fn stat_group_ticks(stat: &str) -> Option<(u32, u64)> {
    let f: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
    let ticks = f
        .get(11..15)?
        .iter()
        .map(|x| x.parse::<u64>().ok())
        .sum::<Option<u64>>()?;
    Some((f.get(2)?.parse().ok()?, ticks))
}

/// User + system time of one process and its reaped children; `proc_pid_rusage` counts in mach
/// ticks, hence the timebase.
#[cfg(target_os = "macos")]
#[allow(deprecated)]
fn rusage_ms(pid: libc::pid_t) -> Option<u64> {
    let (mut ri, mut tb): (libc::rusage_info_v2, libc::mach_timebase_info_data_t) =
        unsafe { std::mem::zeroed() };
    let buf = &mut ri as *mut _ as *mut libc::rusage_info_t;
    let ok = unsafe {
        libc::mach_timebase_info(&mut tb) == 0
            && tb.denom != 0
            && libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, buf) == 0
    };
    let ticks = ri.ri_user_time + ri.ri_system_time;
    let ticks = ticks + ri.ri_child_user_time + ri.ri_child_system_time;
    ok.then(|| (ticks as u128 * tb.numer as u128 / tb.denom as u128 / 1_000_000) as u64)
}

#[cfg(unix)]
fn group_signal(pid: u32, sig: i32) {
    unsafe { libc::kill(-(pid as i32), sig) };
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["-c".into(), script.into()]
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn own_children_are_tracked_until_tokio_reaps_them() {
        let mut child = spawn(Command::new("true").kill_on_drop(true))
            .await
            .unwrap();
        let pid = child.id().unwrap();
        track(pid);
        assert!(is_own(pid));
        child.wait().await.unwrap();
        assert!(!is_own(pid));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_lowered_thread_runs_at_nice_19_and_leaves_its_caller_alone() {
        let before = thread_nice();
        let inside = std::thread::spawn(|| {
            lower_this_thread();
            thread_nice()
        })
        .join()
        .unwrap();
        assert_eq!(inside, 19);
        assert_eq!(thread_nice(), before);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn restore_priority_reports_whether_the_nice_value_came_back() {
        let (bin, args) = background("sleep", &["30".into()]);
        let p = Ffmpeg::spawn(&bin, &args).await.unwrap();
        let stat = || std::fs::read_to_string(format!("/proc/{}/stat", p.pid.unwrap())).unwrap();
        let nice = || {
            stat()
                .rsplit(')')
                .next()
                .unwrap()
                .split(' ')
                .nth(17)
                .unwrap()
                .to_string()
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        let was = nice();
        let ok = p.restore_priority();
        assert_eq!(nice(), if ok { "0" } else { was.as_str() });
        p.kill().await;
    }

    #[tokio::test]
    async fn stderr_ring_keeps_the_tail_and_exit_code() {
        let p = Ffmpeg::spawn(
            "sh",
            &sh("for i in $(seq 1 60); do echo line$i >&2; done; exit 3"),
        )
        .await
        .unwrap();
        let e = p.wait().await;
        assert_eq!(e.code, Some(3));
        let tail = p.stderr_tail();
        assert_eq!(tail.len(), RING_LINES);
        assert_eq!(tail.last().unwrap(), "line60");
    }

    #[tokio::test]
    async fn an_unread_stdout_joins_the_tail() {
        let p = Ffmpeg::spawn("sh", &sh("echo 'Error: not a Matroska file'; exit 2"))
            .await
            .unwrap();
        assert_eq!(p.wait().await.code, Some(2));
        assert_eq!(p.stderr_tail(), ["Error: not a Matroska file"]);
        assert!(p.take_stdout().is_none());
    }

    #[tokio::test]
    async fn stop_terms_the_group_and_kills_a_deaf_process() {
        let p = Ffmpeg::spawn("sh", &sh("sleep 30")).await.unwrap();
        assert_eq!(p.stop().await.signal, Some(libc::SIGTERM));
        let deaf = Ffmpeg::spawn(
            "sh",
            &sh("trap '' TERM; echo ready >&2; while :; do sleep 0.1; done"),
        )
        .await
        .unwrap();
        // The trap is installed once the shell says so.
        tokio::time::timeout(Duration::from_secs(30), async {
            while deaf.stderr_lines() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let t = std::time::Instant::now();
        assert_eq!(deaf.stop().await.signal, Some(libc::SIGKILL));
        assert!(t.elapsed() >= STOP_GRACE);
    }

    #[tokio::test]
    async fn a_failure_names_its_exit_and_an_outside_sigkill() {
        let p = Ffmpeg::spawn("sh", &sh("echo boom >&2; exit 3"))
            .await
            .unwrap();
        p.wait().await;
        assert_eq!(p.failure("ffmpeg", 2), "ffmpeg exited with Some(3): boom");
        let oom = Ffmpeg::spawn("sh", &sh("kill -9 $$")).await.unwrap();
        oom.wait().await;
        assert_eq!(
            oom.failure("ffmpeg", 2),
            "ffmpeg was killed by SIGKILL (out of memory?): "
        );
        let ours = Ffmpeg::spawn("sh", &sh("sleep 30")).await.unwrap();
        ours.kill().await;
        assert_eq!(ours.failure("ffmpeg", 2), "ffmpeg was killed by SIGKILL: ");
    }

    #[tokio::test]
    async fn kill_does_not_wait_for_a_deaf_process() {
        let deaf = Ffmpeg::spawn("sh", &sh("trap '' TERM; while :; do sleep 0.1; done"))
            .await
            .unwrap();
        let t = std::time::Instant::now();
        assert_eq!(deaf.kill().await.signal, Some(libc::SIGKILL));
        assert!(t.elapsed() < STOP_GRACE);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stderr_drain_survives_invalid_utf8_and_endless_lines() {
        let script = "printf 'bad \\377 bytes\\n' >&2; head -c 20000 /dev/zero | tr '\\0' x >&2; printf '\\nlast\\n' >&2";
        let p = Ffmpeg::spawn("sh", &sh(script)).await.unwrap();
        assert_eq!(p.wait().await.code, Some(0));
        let tail = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let t = p.stderr_tail();
                if t.last().is_some_and(|l| l == "last") {
                    return t;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(tail[0].starts_with("bad ") && tail.len() > 2, "{tail:?}");
        assert!(tail.iter().all(|l| l.len() <= RING_LINE_BYTES));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn group_and_cpu_ticks_come_from_fields_5_and_14_to_17() {
        let line = "42 (ff mpeg) ) S 1 41 42 0 -1 4194560 100 0 0 0 7 5 3 1 20 0 4 0 99 0";
        assert_eq!(stat_group_ticks(line), Some((41, 16)));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn cpu_time_counts_a_live_worker_of_a_silent_parent() {
        let p = Ffmpeg::spawn("sh", &sh("yes > /dev/null & wait"))
            .await
            .unwrap();
        let t = std::time::Instant::now();
        while p.cpu_time_ms().unwrap() < 300 {
            assert!(
                t.elapsed() < Duration::from_secs(30),
                "worker CPU never counted"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        p.stop().await;
    }

    #[tokio::test]
    async fn signal_pause_stops_and_continues() {
        let p = Ffmpeg::spawn("sh", &sh("sleep 30")).await.unwrap();
        assert!(p.pause(PauseCapability::Signal, true).await);
        // A stopped process still stops on request.
        assert_eq!(p.stop().await.signal, Some(libc::SIGTERM));
        assert!(!p.pause(PauseCapability::None, true).await);
    }
}
