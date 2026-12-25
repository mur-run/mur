//! `bash_lane::prepare` with an injected seal predicate.

use super::*;
use mur_track::turn::lane_owner::read_owner;

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(out.status.success(), "git {args:?}");
}

/// A Cargo repo `<tmp>/main` and a worktree `<tmp>/wt` of it.
fn repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    // `\\?\`-free on Windows, where git refuses the verbatim form.
    let root = mur_track::turn::canonicalize(tmp.path()).unwrap();
    let main = root.join("main");
    std::fs::create_dir_all(main.join("target")).unwrap();
    git(&main, &["init", "-q"]);
    std::fs::write(main.join("Cargo.toml"), "[workspace]\n").unwrap();
    std::fs::write(main.join(".gitignore"), "target\n").unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "init"]);
    let wt = root.join("wt");
    git(
        &main,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "f"],
    );
    (tmp, main, wt)
}

thread_local! {
    static GRANTED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn granted(p: &Path) -> bool {
    GRANTED.with(|g| g.borrow().iter().any(|d| p.starts_with(d)))
}

fn grant(dirs: Vec<PathBuf>) {
    GRANTED.with(|g| *g.borrow_mut() = dirs);
}

async fn prep(home: &Path, cwd: &Path, cmd: &str) -> (Option<(String, String)>, Option<String>) {
    let session = SessionCwd::new(home.to_path_buf());
    prepare(&session, None, cwd, cmd, granted).await
}

#[tokio::test(flavor = "current_thread")]
async fn post_seal_worktree_builds_into_the_main_checkout() {
    let (tmp, main, wt) = repo();
    grant(vec![main.join("target")]);
    let (pair, _) = prep(tmp.path(), &wt, "echo hi").await;
    // Joined per component: the env value is compared as a string, and a
    // `/` literal would not match the `\` the lane builds on Windows.
    let lane = main.join("target").join("turns").join("wt");
    assert_eq!(
        pair,
        Some((CARGO_TARGET_DIR_ENV.into(), lane.display().to_string()))
    );
    let owner = read_owner(&main.join("target/turns"), "wt").expect("marker written");
    assert_eq!(owner.path, wt);
    assert_eq!(owner.pid, std::process::id());
}

/// A turn inside its track builds in a sibling worktree. The track's lane is
/// warmed from the main target and only the track's sources are freshened, so
/// Cargo could call the sibling's edited files fresh and hand back old code.
/// The sibling gets the lane it would have outside a track.
#[tokio::test(flavor = "current_thread")]
async fn a_sibling_worktree_does_not_build_into_the_track_lane() {
    const TURN: &str = "t-sibling";
    let (_tmp, main, _wt) = repo();
    let worktree = |name: &str| {
        let dir = main.join(".worktrees").join(name);
        git(
            &main,
            &["worktree", "add", "-q", dir.to_str().unwrap(), "-b", name],
        );
        dir
    };
    let (track, sibling) = (worktree("turn-1"), worktree("fix-1"));
    grant(vec![main.join("target")]);
    let session = SessionCwd::new(main.clone());
    session.begin_turn(TURN, None, Some(main.clone()));
    session.enter_track(TURN, main.clone(), track.clone());

    for (cwd, name) in [(&sibling, "fix-1"), (&track, "turn-1")] {
        let (pair, _) = crate::tools::bash_jobs::CURRENT_TASK_ID
            .scope(
                TURN.to_string(),
                prepare(&session, None, cwd, "echo hi", granted),
            )
            .await;
        let lane = main.join("target").join("turns").join(name);
        assert_eq!(
            pair,
            Some((CARGO_TARGET_DIR_ENV.into(), lane.display().to_string()))
        );
        let owner = read_owner(&main.join("target/turns"), name).expect("marker written");
        assert_eq!(&owner.path, cwd, "the tree a warm clone freshens");
    }
    // Destroying the track removes the lanes recorded for it: its own, and
    // never the sibling's, which outlives the turn.
    assert_eq!(
        take_routed(&track),
        vec![main.join("target").join("turns").join("turn-1")]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn granted_checkout_is_left_alone() {
    let (tmp, main, _wt) = repo();
    grant(vec![main.join("target")]);
    assert_eq!(prep(tmp.path(), &main, "cargo build").await, (None, None));
}

#[tokio::test(flavor = "current_thread")]
async fn no_lane_explains_on_a_build_and_exports_nothing() {
    let (tmp, main, wt) = repo();
    grant(vec![]);
    let (pair, note) = prep(tmp.path(), &wt, "cargo build").await;
    assert_eq!(pair, None);
    let note = note.expect("a build gets the explanation");
    assert!(
        note.contains(&main.join("target").display().to_string()),
        "{note}"
    );
    let (_, quiet) = prep(tmp.path(), &wt, "ls").await;
    assert_eq!(quiet, None, "a non-build stays quiet");
}

#[tokio::test(flavor = "current_thread")]
async fn an_explicit_target_dir_wins() {
    let (tmp, main, wt) = repo();
    grant(vec![main.join("target")]);
    for cmd in [
        "CARGO_TARGET_DIR=/x cargo build",
        "cargo build --target-dir /x",
        "cargo build --target-dir=/x",
        "export CARGO_TARGET_DIR=/x; cargo b",
    ] {
        let (env, note) = prep(tmp.path(), &wt, cmd).await;
        assert_eq!(env, None, "never rerouted: {cmd}");
        // `/x` is not granted, so the build is told it will hit the seal.
        let note = note.unwrap_or_else(|| panic!("no warning for {cmd}"));
        assert!(note.contains("/x is not executable"), "{cmd}: {note}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn an_explicit_target_dir_that_may_exec_stays_quiet() {
    let (tmp, main, wt) = repo();
    let own = main.join("target");
    grant(vec![own.clone()]);
    let cmd = format!("cargo build --target-dir {}", own.display());
    assert_eq!(prep(tmp.path(), &wt, &cmd).await, (None, None));
    let not_build = "CARGO_TARGET_DIR=/x ls";
    assert_eq!(prep(tmp.path(), &wt, not_build).await, (None, None));
}

#[tokio::test(flavor = "current_thread")]
async fn not_a_cargo_project_gets_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    grant(vec![]);
    assert_eq!(
        prep(tmp.path(), tmp.path(), "cargo build").await,
        (None, None)
    );
}

#[test]
fn sets_target_dir_table() {
    for (cmd, want) in [
        ("cargo build", false),
        ("echo CARGO_TARGET_DIR", false),
        ("CARGO_TARGET_DIR=/t cargo b", true),
        ("cd x && cargo t --target-dir t2", true),
    ] {
        assert_eq!(sets_target_dir(cmd), want, "{cmd}");
    }
}

#[test]
fn explicit_target_dir_reads_flag_equals_and_env_forms() {
    let cwd = Path::new("/repo");
    for (cmd, want) in [
        ("cargo build --target-dir /x/t", "/x/t"),
        ("cargo build --target-dir=/x/t", "/x/t"),
        ("CARGO_TARGET_DIR=/x/t cargo build", "/x/t"),
        ("export CARGO_TARGET_DIR=\"/x/t\" && cargo build", "/x/t"),
        ("cargo build --target-dir out", "/repo/out"),
        ("CARGO_TARGET_DIR=/a cargo b --target-dir /b", "/b"),
    ] {
        assert_eq!(
            explicit_target_dir(cmd, cwd),
            Some(PathBuf::from(want)),
            "{cmd}"
        );
    }
}

#[test]
fn explicit_target_dir_skips_values_the_shell_would_expand() {
    let cwd = Path::new("/repo");
    for cmd in [
        "cargo build",
        "cargo build --target-dir $T",
        "CARGO_TARGET_DIR=~/t cargo build",
        "cargo build --target-dir=`pwd`/t",
        "CARGO_TARGET_DIR= cargo build",
    ] {
        assert_eq!(explicit_target_dir(cmd, cwd), None, "{cmd}");
    }
}
