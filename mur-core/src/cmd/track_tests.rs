use super::*;
use mur_track::{TreeClone, TurnTrack};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn repo() -> (tempfile::TempDir, PathBuf) {
    mur_track::turn::occupancy_testing::ignore_opaque_processes();
    let td = tempfile::tempdir().unwrap();
    git(td.path(), &["init", "-q"]);
    std::fs::write(td.path().join("a.txt"), "a").unwrap();
    git(td.path(), &["add", "."]);
    git(td.path(), &["commit", "-q", "-m", "init"]);
    let root = mur_track::turn::canonicalize(td.path()).unwrap();
    (td, root)
}

fn opts(dry_run: bool) -> PruneOpts {
    PruneOpts {
        dry_run,
        grace: Duration::ZERO,
        grace_arg: None,
        json: true,
        ignore_opaque: Vec::new(),
    }
}

fn run_json(home: &Path, dir: &Path, dry_run: bool) -> serde_json::Value {
    let mut buf = Vec::new();
    prune(home, dir, &opts(dry_run), &mut buf).unwrap();
    serde_json::from_slice(&buf).unwrap()
}

#[test]
fn dry_run_lists_but_keeps_the_track() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    let t = TurnTrack::create(&p, "turn-kept", TreeClone::Copy).unwrap();
    t.release().unwrap();
    let rows = run_json(home.path(), &p, true);
    assert_eq!(rows[0]["name"], "turn-kept");
    assert_eq!(rows[0]["reason"], "released");
    assert_eq!(rows[0]["status"], "would_reclaim");
    assert!(t.path().exists(), "dry run must not touch the track");
    assert!(!patch_dir(home.path(), &p).exists());
}

#[test]
fn prune_saves_patch_then_removes_released_track() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    let t = TurnTrack::create(&p, "turn-kept", TreeClone::Copy).unwrap();
    std::fs::write(t.path().join("a.txt"), "edited").unwrap();
    t.release().unwrap();
    let track_path = t.path().to_path_buf();
    drop(t);

    let rows = run_json(home.path(), &p, false);
    assert_eq!(rows[0]["status"], "reclaimed");
    assert!(!track_path.exists());
    let patch = PathBuf::from(rows[0]["patch"].as_str().unwrap());
    assert!(patch.starts_with(patch_dir(home.path(), &p)));
    assert!(std::fs::read_to_string(patch).unwrap().contains("edited"));
}

#[test]
fn a_live_sessions_track_is_never_pruned() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    // Owned by this (live) process and not released.
    let live = TurnTrack::create(&p, "turn-live", TreeClone::Copy).unwrap();
    let rows = run_json(home.path(), &p, false);
    assert_eq!(rows.as_array().unwrap().len(), 0);
    assert!(live.path().exists());
}

#[test]
fn prune_from_inside_a_track_sweeps_the_main_project() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    let live = TurnTrack::create(&p, "turn-live", TreeClone::Copy).unwrap();
    let kept = TurnTrack::create(&p, "turn-kept", TreeClone::Copy).unwrap();
    kept.release().unwrap();
    let rows = run_json(home.path(), live.path(), true);
    let names: Vec<_> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["turn-kept"]);
}

/// An ordinary linked checkout is a project in its own right: its tracks
/// live under its own `.worktrees/`, and prune sweeps those — not the main
/// checkout's.
#[test]
fn prune_in_a_linked_checkout_sweeps_its_own_tracks() {
    let (td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    let main_kept = TurnTrack::create(&p, "turn-main", TreeClone::Copy).unwrap();
    main_kept.release().unwrap();
    let linked = td.path().join("linked");
    git(
        &p,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().unwrap(),
        ],
    );
    let linked = mur_track::turn::canonicalize(&linked).unwrap();
    let own = TurnTrack::create(&linked, "turn-own", TreeClone::Copy).unwrap();
    own.release().unwrap();

    assert_eq!(
        mur_track::turn::reclaim::project_root(&linked).unwrap(),
        linked
    );
    assert_eq!(
        mur_track::turn::reclaim::project_root(own.path()).unwrap(),
        linked
    );
    let rows = run_json(home.path(), &linked, false);
    let names: Vec<_> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["turn-own"]);
    assert!(!own.path().exists());
    assert!(main_kept.path().exists(), "main checkout's track untouched");
}

