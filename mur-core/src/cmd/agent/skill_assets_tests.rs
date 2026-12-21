//! Staged bundle install: all three dirs travel, reinstall replaces instead
//! of merging, a bad bundle or a failed swap leaves the previous install
//! untouched, and overlapping installs of one skill are serialized.

use super::*;
use std::fs;
use tempfile::tempdir;

/// Bundle at `dir` with all three asset dirs plus an unrelated sibling.
fn full_bundle(dir: &Path) -> PathBuf {
    for (rel, body) in [
        ("references/guide.md", "ref-v1"),
        ("scripts/nested/run.sh", "echo v1"),
        ("assets/logo.svg", "<svg/>"),
    ] {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }
    fs::write(dir.join("unrelated.txt"), "x").unwrap();
    let yaml = dir.join("skill.yaml");
    fs::write(&yaml, "name: t\n").unwrap();
    yaml
}

fn manifest(body: &str) -> SkillManifest {
    mur_common::skill::parse_canonical(&format!(
        "name: t\nversion: 1.0.0\npublisher: human:t\ndescription: test skill body\n\
         category: context\ncontent:\n  abstract: hi\n  context: {body}\n"
    ))
    .unwrap()
}

fn install(src_manifest: &Path, dest: &Path) -> Result<()> {
    install_bundle(src_manifest, dest, &manifest("v1"))
}

fn live_manifest(dest: &Path) -> String {
    fs::read_to_string(dest.join("skill.yaml")).unwrap()
}

/// No `.assets-*` scratch dir survives an install, successful or not.
fn assert_no_scratch(dest: &Path) {
    let Ok(rd) = fs::read_dir(dest) else { return };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        assert!(!n.starts_with(SCRATCH_PREFIX), "leftover scratch {n}");
    }
}

#[test]
fn copies_all_three_asset_dirs_and_nothing_else() {
    let tmp = tempdir().unwrap();
    let yaml = full_bundle(&tmp.path().join("src"));
    let dest = tmp.path().join("dest");

    install(&yaml, &dest).unwrap();

    assert_eq!(
        fs::read_to_string(dest.join("references/guide.md")).unwrap(),
        "ref-v1"
    );
    assert!(dest.join("scripts/nested/run.sh").is_file());
    assert_eq!(
        fs::read_to_string(dest.join("assets/logo.svg")).unwrap(),
        "<svg/>"
    );
    assert!(!dest.join("unrelated.txt").exists());
    assert!(live_manifest(&dest).contains("v1"));
    assert_no_scratch(&dest);
}

#[test]
fn reinstall_replaces_instead_of_merging() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("src");
    let yaml = full_bundle(&src);
    let dest = tmp.path().join("dest");
    install(&yaml, &dest).unwrap();

    // v2 drops scripts/ entirely and renames a reference.
    fs::remove_dir_all(src.join("scripts")).unwrap();
    fs::remove_file(src.join("references/guide.md")).unwrap();
    fs::write(src.join("references/guide-v2.md"), "ref-v2").unwrap();
    install(&yaml, &dest).unwrap();

    assert!(
        !dest.join("scripts").exists(),
        "dropped asset dir is removed"
    );
    assert!(
        !dest.join("references/guide.md").exists(),
        "stale file is removed"
    );
    assert!(dest.join("references/guide-v2.md").is_file());
    assert!(dest.join("assets/logo.svg").is_file());
}

#[cfg(unix)]
#[test]
fn symlinked_asset_root_is_refused_and_writes_nothing() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "s").unwrap();
    std::os::unix::fs::symlink(&outside, src.join("references")).unwrap();
    let yaml = src.join("skill.yaml");
    fs::write(&yaml, "name: t\n").unwrap();
    let dest = tmp.path().join("dest");

    assert!(install(&yaml, &dest).is_err());
    assert!(!dest.exists(), "a refused install creates nothing");
}

