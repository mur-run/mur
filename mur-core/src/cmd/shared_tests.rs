use super::*;

const DAY: Duration = Duration::from_secs(86_400);
const RETENTION: Duration = Duration::from_secs(7 * 86_400);

fn home() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// `filetime`, not `File::set_modified`: Windows refuses to change a
/// timestamp through a read-only handle and cannot `File::open` a directory.
fn age(path: &Path, by: Duration) {
    let t = filetime::FileTime::from_system_time(SystemTime::now() - by);
    filetime::set_file_mtime(path, t).unwrap();
}

/// `shared/<agent>/<run>/<file>`, with the file (and run dir) aged by `by`.
fn run_with_file(home: &Path, agent: &str, run: &str, file: &str, by: Duration) -> PathBuf {
    let dir = mur_common::paths::agent_shared_dir(home, agent).join(run);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join(file);
    std::fs::write(&f, "x").unwrap();
    age(&f, by);
    age(&dir, by);
    dir
}

fn names(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .map(|r| format!("{}/{}", r.agent, r.run))
        .collect()
}

#[test]
fn an_old_run_is_deleted_whole_and_the_agent_dir_stays() {
    let h = home();
    let old = run_with_file(h.path(), "pm", "r1", "a.md", 30 * DAY);
    std::fs::create_dir_all(old.join("sub/deeper")).unwrap();
    std::fs::write(old.join("sub/deeper/b.md"), "y").unwrap();
    age(&old.join("sub/deeper/b.md"), 30 * DAY);
    age(&old.join("sub/deeper"), 30 * DAY);
    age(&old.join("sub"), 30 * DAY);
    age(&old, 30 * DAY);

    let rows = sweep(h.path(), RETENTION, false, None);
    assert_eq!(names(&rows), ["pm/r1"]);
    assert_eq!(rows[0].status, Status::Deleted);
    assert!(!old.exists(), "the whole run goes");
    assert!(
        mur_common::paths::agent_shared_dir(h.path(), "pm").is_dir(),
        "the shared/<agent>/ level is never deleted"
    );
    assert!(mur_common::paths::shared_dir(h.path()).is_dir());
}

/// The newest mtime anywhere in the tree decides: a run still being written
/// keeps its old files.
#[test]
fn an_active_run_is_kept_even_if_most_of_it_is_old() {
    let h = home();
    let run = run_with_file(h.path(), "pm", "live", "old.md", 30 * DAY);
    let fresh = run.join("deep/new.md");
    std::fs::create_dir_all(fresh.parent().unwrap()).unwrap();
    std::fs::write(&fresh, "now").unwrap();
    age(&run, 30 * DAY);

    assert!(sweep(h.path(), RETENTION, false, None).is_empty());
    assert!(run.join("old.md").exists(), "no partial deletion");
    assert!(fresh.exists());
}

#[test]
fn dry_run_deletes_nothing_but_reports_the_same_runs() {
    let h = home();
    let old = run_with_file(h.path(), "pm", "r1", "a.md", 30 * DAY);
    run_with_file(h.path(), "pm", "r2", "a.md", Duration::ZERO);

    let rows = sweep(h.path(), RETENTION, true, None);
    assert_eq!(names(&rows), ["pm/r1"]);
    assert_eq!(rows[0].status, Status::WouldDelete);
    assert!(old.join("a.md").exists());
    let real = sweep(h.path(), RETENTION, false, None);
    assert_eq!(
        names(&real),
        names(&rows),
        "dry-run lists what a real run deletes"
    );
}

/// Deletion is per run: a stale run goes, a fresh sibling stays.
#[test]
fn only_the_stale_runs_are_deleted() {
    let h = home();
    run_with_file(h.path(), "pm", "old", "a", 10 * DAY);
    let keep = run_with_file(h.path(), "pm", "new", "a", DAY);
    let rows = sweep(h.path(), RETENTION, false, None);
    assert_eq!(names(&rows), ["pm/old"]);
    assert!(keep.exists());
}