/// Two repositories with the same checkout name get separate patch dirs,
/// so neither salvage can land on the other's.
#[test]
fn same_basename_repos_get_distinct_patch_dirs() {
    let home = tempfile::tempdir().unwrap();
    let a = Path::new("/work/client/app");
    let b = Path::new("/work/server/app");
    assert_ne!(patch_dir(home.path(), a), patch_dir(home.path(), b));
    assert_eq!(patch_dir(home.path(), a), patch_dir(home.path(), a));
    let name = patch_dir(home.path(), a);
    assert!(
        name.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("app-")
    );
}

/// Pruning a reused track name keeps the earlier salvage beside the new one.
#[test]
fn prune_keeps_an_earlier_patch_of_the_same_track_name() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    let dir = patch_dir(home.path(), &p);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("turn-x.patch"), "earlier").unwrap();
    let t = TurnTrack::create(&p, "turn-x", TreeClone::Copy).unwrap();
    std::fs::write(t.path().join("a.txt"), "edited").unwrap();
    t.release().unwrap();
    let rows = run_json(home.path(), &p, false);
    let patch = PathBuf::from(rows[0]["patch"].as_str().unwrap());
    assert_eq!(patch, dir.join("turn-x-2.patch"));
    assert_eq!(
        std::fs::read_to_string(dir.join("turn-x.patch")).unwrap(),
        "earlier"
    );
}

#[test]
fn empty_diff_reports_no_patch() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    let t = TurnTrack::create(&p, "turn-clean", TreeClone::Copy).unwrap();
    t.release().unwrap();
    let rows = run_json(home.path(), &p, false);
    assert_eq!(rows[0]["status"], "reclaimed");
    assert!(rows[0].get("patch").is_none());
}

/// A bare repository has no checkout to hold `.worktrees/`. (A plain temp
/// dir is no test of "not a repo": it may sit inside one, e.g. `~/.mur`.)
#[test]
fn bare_repo_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "--bare"]);
    let home = tempfile::tempdir().unwrap();
    let mut buf = Vec::new();
    let err = prune(home.path(), dir.path(), &opts(true), &mut buf).unwrap_err();
    assert!(format!("{err:#}").contains("bare"), "{err:#}");
}

#[test]
fn grace_parses_units_and_rejects_junk() {
    assert_eq!(parse_grace("0").unwrap(), Duration::ZERO);
    assert_eq!(parse_grace("10m").unwrap(), Duration::from_secs(600));
    assert!(parse_grace("soon").is_err());
}

#[test]
fn configured_grace_defaults_without_config() {
    let home = tempfile::tempdir().unwrap();
    let want = mur_common::config::TURN_TRACK_DEFAULT_STALE_GRACE_MINS * 60;
    assert_eq!(configured_grace(home.path()), Duration::from_secs(want));
}

fn blinded_release_by(
    p: &Path,
    blamed: Vec<mur_track::turn::reclaim::OpaqueProcess>,
    failed: bool,
) -> PathBuf {
    let t = TurnTrack::create(p, "turn-blind", TreeClone::Copy).unwrap();
    t.release().unwrap();
    let path = t.path().to_path_buf();
    drop(t);
    mur_track::turn::occupancy_testing::pretend_scan_blind(blamed, failed);
    path
}

fn blinded_release(p: &Path) -> PathBuf {
    blinded_release_by(
        p,
        vec![mur_track::turn::reclaim::OpaqueProcess {
            pid: 18076,
            name: Some("login".into()),
            token: Some(format!("{:x}", 1)),
        }],
        false,
    )
}

/// #2723: a track kept only because the process scan was blind is reported
/// as blocked, with the processes to blame, never as "no stale tracks".
#[test]
fn blind_scan_says_why_it_kept_tracks() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    let path = blinded_release(&p);

    let mut buf = Vec::new();
    let text = PruneOpts {
        json: false,
        ..opts(false)
    };
    prune(home.path(), &p, &text, &mut buf).unwrap();
    let text = String::from_utf8(buf).unwrap();
    assert!(!text.contains("No stale turn tracks"), "{text}");
    assert!(text.contains("Kept 1 stale turn track(s)"), "{text}");
    assert!(text.contains("18076 login"), "{text}");
    assert!(text.contains("may belong to you"), "{text}");
    assert!(!text.contains("of yours"), "{text}");
    assert!(text.contains("turn-blind"), "{text}");
    assert!(path.exists());

    let rows = run_json(home.path(), &p, false);
    assert_eq!(rows[0]["status"], "blocked");
    assert_eq!(rows[0]["reason"], "released");
    assert_eq!(rows[0]["blocked_by"][0]["pid"], 18076);
    assert_eq!(rows[0]["blocked_by"][0]["name"], "login");
    assert_eq!(rows[0]["scan_failed"], false);
    assert!(path.exists());
}

