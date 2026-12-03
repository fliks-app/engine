//! The memory networks may take: a budget from what the engine may use, a need per job.
use super::models::Picked;
use super::run::unsupported;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const MIB: u64 = 1 << 20;
/// Left to the supervisor, the host and the ffmpeg runs beside the networks.
const HEADROOM: u64 = 1 << 30;
/// Assumed when neither a cgroup nor the machine says.
const UNKNOWN_LIMIT: u64 = 4 << 30;
/// On the CPU a half-precision network is held both as loaded and widened to fp32: 3 x its size.
const WEIGHT_FACTOR: u64 = 3;

/// A job's network turn: its share of the budget, given back to the system when dropped.
pub struct Turn {
    _permit: OwnedSemaphorePermit,
}

impl Drop for Turn {
    fn drop(&mut self) {
        // glibc keeps a freed network's pages in its arenas otherwise: 0.7 GB after a CTC run.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        unsafe {
            libc::malloc_trim(0);
        }
    }
}

/// The budget, in MiB, that every running network's need is taken from.
pub struct Budget {
    mib: u32,
    permits: Arc<Semaphore>,
}

impl Default for Budget {
    fn default() -> Self {
        Self::new(limit().unwrap_or(UNKNOWN_LIMIT).saturating_sub(HEADROOM))
    }
}

impl Budget {
    pub fn mib(&self) -> u32 {
        self.mib
    }

    pub fn new(bytes: u64) -> Self {
        let mib = u32::try_from(bytes / MIB)
            .unwrap_or(u32::MAX)
            .min(Semaphore::MAX_PERMITS as u32);
        Self {
            mib,
            permits: Arc::new(Semaphore::new(mib as usize)),
        }
    }

    /// Waits until `need` bytes fit beside the running networks; one that never can fails at once.
    pub async fn take(&self, need: u64) -> Result<Turn, String> {
        let need_mib = need.div_ceil(MIB);
        if need_mib > u64::from(self.mib) {
            return Err(unsupported(format!(
                "the network needs {} of memory and the engine has {} for networks",
                gib(need_mib),
                gib(u64::from(self.mib))
            )));
        }
        let permit = self
            .permits
            .clone()
            .acquire_many_owned(need_mib as u32)
            .await;
        Ok(Turn {
            _permit: permit.expect("the budget is never closed"),
        })
    }
}

fn gib(mib: u64) -> String {
    format!("{:.1} GB", mib as f64 / 1024.0)
}

/// What a job running `picked` takes: its weights as the CPU holds them, plus `window` of
/// activations for one network call.
pub fn need(picked: &Picked, window: u64) -> u64 {
    WEIGHT_FACTOR * dir_bytes(&picked.dir) + window
}

fn dir_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

/// Memory this process may use: the lowest cgroup limit on its path, else the machine's RAM.
pub fn limit() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        let cgroup = cgroup_limit(Path::new("/sys/fs/cgroup"), &own);
        let ram = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|m| meminfo_total(&m));
        cgroup.into_iter().chain(ram).min()
    }
    #[cfg(target_os = "macos")]
    {
        let mut bytes = 0u64;
        let mut len = std::mem::size_of::<u64>();
        let ok = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut bytes).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } == 0;
        ok.then_some(bytes)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut s: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        s.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        (unsafe { GlobalMemoryStatusEx(&mut s) } != 0).then_some(s.ullTotalPhys)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    None
}

/// The lowest `memory.max` (v2) or `memory.limit_in_bytes` (v1) from the process's cgroup up.
#[cfg(any(target_os = "linux", test))]
fn cgroup_limit(root: &Path, own: &str) -> Option<u64> {
    let read = |p: std::path::PathBuf| -> Option<u64> {
        std::fs::read_to_string(p).ok()?.trim().parse().ok()
    };
    let mut limits = vec![];
    for line in own.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(_), Some(controllers), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (base, file) = match controllers {
            "" => (root.to_path_buf(), "memory.max"),
            c if c.split(',').any(|c| c == "memory") => {
                (root.join("memory"), "memory.limit_in_bytes")
            }
            _ => continue,
        };
        let mut dir = Some(Path::new(path.trim_start_matches('/')));
        while let Some(d) = dir {
            limits.extend(read(base.join(d).join(file)));
            dir = d.parent();
        }
    }
    // cgroup v1 writes "no limit" as a page-rounded i64::MAX.
    limits.into_iter().filter(|&l| l < 1 << 60).min()
}

#[cfg(any(target_os = "linux", test))]
fn meminfo_total(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("fliks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn the_lowest_limit_on_the_cgroup_path_wins() {
        let root = scratch("cgroup-v2");
        let r = root.as_path();
        let scope = r.join("app.slice/job.scope");
        std::fs::create_dir_all(&scope).unwrap();
        std::fs::write(r.join("app.slice/memory.max"), "8589934592\n").unwrap();
        std::fs::write(scope.join("memory.max"), "max\n").unwrap();
        assert_eq!(cgroup_limit(r, "0::/app.slice/job.scope\n"), Some(8 << 30));
        std::fs::write(scope.join("memory.max"), "4294967296\n").unwrap();
        assert_eq!(cgroup_limit(r, "0::/app.slice/job.scope\n"), Some(4 << 30));
        assert_eq!(cgroup_limit(r, "0::/\n"), None);
    }

    #[test]
    fn a_v1_memory_controller_reads_its_own_hierarchy() {
        let root = scratch("cgroup-v1");
        let r = root.as_path();
        std::fs::create_dir_all(r.join("memory/docker/abc")).unwrap();
        std::fs::write(
            r.join("memory/docker/abc/memory.limit_in_bytes"),
            "2147483648\n",
        )
        .unwrap();
        std::fs::write(
            r.join("memory/memory.limit_in_bytes"),
            "9223372036854771712\n",
        )
        .unwrap();
        let own = "12:cpu,cpuacct:/docker/abc\n5:memory:/docker/abc\n";
        assert_eq!(cgroup_limit(r, own), Some(2 << 30));
    }

    #[test]
    fn meminfo_gives_the_total_in_bytes() {
        assert_eq!(
            meminfo_total("MemTotal:       32768000 kB\nMemFree: 1 kB\n"),
            Some(32768000 * 1024)
        );
    }

    #[tokio::test]
    async fn a_need_over_the_budget_fails_at_once_and_one_that_fits_waits_its_turn() {
        let b = Budget::new(3 << 30);
        let e = b.take(4 << 30).await.err().unwrap();
        assert!(
            e.contains("needs 4.0 GB") && e.contains("has 3.0 GB"),
            "{e}"
        );
        let first = b.take(2 << 30).await.unwrap();
        let second = b.take(2 << 30);
        tokio::pin!(second);
        let waited = tokio::time::timeout(std::time::Duration::from_millis(50), &mut second);
        assert!(waited.await.is_err());
        drop(first);
        assert!(second.await.is_ok());
    }
}