#[test]
fn the_agent_filter_limits_the_sweep() {
    let h = home();
    run_with_file(h.path(), "pm", "r", "a", 30 * DAY);
    let other = run_with_file(h.path(), "dev", "r", "a", 30 * DAY);
    let rows = sweep(h.path(), RETENTION, false, Some("pm"));
    assert_eq!(names(&rows), ["pm/r"]);
    assert!(other.exists());
}

#[test]
fn a_shorter_window_catches_more() {
    let h = home();
    run_with_file(h.path(), "pm", "r", "a", 2 * DAY);
    assert!(sweep(h.path(), RETENTION, true, None).is_empty());
    assert_eq!(sweep(h.path(), DAY, true, None).len(), 1);
}

/// Loose files and symlinks at the run level are not runs: reported but left
/// alone, and a symlink is never followed (it could aim the deletion anywhere).
#[cfg(unix)]
#[test]
fn symlinks_and_loose_files_are_never_followed_or_deleted() {
    let h = home();
    let outside = h.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("precious"), "p").unwrap();
    age(&outside.join("precious"), 30 * DAY);
    age(&outside, 30 * DAY);

    let agent = mur_common::paths::agent_shared_dir(h.path(), "pm");
    std::fs::create_dir_all(&agent).unwrap();
    std::os::unix::fs::symlink(&outside, agent.join("link-run")).unwrap();
    std::fs::write(agent.join("loose.md"), "l").unwrap();
    age(&agent.join("loose.md"), 30 * DAY);
    // A symlinked agent dir is skipped too.
    std::os::unix::fs::symlink(
        &outside,
        mur_common::paths::shared_dir(h.path()).join("evil"),
    )
    .unwrap();

    // Reported as kept-and-unswept, never deleted, never followed. The
    // symlinked agent dir (`evil`) is not an agent dir at all: no row.
    let rows = sweep(h.path(), RETENTION, false, None);
    assert_eq!(names(&rows), ["pm/link-run", "pm/loose.md"]);
    assert!(rows.iter().all(|r| r.status == Status::Undetermined));
    assert!(outside.join("precious").exists());
    assert!(agent.join("loose.md").exists());
}

/// A link inside an otherwise stale run counts by its own (fresh) mtime, so
/// the run is kept and the link target is never touched.
#[cfg(unix)]
#[test]
fn a_fresh_symlink_keeps_its_run_and_its_target_untouched() {
    let h = home();
    let outside = h.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("precious"), "p").unwrap();
    let run = run_with_file(h.path(), "pm", "r", "a", 30 * DAY);
    std::os::unix::fs::symlink(&outside, run.join("l")).unwrap();
    // The link itself is fresh by its own mtime; age it by rewriting nothing:
    // a fresh link keeps the run alive, which is the safe direction.
    assert!(sweep(h.path(), RETENTION, false, None).is_empty());
    assert!(outside.join("precious").exists());
}

#[test]
fn a_future_mtime_keeps_the_run() {
    let h = home();
    let run = run_with_file(h.path(), "pm", "r", "a", 30 * DAY);
    let future = SystemTime::now() + 30 * DAY;
    filetime::set_file_mtime(run.join("a"), filetime::FileTime::from_system_time(future)).unwrap();
    let rows = sweep(h.path(), RETENTION, false, None);
    assert_eq!(names(&rows), ["pm/r"]);
    assert_eq!(rows[0].status, Status::Undetermined);
    assert_eq!(rows[0].idle_secs, None);
    assert!(run.exists());
}