/// #2723: when the scan failed but no process could be named, the report
/// still says the scan was incomplete and promises nothing about exits.
#[test]
fn blind_scan_without_named_processes_still_says_so() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    let path = blinded_release_by(&p, Vec::new(), true);

    let mut buf = Vec::new();
    let text = PruneOpts {
        json: false,
        ..opts(false)
    };
    prune(home.path(), &p, &text, &mut buf).unwrap();
    let text = String::from_utf8(buf).unwrap();
    assert!(!text.contains("No stale turn tracks"), "{text}");
    assert!(text.contains("Kept 1 stale turn track(s)"), "{text}");
    assert!(
        text.contains("The process list, or a process in it, could not be read."),
        "{text}"
    );
    assert!(!text.contains("those processes"), "{text}");
    assert!(
        text.contains("tracks still in use stay protected"),
        "{text}"
    );
    assert!(path.exists());
}

/// Review on #2725: a scan blinded by an opaque process *and* a read
/// failure names the process and still reports the failure, in text and
/// JSON.
#[test]
fn blind_scan_reports_both_causes() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    let path = blinded_release_by(
        &p,
        vec![mur_track::turn::reclaim::OpaqueProcess {
            pid: 18076,
            name: Some("login".into()),
            token: Some(format!("{:x}", 1)),
        }],
        true,
    );

    let mut buf = Vec::new();
    let text = PruneOpts {
        json: false,
        ..opts(false)
    };
    prune(home.path(), &p, &text, &mut buf).unwrap();
    let text = String::from_utf8(buf).unwrap();
    assert!(text.contains("18076 login"), "{text}");
    assert!(
        text.contains("The process list, or a process in it, could not be read."),
        "{text}"
    );

    let rows = run_json(home.path(), &p, false);
    assert_eq!(rows[0]["blocked_by"][0]["pid"], 18076);
    assert_eq!(rows[0]["scan_failed"], true);
    assert!(path.exists());
}

/// Review on #2725: an incomplete scan that names no process and flags no
/// failure is still reported as a failed read, never as nothing to do.
#[test]
fn blind_scan_blaming_nothing_reports_a_failed_read() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    let path = blinded_release_by(&p, Vec::new(), false);

    let mut buf = Vec::new();
    let text = PruneOpts {
        json: false,
        ..opts(false)
    };
    prune(home.path(), &p, &text, &mut buf).unwrap();
    let text = String::from_utf8(buf).unwrap();
    assert!(!text.contains("No stale turn tracks"), "{text}");
    assert!(
        text.contains("The process list, or a process in it, could not be read."),
        "{text}"
    );
    assert!(!text.contains("refused inspection"), "{text}");
    assert!(path.exists());

    let rows = run_json(home.path(), &p, false);
    assert_eq!(rows[0]["status"], "blocked");
    assert_eq!(rows[0]["scan_failed"], true);
    assert!(path.exists());
}

/// #2723: the blocked report ends with the exact `--ignore-opaque` command,
/// and running it reclaims the track it was keeping.
#[test]
fn ignore_opaque_reclaims_what_the_blind_scan_kept() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    let path = blinded_release(&p);

    let mut buf = Vec::new();
    let text = PruneOpts {
        json: false,
        ..opts(false)
    };
    prune(home.path(), &p, &text, &mut buf).unwrap();
    let text = String::from_utf8(buf).unwrap();
    let hint = format!(
        "mur track prune --project {} --ignore-opaque 18076:1",
        shell_words::quote(&p.to_string_lossy())
    );
    assert!(text.contains(&hint), "{text}");
    assert!(path.exists());

    let vouched = PruneOpts {
        ignore_opaque: vec!["18076:1".parse().unwrap()],
        ..opts(false)
    };
    let mut buf = Vec::new();
    prune(home.path(), &p, &vouched, &mut buf).unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(rows[0]["status"], "reclaimed", "{rows}");
    assert!(!path.exists());
}

/// A read failure cannot be vouched away, so the hint is not offered.
#[test]
fn no_ignore_hint_when_the_read_failed() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    blinded_release_by(
        &p,
        vec![mur_track::turn::reclaim::OpaqueProcess {
            pid: 18076,
            name: None,
            token: Some(format!("{:x}", 1)),
        }],
        true,
    );
    let mut buf = Vec::new();
    let text = PruneOpts {
        json: false,
        ..opts(false)
    };
    prune(home.path(), &p, &text, &mut buf).unwrap();
    let text = String::from_utf8(buf).unwrap();
    assert!(!text.contains("--ignore-opaque"), "{text}");
}

