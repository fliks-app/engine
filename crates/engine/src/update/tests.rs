use super::*;
use std::fs;

fn scratch() -> PathBuf {
    let d = std::env::temp_dir().join(format!("fliks-update-{}", crate::random_hex(6)));
    fs::create_dir_all(&d).unwrap();
    d
}

/// An install in `dir`: the executable, `tools/` and `karaoke/` with a marker file each.
fn install(version: &str) -> (Env, PathBuf) {
    let dir = scratch();
    fs::write(dir.join("fliks-engine"), "old binary").unwrap();
    for p in ["tools", "karaoke"] {
        fs::create_dir(dir.join(p)).unwrap();
        fs::write(dir.join(p).join("id"), format!("old {p}")).unwrap();
    }
    let env = Env {
        exe: dir.join("fliks-engine"),
        version: version.into(),
        platform: Some("darwin-arm64"),
        ..Env::from_process()
    };
    (env, dir)
}

/// What `swap` and the staging leave behind for an update to `to`.
fn pending(env: &Env, from: &str, to: &str, starts: Vec<i64>) {
    let stage = env.dir().join(STAGED);
    fs::create_dir_all(&stage).unwrap();
    for p in ["tools", "karaoke"] {
        fs::create_dir_all(stage.join(p)).unwrap();
        fs::write(stage.join(p).join("id"), format!("new {p}")).unwrap();
    }
    write_pending(
        env,
        &Pending {
            from: from.into(),
            to: to.into(),
            staged: vec![WorkerPack::Tools, WorkerPack::Karaoke],
            starts,
        },
    )
    .unwrap();
}

fn read(dir: &Path, rel: &str) -> String {
    fs::read_to_string(dir.join(rel)).unwrap_or_else(|_| "<missing>".into())
}

#[test]
fn only_a_plain_version_is_a_version() {
    for ok in ["1.2.3", "0.0.0", "10.20.30"] {
        assert!(valid_version(ok), "{ok}");
    }
    for bad in [
        "../1.2.3",
        "1.2.3/x",
        "v1.2.3",
        "1.2",
        "1.2.3.4",
        "1.2.3-rc1",
        "",
        "1..3",
        "1.2.x",
        " 1.2.3",
        "1.2.3\n",
        "1.2.+3",
        "١.٢.٣",
    ] {
        assert!(!valid_version(bad), "{bad:?}");
    }
}