#[cfg(unix)]
#[test]
fn failed_reinstall_keeps_previous_assets() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("src");
    let yaml = full_bundle(&src);
    let dest = tmp.path().join("dest");
    install(&yaml, &dest).unwrap();

    // v2 plants a nested symlink: staging must fail before anything moves.
    fs::write(src.join("scripts/new.sh"), "echo v2").unwrap();
    std::os::unix::fs::symlink(tmp.path(), src.join("scripts/nested/escape")).unwrap();

    assert!(install_bundle(&yaml, &dest, &manifest("v2")).is_err());
    assert!(
        dest.join("scripts/nested/run.sh").is_file(),
        "old assets intact"
    );
    assert!(!dest.join("scripts/new.sh").exists(), "no partial v2 files");
    assert!(live_manifest(&dest).contains("v1"), "old manifest intact");
    assert_no_scratch(&dest);
}

/// Fail the swap at every step in turn: the live skill must come out
/// byte-for-byte the previous version each time (reviewer round 2, #1).
#[test]
fn failed_swap_rolls_back_manifest_and_every_asset_dir() {
    // v1 has 4 live entries (move-outs), v2 stages 3 (move-ins): 7 renames.
    for fail_at in 0..7 {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let yaml = full_bundle(&src);
        let dest = tmp.path().join("dest");
        install(&yaml, &dest).unwrap();

        fs::write(src.join("references/guide.md"), "ref-v2").unwrap();
        fs::remove_dir_all(src.join("assets")).unwrap();
        let mut calls = 0;
        let mut flaky = |step: SwapStep, a: &Path, b: &Path| {
            if step == SwapStep::Restore {
                return fs::rename(a, b);
            }
            calls += 1;
            if calls - 1 == fail_at {
                Err(std::io::Error::other("injected"))
            } else {
                fs::rename(a, b)
            }
        };
        let res = install_bundle_with(&yaml, &dest, &manifest("v2"), &mut flaky);

        assert!(res.is_err(), "fail_at={fail_at} must surface the error");
        assert!(live_manifest(&dest).contains("v1"), "fail_at={fail_at}");
        assert_eq!(
            fs::read_to_string(dest.join("references/guide.md")).unwrap(),
            "ref-v1",
            "fail_at={fail_at}"
        );
        assert!(
            dest.join("scripts/nested/run.sh").is_file(),
            "fail_at={fail_at}"
        );
        assert!(dest.join("assets/logo.svg").is_file(), "fail_at={fail_at}");
        assert_no_scratch(&dest);
    }
}

/// A first install whose swap fails leaves no half-created skill dir.
#[test]
fn failed_first_install_removes_created_dir() {
    let tmp = tempdir().unwrap();
    let yaml = full_bundle(&tmp.path().join("src"));
    let dest = tmp.path().join("skills/t");
    let mut always = |_: SwapStep, _: &Path, _: &Path| Err(std::io::Error::other("injected"));
    assert!(install_bundle_with(&yaml, &dest, &manifest("v1"), &mut always).is_err());
    assert!(!dest.exists());
}

/// Overlapping installs of one skill are serialized by the per-skill lock
/// (reviewer round 2, #2): the second waits for the first to release.
#[test]
fn concurrent_install_waits_for_the_lock() {
    let tmp = tempdir().unwrap();
    let yaml = full_bundle(&tmp.path().join("src"));
    let dest = tmp.path().join("skills/t");

    let guard = lock_skill(&dest).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let (y, d) = (yaml.clone(), dest.clone());
    let worker = std::thread::spawn(move || {
        let r = install(&y, &d);
        tx.send(()).unwrap();
        r
    });
    let held = std::time::Duration::from_millis(300);
    assert!(rx.recv_timeout(held).is_err(), "install ran while locked");
    assert!(!dest.join("skill.yaml").exists());

    drop(guard);
    worker.join().unwrap().unwrap();
    assert!(live_manifest(&dest).contains("v1"));
    assert_no_scratch(&dest);
}

