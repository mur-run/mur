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
        assert_eq!(prep(tmp.path(), &wt, cmd).await, (None, None), "{cmd}");
    }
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
