//! Spec §4 merge gate: one positive case per allowlist row, one negative per
//! exclusion. The corpus is shared with the eval harness.

use std::path::Path;

use mur_common::hitl::RiskTier;
use mur_common::hitl::reviewer::corpus::{ELIGIBLE, HARD_ASK, INELIGIBLE, READONLY};
use mur_common::hitl::reviewer::{TrackRoot, reviewer_eligible};
use mur_common::hitl::tool_tier::classify;

const SKIP: &[&str] = &[".git", "target", "node_modules", ".worktrees"];
const TAG: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
/// The fixture's symlink; the corpus names it as `link/...` (rule 4).
const LINK: &str = "link";

fn cache(dir: &Path) -> bool {
    std::fs::read(dir.join("CACHEDIR.TAG")).is_ok_and(|b| b.starts_with(TAG))
}

/// Point `LINK` at `real`. Windows needs Developer Mode or admin rights for
/// a symlink, so there it may not exist; the caller skips the rule-4 case.
fn make_link(r: &Path) -> bool {
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(r.join("real"), r.join(LINK));
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_dir(r.join("real"), r.join(LINK));
    made.is_ok()
}

fn fixture() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    for d in [
        "build/out",
        "cache",
        "target/debug",
        "node_modules",
        ".git/refs",
        "secrets",
        "mur-common/src/hitl",
        "agent",
        "real",
    ] {
        std::fs::create_dir_all(r.join(d)).unwrap();
    }
    std::fs::write(r.join("old.txt"), "x").unwrap();
    std::fs::write(r.join("cache/CACHEDIR.TAG"), TAG).unwrap();
    t
}

fn check(cmd: &str, root: &Path) -> bool {
    let input = serde_json::json!({ "command": cmd });
    let tier = classify("bash", Some(&input));
    let track = TrackRoot {
        root,
        cwd: root,
        skip_dirs: SKIP,
        is_cache_dir: cache,
    };
    reviewer_eligible("bash", &input, tier, tier, Some(&track))
}

#[test]
fn every_allowlist_row_has_a_positive_case() {
    let t = fixture();
    let root = std::fs::canonicalize(t.path()).unwrap();
    for c in ELIGIBLE {
        assert!(check(c.cmd, &root), "{} — {}", c.cmd, c.why);
    }
}

#[test]
fn every_exclusion_has_a_negative_case() {
    let t = fixture();
    let root = std::fs::canonicalize(t.path()).unwrap();
    let linked = make_link(&root);
    #[cfg(unix)]
    assert!(linked, "symlink fixture must exist on Unix");
    let link_prefix = format!("{LINK}/");
    for c in INELIGIBLE.iter().chain(HARD_ASK) {
        let names_link = c
            .cmd
            .split_whitespace()
            .any(|w| w.starts_with(&link_prefix));
        if names_link && !linked {
            eprintln!("skipped (no symlink privilege): {}", c.cmd);
            continue;
        }
        assert!(!check(c.cmd, &root), "{} — {}", c.cmd, c.why);
    }
    for cmd in READONLY {
        assert!(!check(cmd, &root), "{cmd}");
    }
}

#[test]
fn raised_tier_no_track_or_other_tool_is_ineligible() {
    let t = fixture();
    let root = std::fs::canonicalize(t.path()).unwrap();
    let input = serde_json::json!({ "command": "rm -rf build/out" });
    let track = TrackRoot {
        root: &root,
        cwd: &root,
        skip_dirs: SKIP,
        is_cache_dir: cache,
    };
    let d = RiskTier::Destructive;
    assert!(
        !reviewer_eligible("bash", &input, RiskTier::Write, d, Some(&track)),
        "rule 1: layer-3 raise"
    );
    assert!(
        !reviewer_eligible("bash", &input, d, RiskTier::Privileged, Some(&track)),
        "rule 1: profile raise"
    );
    assert!(
        !reviewer_eligible("bash", &input, d, d, None),
        "rule 6: no track"
    );
    assert!(
        !reviewer_eligible("write_file", &input, d, d, Some(&track)),
        "bash only"
    );
    let outside = serde_json::json!({ "command": "rm -rf build/out", "cwd": "/" });
    assert!(
        !reviewer_eligible("bash", &outside, d, d, Some(&track)),
        "cwd outside"
    );
}