/// A crashed earlier run's scratch dirs are swept under the lock.
#[test]
fn stale_scratch_from_a_crash_is_swept() {
    let tmp = tempdir().unwrap();
    let yaml = full_bundle(&tmp.path().join("src"));
    let dest = tmp.path().join("dest");
    let stale = ".assets-staging-12-00000000deadbeef";
    fs::create_dir_all(dest.join(stale).join("scripts")).unwrap();
    // Not ours: merely share the prefix, or are a backup (possibly the only
    // copy of an earlier version). The sweep must leave all of them.
    for keep in [
        ".assets-notes",
        ".assets-staging",
        ".assets-backup-12-00000000deadbeef",
    ] {
        fs::create_dir_all(dest.join(keep)).unwrap();
    }
    fs::write(dest.join(".assets-custom.txt"), "mine").unwrap();

    install(&yaml, &dest).unwrap();

    assert!(!dest.join(stale).exists(), "stale staging swept");
    for keep in [
        ".assets-notes",
        ".assets-staging",
        ".assets-backup-12-00000000deadbeef",
        ".assets-custom.txt",
    ] {
        assert!(dest.join(keep).exists(), "{keep} must survive the sweep");
    }
}

/// A non-directory that happens to carry a staging name is not ours to
/// delete (reviewer round 4, low): the sweep only removes directories.
#[test]
fn sweep_leaves_non_directory_with_staging_name() {
    let tmp = tempdir().unwrap();
    let yaml = full_bundle(&tmp.path().join("src"));
    let dest = tmp.path().join("dest");
    fs::create_dir_all(&dest).unwrap();
    let file = ".assets-staging-12-00000000deadbeef";
    fs::write(dest.join(file), "not a dir").unwrap();
    #[cfg(unix)]
    let link = ".assets-staging-13-00000000deadbeef";
    #[cfg(unix)]
    std::os::unix::fs::symlink(tmp.path().join("src"), dest.join(link)).unwrap();

    install(&yaml, &dest).unwrap();

    assert_eq!(fs::read_to_string(dest.join(file)).unwrap(), "not a dir");
    #[cfg(unix)]
    assert!(
        fs::symlink_metadata(dest.join(link))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn scratch_name_matching_is_exact() {
    let staging = scratch_name(STAGING_KIND);
    assert!(is_scratch_name(&staging, STAGING_KIND));
    assert!(!is_scratch_name(&staging, BACKUP_KIND));
    for other in [
        ".assets-staging",
        ".assets-staging-",
        ".assets-staging-1-xyz",
        ".assets-staging-a-0000000000000000",
        ".assets-staging-1-00000000000000000",
        ".assets-notes",
    ] {
        assert!(!is_scratch_name(other, STAGING_KIND), "{other}");
    }
}

/// Swap fails AND a restore fails (reviewer round 3, #1): the backup is the
/// only copy left, so it must survive cleanup, be named in the error, and
/// still hold the original data after a later successful install.
#[test]
fn unrecovered_rollback_keeps_backup_across_later_installs() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("src");
    let yaml = full_bundle(&src);
    let dest = tmp.path().join("dest");
    install(&yaml, &dest).unwrap();

    let mut flaky = |step: SwapStep, a: &Path, b: &Path| {
        let failing = match step {
            SwapStep::MoveIn => true,
            SwapStep::Restore => a.ends_with("scripts"),
            SwapStep::MoveOut => false,
        };
        if failing {
            Err(std::io::Error::other("injected"))
        } else {
            fs::rename(a, b)
        }
    };
    let err = install_bundle_with(&yaml, &dest, &manifest("v2"), &mut flaky).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("rollback was incomplete"), "{msg}");
    // Only the entry that failed to restore is still in the backup; the
    // message must say so instead of claiming the whole version is there.
    assert!(msg.contains("not restored: scripts"), "{msg}");
    assert!(!msg.contains("previous version is preserved"), "{msg}");

    let backup = fs::read_dir(&dest)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| is_scratch_name(&p.file_name().unwrap().to_string_lossy(), BACKUP_KIND))
        .expect("backup survives cleanup");
    assert!(
        msg.contains(&backup.display().to_string()),
        "error names {backup:?}"
    );
    let original = backup.join("scripts/nested/run.sh");
    assert_eq!(fs::read_to_string(&original).unwrap(), "echo v1");
    // The entries that DID restore are back in place.
    assert!(live_manifest(&dest).contains("v1"));
    assert!(dest.join("references/guide.md").is_file());

    // A later install must not sweep the unresolved backup away.
    install(&yaml, &dest).unwrap();
    assert_eq!(fs::read_to_string(&original).unwrap(), "echo v1");
}