#[test]
fn a_tar_entry_outside_its_part_is_refused() {
    let ok = "tools/\ntools/ffmpeg\ntools/lib/x.so\n";
    let kinds = "drwxr-xr-x 0/0 0 2026-01-01 tools/\n-rwxr-xr-x 0/0 9 2026-01-01 tools/ffmpeg\n";
    assert!(check_entries(WorkerPack::Tools, ok, kinds).is_ok());
    for bad in [
        "tools/../evil",
        "../tools/x",
        "/etc/passwd",
        "tools/a/../../b",
        "karaoke/x",
        "toolsx/x",
        "other/x",
        "C:/x",
        "tools\\..\\x",
        "./tools/x",
        "tools//x",
    ] {
        assert!(
            check_entries(WorkerPack::Tools, &format!("{ok}{bad}\n"), kinds).is_err(),
            "{bad}"
        );
    }
    for link in [
        "lrwxrwxrwx 0/0 0 x tools/l -> /etc",
        "hrw-r--r-- 0/0 0 x tools/h link to y",
        "crw-r--r-- 0/0 0 x tools/dev",
    ] {
        assert!(
            check_entries(WorkerPack::Tools, ok, &format!("{kinds}{link}\n")).is_err(),
            "{link}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_link_in_the_extracted_tree_fails_the_update() {
    let d = scratch();
    fs::create_dir_all(d.join("tools/sub")).unwrap();
    fs::write(d.join("tools/sub/ffmpeg"), "x").unwrap();
    assert!(no_links(&d.join("tools")).is_ok());
    std::os::unix::fs::symlink("/etc/passwd", d.join("tools/sub/l")).unwrap();
    assert!(no_links(&d.join("tools")).is_err());
}

#[test]
fn a_node_off_the_release_unit_reports_the_parts_it_holds() {
    let (env, dir) = install("1.0.0");
    assert_eq!(env.pack(), [WorkerPack::Tools, WorkerPack::Karaoke]);
    fs::remove_dir_all(dir.join("tools")).unwrap();
    assert_eq!(env.pack(), [WorkerPack::Karaoke]);
}

#[test]
fn a_marker_less_start_touches_nothing() {
    let (env, dir) = install("2.0.0");
    assert_eq!(first_step(&env, 1_000), Step::Continue);
    assert_eq!(read(&dir, "tools/id"), "old tools");
    assert!(!dir.join(PENDING).exists() && !dir.join(FAILED).exists());
}

#[test]
fn the_new_binary_completes_the_directory_swap_and_counts_its_start() {
    let (env, dir) = install("2.0.0");
    pending(&env, "1.0.0", "2.0.0", vec![]);
    assert_eq!(first_step(&env, 5_000), Step::Continue);
    for p in ["tools", "karaoke"] {
        assert_eq!(read(&dir, &format!("{p}/id")), format!("new {p}"));
        assert_eq!(read(&dir, &format!("{p}.old/id")), format!("old {p}"));
    }
    assert_eq!(read_pending(&env).unwrap().starts, [5_000]);
    // A second start of the same marker finds nothing left to move.
    assert_eq!(first_step(&env, 6_000), Step::Continue);
    assert_eq!(read(&dir, "tools/id"), "new tools");
    assert_eq!(read_pending(&env).unwrap().starts, [5_000, 6_000]);
}

#[test]
fn an_interrupted_directory_swap_is_finished() {
    let (env, dir) = install("2.0.0");
    pending(&env, "1.0.0", "2.0.0", vec![]);
    // The old process of `tools` moved out, the new one not in yet; `karaoke` untouched.
    fs::rename(dir.join("tools"), dir.join("tools.old")).unwrap();
    assert_eq!(first_step(&env, 5_000), Step::Continue);
    assert_eq!(read(&dir, "tools/id"), "new tools");
    assert_eq!(read(&dir, "tools.old/id"), "old tools");
    assert_eq!(read(&dir, "karaoke/id"), "new karaoke");
}

#[test]
fn the_third_start_within_two_minutes_rolls_the_unit_back() {
    let (env, dir) = install("2.0.0");
    // The old process swapped its executable; the new one is running as `fliks-engine`.
    fs::rename(&env.exe, dir.join("fliks-engine.old")).unwrap();
    fs::write(&env.exe, "new binary").unwrap();
    pending(&env, "1.0.0", "2.0.0", vec![]);
    assert_eq!(first_step(&env, 0), Step::Continue);
    assert_eq!(first_step(&env, 10_000), Step::Continue);
    assert_eq!(first_step(&env, 20_000), Step::Restart);
    assert_eq!(read(&dir, "fliks-engine"), "old binary");
    assert_eq!(read(&dir, "fliks-engine.bad"), "new binary");
    for p in ["tools", "karaoke"] {
        assert_eq!(read(&dir, &format!("{p}/id")), format!("old {p}"));
        assert_eq!(read(&dir, &format!("{p}.bad/id")), format!("new {p}"));
    }
    assert_eq!(read(&dir, FAILED), "2.0.0");
    assert!(!dir.join(PENDING).exists());
}

#[test]
fn a_slow_third_start_does_not_roll_back() {
    let (env, dir) = install("2.0.0");
    pending(&env, "1.0.0", "2.0.0", vec![]);
    for t in [0, 60_000, 150_000] {
        assert_eq!(first_step(&env, t), Step::Continue, "{t}");
    }
    assert_eq!(read(&dir, "tools/id"), "new tools");
    assert!(!dir.join(FAILED).exists());
}

#[test]
fn the_old_binary_running_again_undoes_the_swap_and_records_the_failure() {
    let (env, dir) = install("1.0.0");
    pending(&env, "1.0.0", "2.0.0", vec![0]);
    // `tools` was moved in by a new process that then crashed; `karaoke` was not.
    fs::rename(dir.join("tools"), dir.join("tools.old")).unwrap();
    fs::rename(dir.join(STAGED).join("tools"), dir.join("tools")).unwrap();
    assert_eq!(first_step(&env, 1_000_000), Step::Continue);
    assert_eq!(read(&dir, "tools/id"), "old tools");
    assert_eq!(read(&dir, "tools.bad/id"), "new tools");
    assert_eq!(read(&dir, "karaoke/id"), "old karaoke");
    assert_eq!(read(&dir, FAILED), "2.0.0");
    assert!(!dir.join(PENDING).exists() && !dir.join(STAGED).exists());
}

#[test]
fn a_marker_for_another_version_is_dropped() {
    let (env, dir) = install("3.0.0");
    pending(&env, "1.0.0", "2.0.0", vec![]);
    assert_eq!(first_step(&env, 0), Step::Continue);
    assert!(!dir.join(PENDING).exists() && !dir.join(FAILED).exists());
    assert_eq!(read(&dir, "tools/id"), "old tools");
}

#[test]
fn update_failed_blocks_only_its_version() {
    let (env, dir) = install("1.0.0");
    fs::write(dir.join(FAILED), "2.0.0\n").unwrap();
    assert_eq!(
        refusal(&env, "2.0.0"),
        Some((NodeUpdateState::Failed, None))
    );
    assert_eq!(refusal(&env, "2.0.1"), None);
    assert!(!dir.join(FAILED).exists(), "a different target clears it");
    assert_eq!(refusal(&env, "2.0.0"), None);
}

#[test]
fn preconditions_are_checked_before_any_download() {
    let (env, _) = install("1.0.0");
    let container = Env {
        container: true,
        ..env.clone()
    };
    assert_eq!(
        refusal(&container, "2.0.0"),
        Some((NodeUpdateState::Off, Some("container")))
    );
    let opted_out = Env {
        opted_out: true,
        ..env.clone()
    };
    assert_eq!(
        refusal(&opted_out, "2.0.0"),
        Some((NodeUpdateState::Off, Some("opted_out")))
    );
    let missing = Env {
        exe: scratch().join("gone/fliks-engine"),
        ..env
    };
    assert_eq!(
        refusal(&missing, "2.0.0"),
        Some((NodeUpdateState::Off, Some("not_writable")))
    );
}

#[test]
fn an_offer_is_ignored_unless_it_is_a_plain_other_version() {
    let (env, _) = install("1.0.0");
    let state = State::default();
    state.set_env(env);
    let offer = |v: &str| WorkerUpdate {
        version: v.into(),
        sha256: "0".repeat(64),
        tools_sha256: None,
        karaoke_sha256: None,
    };
    for v in ["1.0.0", "../2.0.0", "v2.0.0", "2.0"] {
        assert_eq!(state.accept(Some(&offer(v)), None), None, "{v}");
    }
    assert_eq!(
        state.accept(Some(&offer("2.0.0")), None),
        Some(offer("2.0.0"))
    );
    assert_eq!(
        state.accept(None, Some(UpdateUnavailable::NoArtefact)),
        None
    );
    let st = state.status().unwrap();
    assert_eq!(
        (st.state, st.reason.as_deref()),
        (NodeUpdateState::Unavailable, Some("no_artefact"))
    );
    assert_eq!(state.accept(None, None), None);
    assert_eq!(state.status(), None);
}

#[test]
fn the_swap_moves_the_executable_and_leaves_a_marker() {
    let (env, dir) = install("1.0.0");
    let stage = dir.join(STAGED);
    fs::create_dir(&stage).unwrap();
    fs::write(stage.join("fliks-engine"), "new binary").unwrap();
    let staged = Staged {
        version: "2.0.0".into(),
        exe: stage.join("fliks-engine"),
        parts: vec![WorkerPack::Tools],
    };
    swap(&env, &staged).unwrap();
    assert_eq!(read(&dir, "fliks-engine"), "new binary");
    assert_eq!(read(&dir, "fliks-engine.old"), "old binary");
    assert_eq!(
        read_pending(&env).unwrap(),
        Pending {
            from: "1.0.0".into(),
            to: "2.0.0".into(),
            staged: vec![WorkerPack::Tools],
            starts: vec![]
        }
    );
    assert_eq!(
        read(&dir, "tools/id"),
        "old tools",
        "directories move in the new process"
    );
}

#[test]
fn a_failed_move_puts_the_old_executable_back() {
    let (env, dir) = install("1.0.0");
    let staged = Staged {
        version: "2.0.0".into(),
        exe: dir.join(STAGED).join("fliks-engine"),
        parts: vec![],
    };
    assert!(swap(&env, &staged).is_err());
    assert_eq!(read(&dir, "fliks-engine"), "old binary");
    assert!(!dir.join("fliks-engine.old").exists() && !dir.join(PENDING).exists());
}

#[tokio::test]
async fn the_first_hello_of_the_new_binary_removes_the_old_files() {
    let (env, dir) = install("2.0.0");
    pending(&env, "1.0.0", "2.0.0", vec![]);
    assert_eq!(first_step(&env, 0), Step::Continue);
    fs::write(dir.join("fliks-engine.old"), "old binary").unwrap();
    let state = State::default();
    state.set_env(env);
    state.confirm().await;
    for gone in [
        "tools.old",
        "karaoke.old",
        "fliks-engine.old",
        PENDING,
        STAGED,
    ] {
        assert!(!dir.join(gone).exists(), "{gone}");
    }
    assert_eq!(read(&dir, "tools/id"), "new tools");
}

#[test]
fn an_unknown_executable_is_not_writable() {
    let (env, _) = install("1.0.0");
    let env = Env {
        exe: PathBuf::new(),
        ..env
    };
    assert_eq!(
        refusal(&env, "2.0.0"),
        Some((NodeUpdateState::Off, Some("not_writable")))
    );
}

#[test]
fn only_the_platforms_with_packs_report_them() {
    let (env, _) = install("1.0.0");
    assert_eq!(env.pack().len(), 2);
    for platform in ["linux-x64", "linux-arm64"] {
        let linux = Env {
            platform: Some(platform),
            ..env.clone()
        };
        assert!(linux.pack().is_empty(), "{platform}");
    }
    assert!(
        Env {
            platform: None,
            ..env
        }
        .pack()
        .is_empty()
    );
}

#[test]
fn a_start_without_a_marker_removes_a_stale_staging_directory() {
    let (env, dir) = install("2.0.0");
    fs::create_dir_all(dir.join(STAGED).join("tools")).unwrap();
    assert_eq!(first_step(&env, 0), Step::Continue);
    assert!(!dir.join(STAGED).exists());
    assert_eq!(read(&dir, "tools/id"), "old tools");
}

#[tokio::test]
async fn a_tar_that_runs_and_complains_is_the_archives_fault() {
    let d = scratch();
    fs::write(d.join("junk.tar.gz"), "not an archive").unwrap();
    let said = tar(&["-tf"], &d.join("junk.tar.gz"), None).await;
    assert!(matches!(said, Ok(Err(_))));
}
