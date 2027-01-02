//! Which disk a file is on, for hosts that read one whole file at a time from a slow one.

/// The `major:minor` of the whole disk `dev` (an `st_dev`) is on, when it is known to be rotational.
/// `None` for anything else: NVMe, ZFS, btrfs, FUSE, network mounts, and outside Linux.
pub fn rotational_disk(dev: u64) -> Option<String> {
    if cfg!(target_os = "linux") {
        rotational_disk_in(std::path::Path::new("/sys"), dev)
    } else {
        None
    }
}

fn rotational_disk_in(sysfs: &std::path::Path, dev: u64) -> Option<String> {
    // The glibc encoding of `dev_t`.
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    let block = sysfs.join(format!("dev/block/{major}:{minor}"));
    let mut dir = std::fs::canonicalize(block).ok()?;
    if dir.join("partition").exists() {
        dir.pop();
    }
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).ok();
    if read("queue/rotational")?.trim() != "1" {
        return None;
    }
    Some(read("dev")?.trim().to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_partition_and_its_rotational_disk_are_one_and_others_are_none() {
        let sys = std::env::temp_dir().join(format!("fliks-sysfs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&sys);
        fs::create_dir_all(sys.join("dev/block")).unwrap();
        let add = |path: &str, number: &str, rotational: Option<&str>| {
            let dir = sys.join("devices").join(path);
            fs::create_dir_all(dir.join("queue")).unwrap();
            fs::write(dir.join("dev"), format!("{number}\n")).unwrap();
            match rotational {
                Some(r) => fs::write(dir.join("queue/rotational"), r).unwrap(),
                None => fs::write(dir.join("partition"), "1\n").unwrap(),
            }
            std::os::unix::fs::symlink(&dir, sys.join("dev/block").join(number)).unwrap();
        };
        add("sda", "8:0", Some("1\n"));
        add("sda/sda1", "8:1", None);
        add("nvme0n1", "259:0", Some("0\n"));
        let of = |major: u64, minor: u64| rotational_disk_in(&sys, major << 8 | minor);
        assert_eq!(of(8, 0).as_deref(), Some("8:0"));
        assert_eq!(of(8, 1).as_deref(), Some("8:0"));
        assert_eq!(of(259, 0), None);
        assert_eq!(of(0, 42), None, "unknown to sysfs");
        fs::remove_dir_all(&sys).unwrap();
    }
}