#[test]
fn ignore_opaque_parses_list_and_repeats() {
    use clap::Parser;
    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        a: TrackAction,
    }
    let Cli {
        a: TrackAction::Prune { ignore_opaque, .. },
    } = Cli::try_parse_from([
        "t",
        "prune",
        "--ignore-opaque",
        "1:a,2:b",
        "--ignore-opaque",
        "3:c",
    ])
    .unwrap();
    let shown: Vec<String> = ignore_opaque.iter().map(ToString::to_string).collect();
    assert_eq!(shown, ["1:a", "2:b", "3:c"]);
    // A bare pid, the old form, is refused: it names no one process.
    assert!(Cli::try_parse_from(["t", "prune", "--ignore-opaque", "1"]).is_err());
}

fn login() -> OpaqueProcess {
    OpaqueProcess {
        pid: 18076,
        name: Some("login".into()),
        token: Some(format!("{:x}", 1)),
    }
}

/// Review on #2727: the hint names the project that was swept, quoted for
/// the shell, so pasting it from another directory sweeps the same repo.
#[test]
fn ignore_hint_quotes_the_project() {
    let hint = ignore_hint(
        Path::new("/tmp/my project's repo"),
        &[login()],
        &[],
        &opts(false),
    );
    let argv = shell_words::split(&hint).unwrap();
    assert_eq!(
        argv,
        [
            "mur",
            "track",
            "prune",
            "--project",
            "/tmp/my project's repo",
            "--ignore-opaque",
            "18076:1"
        ]
    );
}

/// Review on #2727: a hint printed by a dry run stays a dry run, and an
/// explicit `--grace` is kept.
#[test]
fn ignore_hint_keeps_dry_run_and_grace() {
    let o = PruneOpts {
        grace_arg: Some("10m".into()),
        ..opts(true)
    };
    let hint = ignore_hint(Path::new("/r"), &[login()], &[], &o);
    let argv = shell_words::split(&hint).unwrap();
    assert!(argv.contains(&"--dry-run".to_owned()), "{hint}");
    let g = argv.iter().position(|a| a == "--grace").unwrap();
    assert_eq!(argv[g + 1], "10m");
}

/// A rerun that is still blocked keeps what was already vouched for.
#[test]
fn ignore_hint_keeps_earlier_vouches() {
    let other = OpaqueProcess {
        pid: 7,
        name: None,
        token: Some(format!("{:x}", 3)),
    };
    let hint = ignore_hint(Path::new("/r"), &[other], &[login()], &opts(false));
    assert!(hint.ends_with("--ignore-opaque 18076:1,7:3"), "{hint}");
}

/// Review on #2727: an `--ignore-opaque` pid is checked even when there is
/// nothing to prune.
#[test]
fn ignore_opaque_rejects_an_unlisted_pid_with_nothing_to_prune() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    mur_track::turn::occupancy_testing::pretend_scan_blind(vec![login()], false);
    let o = PruneOpts {
        ignore_opaque: vec!["9999:1".parse().unwrap()],
        ..opts(false)
    };
    let err = prune(home.path(), &p, &o, &mut Vec::new()).unwrap_err();
    assert!(format!("{err:#}").contains("pid 9999"), "{err:#}");
}

/// Review on #2727: the report prints each process's token, and a process
/// with none is marked unignorable and gets no hint (it would be refused).
#[test]
fn report_prints_tokens_and_no_hint_without_one() {
    let (_td, p) = repo();
    let home = tempfile::tempdir().unwrap();
    blinded_release_by(
        &p,
        vec![
            login(),
            OpaqueProcess {
                pid: 7,
                name: None,
                token: None,
            },
        ],
        false,
    );
    let mut buf = Vec::new();
    let text = PruneOpts {
        json: false,
        ..opts(false)
    };
    prune(home.path(), &p, &text, &mut buf).unwrap();
    let text = String::from_utf8(buf).unwrap();
    assert!(text.contains("18076 login (token 1)"), "{text}");
    assert!(text.contains("7 (no token: cannot be ignored)"), "{text}");
    assert!(!text.contains("--ignore-opaque"), "{text}");
    let rows = run_json(home.path(), &p, false);
    assert_eq!(rows[0]["blocked_by"][0]["token"], "1");
}
