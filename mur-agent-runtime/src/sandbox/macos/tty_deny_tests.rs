//! D4 (spec 2026-12-06): every agent is refused opening a user terminal for
//! reading. Writes were already refused by the deny-all-writes baseline.

use super::*;
use crate::sandbox::launch_chain::LaunchChain;
use std::path::PathBuf;

fn policy(write: &[&str]) -> SandboxPolicy {
    let mur = PathBuf::from("/data/.mur");
    SandboxPolicy {
        fs_write: write.iter().map(PathBuf::from).collect(),
        launch_chain: LaunchChain::for_test(
            &PathBuf::from("/data/.mur/agents/alice"),
            &mur.join("bin"),
            &mur.join("home"),
        ),
        ..Default::default()
    }
}

#[test]
fn every_profile_denies_reading_user_ttys() {
    for write in [&[][..], &["/work"], &["/dev"]] {
        let sbpl = build_sbpl_profile(&policy(write));
        assert!(
            sbpl.lines().any(|l| l == USER_TTY_READ_DENY),
            "missing tty read deny for writes {write:?}"
        );
    }
}

/// Last-match-wins: no read allow may follow the deny, or it would reopen
/// the terminals.
#[test]
fn no_read_allow_follows_the_tty_deny() {
    let sbpl = build_sbpl_profile(&policy(&["/dev"]));
    let l: Vec<&str> = sbpl.lines().collect();
    let at = l.iter().position(|x| *x == USER_TTY_READ_DENY).unwrap();
    assert!(
        !l[at..].iter().any(|x| x.starts_with("(allow file-read")),
        "a file-read allow follows the tty deny"
    );
}

/// The regex must name only per-session terminals: `/dev/tty` (the caller's
/// own controlling terminal) and `/dev/ttys` prefixes of other devices stay
/// out of it.
#[test]
fn tty_deny_matches_only_numbered_user_terminals() {
    let re = regex::Regex::new(r"^/dev/ttys[0-9]+$").unwrap();
    assert!(USER_TTY_READ_DENY.contains(re.as_str()));
    for hit in ["/dev/ttys000", "/dev/ttys012"] {
        assert!(re.is_match(hit), "{hit}");
    }
    for miss in [
        "/dev/tty",
        "/dev/ttys",
        "/dev/ttysa",
        "/dev/ttys000x",
        "/dev/ptmx",
    ] {
        assert!(!re.is_match(miss), "{miss}");
    }
}
