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

/// Shadow-skip spec §4.1: each runtime-side reason is reachable, and the
/// first failing check names the call.
#[test]
fn classify_names_the_first_failing_rule() {
    use mur_common::hitl::reviewer::{Eligibility, IneligibleReason as R, classify_eligibility};
    let t = fixture();
    let root = std::fs::canonicalize(t.path()).unwrap();
    let linked = make_link(&root);
    let track = TrackRoot {
        root: &root,
        cwd: &root,
        skip_dirs: SKIP,
        is_cache_dir: cache,
    };
    let d = RiskTier::Destructive;
    let why = |input: serde_json::Value, s: RiskTier, f: RiskTier, tr: Option<&TrackRoot>| {
        classify_eligibility("bash", &input, s, f, tr)
    };
    let cmd = |c: &str| serde_json::json!({ "command": c });
    let ne = Eligibility::NotEligible;
    assert_eq!(
        why(cmd("rm -rf build/out"), RiskTier::Write, d, Some(&track)),
        Eligibility::OutOfScope
    );
    assert_eq!(
        classify_eligibility("write_file", &cmd("x"), d, d, Some(&track)),
        Eligibility::OutOfScope
    );
    // Tier raised beats an unparseable command and a missing track.
    assert_eq!(
        why(cmd("rm a && echo b"), d, RiskTier::Privileged, None),
        ne(R::TierRaised)
    );
    assert_eq!(why(cmd("rm a && echo b"), d, d, None), ne(R::NoTrack));
    assert_eq!(
        why(serde_json::json!({}), d, d, Some(&track)),
        ne(R::NoCommand)
    );
    assert_eq!(
        why(
            cmd("rm sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            d,
            d,
            Some(&track)
        ),
        ne(R::InputRedacted)
    );
    assert_eq!(
        why(cmd("rm probe.tmp && git status"), d, d, Some(&track)),
        ne(R::UnparsedCommand)
    );
    // Rule 3 rev 4: an inert segment no longer hides the operands, so a chain
    // is judged on its paths.
    assert_eq!(
        why(cmd("rm probe.tmp && rm ../x"), d, d, Some(&track)),
        ne(R::OutsideTrack)
    );
    assert_eq!(why(cmd("rm ../x"), d, d, Some(&track)), ne(R::OutsideTrack));
    assert_eq!(
        why(cmd("rm -rf secrets"), d, d, Some(&track)),
        ne(R::HardAskPath)
    );
    assert_eq!(
        why(cmd("rm -rf target/debug"), d, d, Some(&track)),
        ne(R::SkipDir)
    );
    assert_eq!(
        why(cmd("rm -rf cache"), d, d, Some(&track)),
        ne(R::CacheDir)
    );
    if linked {
        assert_eq!(
            why(cmd("rm -rf link/x"), d, d, Some(&track)),
            ne(R::Symlink)
        );
    }
    // Operands left to right: the first bad operand names the call.
    assert_eq!(
        why(cmd("rm -rf target/debug secrets"), d, d, Some(&track)),
        ne(R::SkipDir)
    );
    let gone = TrackRoot {
        root: &root.join("no-such-dir"),
        cwd: &root,
        skip_dirs: SKIP,
        is_cache_dir: cache,
    };
    assert_eq!(
        why(cmd("rm old.txt"), d, d, Some(&gone)),
        ne(R::TrackUnresolvable)
    );
    assert!(matches!(
        why(cmd("rm -rf build/out"), d, d, Some(&track)),
        Eligibility::Eligible(_)
    ));
}

/// `eligible_paths` is `classify_eligibility` with the reason dropped.
#[test]
fn eligible_paths_agrees_with_classify_over_the_corpus() {
    use mur_common::hitl::reviewer::{Eligibility, classify_eligibility, eligible_paths};
    let t = fixture();
    let root = std::fs::canonicalize(t.path()).unwrap();
    make_link(&root);
    let track = TrackRoot {
        root: &root,
        cwd: &root,
        skip_dirs: SKIP,
        is_cache_dir: cache,
    };
    let cmds = ELIGIBLE
        .iter()
        .chain(INELIGIBLE)
        .chain(HARD_ASK)
        .map(|c| c.cmd)
        .chain(READONLY.iter().copied());
    for c in cmds {
        let input = serde_json::json!({ "command": c });
        let tier = classify("bash", Some(&input));
        let a = eligible_paths("bash", &input, tier, tier, Some(&track));
        let b = match classify_eligibility("bash", &input, tier, tier, Some(&track)) {
            Eligibility::Eligible(p) => Some(p),
            _ => None,
        };
        assert_eq!(a, b, "{c}");
    }
}