/// Only NotFound means "absent" (reviewer round 3, #2).
#[cfg(unix)]
#[test]
fn live_exists_surfaces_non_notfound_errors() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("d");
    fs::create_dir_all(&dir).unwrap();
    assert!(!live_exists(&dir.join("missing")).unwrap());
    fs::write(dir.join("present"), "x").unwrap();
    assert!(live_exists(&dir.join("present")).unwrap());

    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
    let res = live_exists(&dir.join("present"));
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    // Root ignores mode bits; there the probe legitimately succeeds.
    if !nix_is_root() {
        assert!(res.is_err(), "EACCES must not read as absent");
    }
}

#[cfg(unix)]
fn nix_is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[test]
fn bare_file_name_means_current_dir() {
    assert_eq!(bundle_src_dir(Path::new("skill.yaml")), PathBuf::from("."));
    assert_eq!(
        bundle_src_dir(Path::new("/a/b/skill.yaml")),
        PathBuf::from("/a/b")
    );
}

#[test]
fn local_asset_dirs_lists_only_present_dirs() {
    let tmp = tempdir().unwrap();
    let dest = tmp.path().join("dest");
    assert!(local_asset_dirs(&dest).unwrap().is_empty(), "absent dir");
    fs::create_dir_all(dest.join("references")).unwrap();
    fs::create_dir_all(dest.join("assets")).unwrap();
    fs::write(dest.join("skill.yaml"), "x").unwrap();
    assert_eq!(
        local_asset_dirs(&dest).unwrap(),
        vec!["references", "assets"]
    );
}

#[test]
fn refuse_asset_loss_names_the_dirs_and_the_flag() {
    let tmp = tempdir().unwrap();
    let dest = tmp.path().join("dest");
    fs::create_dir_all(dest.join("scripts")).unwrap();

    let err = refuse_asset_loss("t", &dest, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("scripts/"), "{err}");
    assert!(err.contains("--yes"), "{err}");
    refuse_asset_loss("t", &dest, true).unwrap();
    refuse_asset_loss("t", &tmp.path().join("none"), false).unwrap();
}

#[test]
fn manifest_only_install_removes_every_asset_dir() {
    let tmp = tempdir().unwrap();
    let yaml = full_bundle(&tmp.path().join("src"));
    let dest = tmp.path().join("dest");
    install(&yaml, &dest).unwrap();
    fs::write(dest.join("skill.lock"), "keep").unwrap();

    install_manifest_only("t", &dest, &manifest("v2"), AssetLossPolicy::Allow).unwrap();

    for asset in BUNDLE_ASSET_DIRS {
        assert!(!dest.join(asset).exists(), "{asset} survived");
    }
    assert!(live_manifest(&dest).contains("v2"));
    assert!(
        dest.join("skill.lock").is_file(),
        "non-bundle files are untouched"
    );
    assert_no_scratch(&dest);
}

/// Review of #2998, blocker: a caller's early check can pass on an empty dir
/// and a local install can land assets before the registry write takes the
/// lock. The manifest-only install must re-check under the lock and refuse.
#[test]
fn manifest_only_rechecks_under_the_lock() {
    let tmp = tempdir().unwrap();
    let yaml = full_bundle(&tmp.path().join("src"));
    let dest = tmp.path().join("dest");
    refuse_asset_loss("t", &dest, false).unwrap(); // the early check passes
    install(&yaml, &dest).unwrap(); // a local install wins the lock first

    let err = install_manifest_only("t", &dest, &manifest("v2"), AssetLossPolicy::Refuse)
        .unwrap_err()
        .to_string();

    assert!(err.contains("scripts/") && err.contains("--yes"), "{err}");
    assert!(dest.join("scripts/nested/run.sh").is_file(), "assets kept");
    assert!(live_manifest(&dest).contains("v1"), "manifest kept");
    assert_no_scratch(&dest);
}

