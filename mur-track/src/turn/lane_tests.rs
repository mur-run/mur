//! `resolve_build_lane`, one case per rule (spec §7), against real git repos.

use super::*;
use std::process::Command;

const SUBDIR: &str = "turns";

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `<tmp>/main` with one commit, plus a linked worktree `<tmp>/wt` added
/// after it — the post-seal worktree of the incident.
fn repo_with_worktree() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = crate::turn::canonicalize(tmp.path()).unwrap();
    let main = root.join("main");
    std::fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q"]);
    std::fs::write(main.join("Cargo.toml"), "[workspace]\n").unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "init"]);
    let wt = root.join("wt");
    git(
        &main,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "feat"],
    );
    (tmp, main, wt)
}

fn req<'a>(checkout: &'a Path, rel: &'a Path, track: Option<&'a str>) -> LaneRequest<'a> {
    LaneRequest {
        checkout,
        rel,
        subdir: SUBDIR,
        track_name: track,
    }
}

/// The seal granted exactly `granted` (and everything under it).
fn sealed(granted: Vec<PathBuf>) -> impl Fn(&Path) -> bool {
    move |p: &Path| granted.iter().any(|g| p.starts_with(g))
}

#[test]
fn rule1_executable_default_target_is_left_alone() {
    let (_t, main, _wt) = repo_with_worktree();
    let lane = resolve_build_lane(
        &req(&main, Path::new(""), None),
        &sealed(vec![main.join("target")]),
    );
    assert_eq!(lane, BuildLane::Default);
}

#[test]
fn rule1_in_a_track_routes_to_its_own_project() {
    let (_t, main, _wt) = repo_with_worktree();
    let lane = resolve_build_lane(
        &req(&main, Path::new(""), Some("turn-1")),
        &sealed(vec![main.join("target")]),
    );
    let BuildLane::Routed { lane, rule } = lane else {
        panic!("{lane:?}");
    };
    assert_eq!(rule, LaneRule::Own);
    assert_eq!(lane.dir(), main.join("target/turns/turn-1"));
}

#[test]
fn rule2_post_seal_worktree_routes_to_the_main_checkout() {
    let (_t, main, wt) = repo_with_worktree();
    let lane = resolve_build_lane(
        &req(&wt, Path::new(""), None),
        &sealed(vec![main.join("target")]),
    );
    let BuildLane::Routed { lane, rule } = lane else {
        panic!("{lane:?}");
    };
    assert_eq!(rule, LaneRule::MainCheckout);
    // Named by git's admin id, which is unique in the main checkout.
    assert_eq!(lane.dir(), main.join("target/turns/wt"));
    assert_eq!(lane.target(), main.join("target"));
}

#[test]
fn rule2_track_inside_a_post_seal_worktree_keeps_its_track_name() {
    let (_t, main, wt) = repo_with_worktree();
    let lane = resolve_build_lane(
        &req(&wt, Path::new(""), Some("turn-9")),
        &sealed(vec![main.join("target")]),
    );
    let BuildLane::Routed { lane, .. } = lane else {
        panic!("{lane:?}");
    };
    assert_eq!(lane.dir(), main.join("target/turns/turn-9"));
}

#[test]
fn rule2_mirrors_a_workspace_in_a_subdirectory() {
    let (_t, main, wt) = repo_with_worktree();
    let rel = Path::new("app");
    let lane = resolve_build_lane(&req(&wt, rel, None), &sealed(vec![main.join("app/target")]));
    let BuildLane::Routed { lane, .. } = lane else {
        panic!("{lane:?}");
    };
    assert_eq!(lane.dir(), main.join("app/target/turns/wt"));
}

#[test]
fn rule4_no_grant_anywhere_explains_and_does_not_redirect() {
    let (_t, main, wt) = repo_with_worktree();
    let lane = resolve_build_lane(&req(&wt, Path::new(""), None), &sealed(vec![]));
    assert_eq!(
        lane,
        BuildLane::NoLane {
            grant: main.join("target")
        }
    );
    let why = lane.explain().unwrap();
    assert!(why.contains("processes.spawn.allowed_dirs"), "{why}");
    assert!(why.contains(&main.join("target").display().to_string()));
}

#[test]
fn rule4_plain_checkout_without_a_grant() {
    let (_t, main, _wt) = repo_with_worktree();
    let lane = resolve_build_lane(&req(&main, Path::new(""), None), &sealed(vec![]));
    assert_eq!(
        lane,
        BuildLane::NoLane {
            grant: main.join("target")
        }
    );
}

#[test]
fn worktree_of_a_bare_repo_falls_through_to_rule4() {
    let tmp = tempfile::tempdir().unwrap();
    let root = crate::turn::canonicalize(tmp.path()).unwrap();
    let seed = root.join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-q"]);
    std::fs::write(seed.join("a"), "a").unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-qm", "init"]);
    git(&root, &["clone", "-q", "--bare", "seed", "bare.git"]);
    let wt = root.join("wt");
    git(
        &root.join("bare.git"),
        &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "x"],
    );
    // A bare repo's "main checkout" is the dir holding `bare.git`; grant only
    // the worktree's own (non-executable) path so nothing matches.
    let lane = resolve_build_lane(
        &req(&wt, Path::new(""), None),
        &sealed(vec![root.join("elsewhere")]),
    );
    assert!(matches!(lane, BuildLane::NoLane { .. }), "{lane:?}");
}

#[test]
fn workspace_rel_finds_the_outermost_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let co = tmp.path();
    std::fs::create_dir_all(co.join("app/crates/a/src")).unwrap();
    std::fs::write(co.join("app/Cargo.toml"), "[workspace]\n").unwrap();
    std::fs::write(co.join("app/crates/a/Cargo.toml"), "[package]\n").unwrap();
    assert_eq!(
        workspace_rel(co, &co.join("app/crates/a/src")),
        Some(PathBuf::from("app"))
    );
    assert_eq!(workspace_rel(co, co), None, "no manifest at or above");
    assert_eq!(workspace_rel(co, Path::new("/elsewhere")), None);
}