/// An unreadable entry makes the age unknown: the run is kept and reported
/// as `undetermined` with the offending path, in a dry run and a real one.
#[cfg(unix)]
#[test]
fn an_unreadable_run_is_kept_and_reported() {
    use std::os::unix::fs::PermissionsExt;
    let h = home();
    let run = run_with_file(h.path(), "pm", "r", "a", 30 * DAY);
    let locked = run.join("locked");
    std::fs::create_dir(&locked).unwrap();
    age(&locked, 30 * DAY);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&locked).is_ok() {
        // Running as root: permissions do not bite, nothing to test.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    for dry_run in [true, false] {
        let rows = sweep(h.path(), RETENTION, dry_run, None);
        assert_eq!(names(&rows), ["pm/r"]);
        assert_eq!(rows[0].status, Status::Undetermined);
        assert!(
            rows[0].error.as_deref().unwrap().contains("locked"),
            "{rows:?}"
        );
    }
    assert!(run.join("a").exists());

    let mut out = Vec::new();
    print_table(&mut out, &sweep(h.path(), RETENTION, true, None), RETENTION).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("No shared runs idle"), "{out}");
    assert!(out.contains("Kept, not swept: pm/r"), "{out}");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_missing_shared_dir_is_an_empty_sweep() {
    let h = home();
    assert!(sweep(h.path(), RETENTION, false, None).is_empty());
}

#[test]
fn a_dir_with_an_invalid_agent_name_is_skipped() {
    let h = home();
    run_with_file(h.path(), "bad name", "r", "a", 30 * DAY);
    assert!(sweep(h.path(), RETENTION, false, None).is_empty());
}

#[test]
fn the_configured_retention_comes_from_config_yaml() {
    let h = home();
    let old = run_with_file(h.path(), "pm", "r", "a", 2 * DAY);
    let sweep_configured = |home: &Path| sweep(home, configured(home).retention(), false, None);
    assert!(sweep_configured(h.path()).is_empty(), "default is 7d");
    std::fs::write(h.path().join("config.yaml"), "shared:\n  retention: 1d\n").unwrap();
    assert_eq!(names(&sweep_configured(h.path())), ["pm/r"]);
    assert!(!old.exists());
}

#[test]
fn agent_resolves_case_insensitively_and_unknown_is_an_error() {
    let h = home();
    run_with_file(h.path(), "Pm", "r", "a", DAY);
    assert_eq!(resolve_agent(h.path(), "pm").unwrap(), "Pm");
    assert!(resolve_agent(h.path(), "ghost").is_err());
    assert!(resolve_agent(h.path(), "../x").is_err());
}

#[test]
fn older_than_accepts_the_limits_syntax_and_rejects_junk() {
    assert_eq!(
        parse_older_than("12h").unwrap(),
        Duration::from_secs(43_200)
    );
    assert!(parse_older_than("soon").is_err());
}

/// `0` would make every run with any idle time (including one an agent is
/// writing right now) eligible; the config path already rejects it.
#[test]
fn older_than_rejects_zero_in_every_spelling() {
    for zero in ["0", "0s", "0h", "0d"] {
        let err = parse_older_than(zero).unwrap_err().to_string();
        assert!(err.contains("greater than zero"), "{zero}: {err}");
    }
}

#[test]
fn prune_subcommand_parses() {
    use clap::Parser;
    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        a: SharedAction,
    }
    let c = Cli::try_parse_from([
        "x",
        "prune",
        "--older-than",
        "1d",
        "--dry-run",
        "--agent",
        "pm",
    ])
    .unwrap();
    let SharedAction::Prune {
        older_than,
        dry_run,
        agent,
        json,
    } = c.a;
    assert_eq!(older_than.as_deref(), Some("1d"));
    assert!(dry_run && !json);
    assert_eq!(agent.as_deref(), Some("pm"));
}

/// A file written straight into `shared/<agent>/` belongs to no run, so it
/// can never age out. It is reported (never deleted) so it is not invisible.
#[test]
fn a_loose_file_under_the_agent_dir_is_reported_and_kept() {
    let h = home();
    let dir = mur_common::paths::agent_shared_dir(h.path(), "pm");
    std::fs::create_dir_all(&dir).unwrap();
    let loose = dir.join("report.md");
    std::fs::write(&loose, "x").unwrap();
    age(&loose, 30 * DAY);

    let rows = sweep(h.path(), RETENTION, false, None);
    assert_eq!(names(&rows), ["pm/report.md"]);
    assert_eq!(rows[0].status, Status::Undetermined);
    assert!(rows[0].error.as_deref().unwrap().contains("run directory"));
    assert!(loose.exists(), "a loose file is never deleted");
}