/// Review of #2998, round 2: the asset check must run *after* the lock is
/// held, not merely twice. The injected lock step lands a local install
/// while this install "waits" for the lock, then takes the real lock; a
/// check placed before the lock would have seen an empty dir and deleted
/// the freshly installed assets.
#[test]
fn manifest_only_checks_after_acquiring_the_lock() {
    let tmp = tempdir().unwrap();
    let yaml = full_bundle(&tmp.path().join("src"));
    let dest = tmp.path().join("dest");
    let mut landed = false;
    let mut acquire = |dir: &Path| {
        install(&yaml, dir).unwrap(); // a local install wins the lock first
        landed = true;
        lock_skill(dir)
    };

    let err = install_manifest_only_locking(
        "t",
        &dest,
        &manifest("v2"),
        AssetLossPolicy::Refuse,
        &mut |_, a, b| fs::rename(a, b),
        &mut acquire,
    )
    .unwrap_err()
    .to_string();

    assert!(landed);
    assert!(err.contains("scripts/") && err.contains("--yes"), "{err}");
    assert!(dest.join("scripts/nested/run.sh").is_file(), "assets kept");
    assert!(live_manifest(&dest).contains("v1"), "manifest kept");
    assert_no_scratch(&dest);
}

#[test]
fn manifest_only_refuse_still_installs_where_nothing_is_lost() {
    let tmp = tempdir().unwrap();
    let dest = tmp.path().join("dest");
    install_manifest_only("t", &dest, &manifest("v1"), AssetLossPolicy::Refuse).unwrap();
    install_manifest_only("t", &dest, &manifest("v2"), AssetLossPolicy::Refuse).unwrap();
    assert!(live_manifest(&dest).contains("v2"));
}

/// A failed manifest-only swap — while moving the old install aside, or
/// while moving the new manifest in — restores the whole previous bundle.
#[test]
fn manifest_only_failed_swap_restores_the_previous_bundle() {
    for fail_at in [SwapStep::MoveOut, SwapStep::MoveIn] {
        let tmp = tempdir().unwrap();
        let yaml = full_bundle(&tmp.path().join("src"));
        let dest = tmp.path().join("dest");
        install(&yaml, &dest).unwrap();

        // MoveOut fails on `scripts`, after skill.yaml and references/ moved.
        let mut flaky = |step: SwapStep, a: &Path, b: &Path| {
            let failing = step == fail_at && (step != SwapStep::MoveOut || a.ends_with("scripts"));
            if failing {
                Err(std::io::Error::other("injected"))
            } else {
                fs::rename(a, b)
            }
        };
        let err = install_manifest_only_with(
            "t",
            &dest,
            &manifest("v2"),
            AssetLossPolicy::Allow,
            &mut flaky,
        )
        .unwrap_err();

        let msg = format!("{err:#}");
        assert!(msg.contains("rolled back"), "{fail_at:?}: {msg}");
        assert!(live_manifest(&dest).contains("v1"), "{fail_at:?}");
        assert!(dest.join("references/guide.md").is_file(), "{fail_at:?}");
        assert!(dest.join("scripts/nested/run.sh").is_file(), "{fail_at:?}");
        assert!(dest.join("assets/logo.svg").is_file(), "{fail_at:?}");
        assert_no_scratch(&dest);
    }
}

/// A rollback that itself fails leaves the unrestored entry in the backup
/// and names it, exactly as a bundle install does.
#[test]
fn manifest_only_unrecovered_rollback_keeps_the_backup() {
    let tmp = tempdir().unwrap();
    let yaml = full_bundle(&tmp.path().join("src"));
    let dest = tmp.path().join("dest");
    install(&yaml, &dest).unwrap();

    let mut flaky = |step: SwapStep, a: &Path, b: &Path| {
        let failing = match step {
            SwapStep::MoveIn => true,
            SwapStep::Restore => a.ends_with("scripts"),
            SwapStep::MoveOut => false,
        };
        if failing {
            Err(std::io::Error::other("injected"))
        } else {
            fs::rename(a, b)
        }
    };
    let err = install_manifest_only_with(
        "t",
        &dest,
        &manifest("v2"),
        AssetLossPolicy::Allow,
        &mut flaky,
    )
    .unwrap_err();

    let msg = format!("{err:#}");
    assert!(msg.contains("not restored: scripts"), "{msg}");
    let backup = fs::read_dir(&dest)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| is_scratch_name(&p.file_name().unwrap().to_string_lossy(), BACKUP_KIND))
        .expect("backup survives cleanup");
    assert_eq!(
        fs::read_to_string(backup.join("scripts/nested/run.sh")).unwrap(),
        "echo v1"
    );
    assert!(live_manifest(&dest).contains("v1"));
}
