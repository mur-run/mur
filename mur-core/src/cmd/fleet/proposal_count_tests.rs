//! #3059: an agent chooses how many proposal files it leaves, so the CLI reads
//! only so many of them — and says how many it left.

use super::*;

/// Write `n` proposals from `agent`, with ids counting up from 0.
fn fill(home: &Path, agent: &str, n: usize) -> PathBuf {
    let p = FleetProposal {
        fleet: "council".into(),
        base_sha256: content_sha256(CURRENT.as_bytes()),
        fleet_yaml: PROPOSED.into(),
        reason: None,
        reply_to: None,
        proposed_at: "2026-01-02T00:00:00Z".into(),
    };
    let text = serde_yaml_ng::to_string(&p).unwrap();
    let dir = proposal_dir(home, agent);
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..n {
        std::fs::write(dir.join(format!("{i:032x}.yaml")), &text).unwrap();
    }
    dir
}

fn listed(home: &Path) -> String {
    let mut out = Vec::new();
    write_list(home, None, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn an_agent_over_the_file_limit_is_named_and_the_others_still_list() {
    let (tmp, good) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    fill(home, "hoarder", FLEET_PROPOSAL_MAX_FILES + 6);
    READS.with(|c| c.set(0));
    assert_eq!(find(home, Some("hoarder")).len(), FLEET_PROPOSAL_MAX_FILES);
    assert_eq!(READS.with(std::cell::Cell::get), FLEET_PROPOSAL_MAX_FILES);
    let shown = listed(home);
    assert!(
        shown.contains("agent 'hoarder' has 6 more proposal file(s) that were not read"),
        "{shown}"
    );
    assert!(
        shown.contains("mur fleet proposal decline hoarder --all\n"),
        "{shown}"
    );
    assert!(
        shown.contains(&format!("{good}  coder  fleet 'council'")),
        "{shown}"
    );
}

#[test]
fn an_agent_exactly_at_the_file_limit_lists_in_full() {
    let (tmp, _) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    fill(home, "hoarder", FLEET_PROPOSAL_MAX_FILES);
    assert_eq!(find(home, Some("hoarder")).len(), FLEET_PROPOSAL_MAX_FILES);
    let shown = listed(home);
    assert!(!shown.contains("not read"), "{shown}");
}

/// Old-format files share the limit, not a second one of their own.
#[test]
fn old_format_files_count_towards_the_same_limit() {
    let (tmp, _) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let dir = fill(home, "hoarder", FLEET_PROPOSAL_MAX_FILES);
    std::fs::write(dir.join("000000000000.yaml"), "x").unwrap();
    let l = list(home, Some("hoarder"));
    assert_eq!(l.found.len() + l.legacy.len(), FLEET_PROPOSAL_MAX_FILES);
    assert_eq!(l.unread, [("hoarder".to_string(), 1)]);
}

/// Files over the limit are reported even when none of those read is usable.
#[test]
fn unread_files_are_reported_when_nothing_else_is() {
    let (tmp, good) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    cmd_decline(home, "coder", &good).unwrap();
    let dir = proposal_dir(home, "coder");
    for i in 0..=FLEET_PROPOSAL_MAX_FILES {
        std::fs::write(dir.join(format!("{i:032x}.yaml")), "junk").unwrap();
    }
    let shown = listed(home);
    assert!(shown.contains("agent 'coder' has 1 more"), "{shown}");
    assert!(!shown.contains("no pending"), "{shown}");
}

#[test]
fn decline_all_clears_one_agent_and_nothing_else() {
    let (tmp, good) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let dir = fill(home, "hoarder", FLEET_PROPOSAL_MAX_FILES + 6);
    std::fs::write(dir.join("0123456789ab.yaml"), "junk").unwrap();
    std::fs::write(dir.join("notes.yaml"), "keep").unwrap();
    let sub = format!("{}.yaml", "f".repeat(32));
    std::fs::create_dir(dir.join(&sub)).unwrap();
    cmd_decline_all(home, "hoarder").unwrap();
    let mut left: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, [&*sub, "notes.yaml"]);
    assert_eq!(find(home, None)[0].id, good);
    assert_eq!(on_disk(home), CURRENT);
}

#[test]
fn decline_all_refuses_an_agent_name_that_is_a_path() {
    let (tmp, good) = setup(CURRENT, PROPOSED);
    assert!(cmd_decline_all(tmp.path(), "../agents/coder").is_err());
    assert_eq!(find(tmp.path(), None)[0].id, good);
}

#[test]
fn decline_takes_an_id_or_all_but_not_both_or_neither() {
    use clap::Parser;
    let parses = |args: &[&str]| {
        let base = ["mur", "fleet", "proposal", "decline", "coder"];
        crate::cli::Cli::try_parse_from(base.iter().chain(args)).is_ok()
    };
    assert!(parses(&["abc"]));
    assert!(parses(&["--all"]));
    assert!(!parses(&[]));
    assert!(!parses(&["abc", "--all"]));
}

/// Clearing up must not depend on being able to read what is cleared.
#[cfg(unix)]
#[test]
fn decline_all_removes_a_file_it_cannot_read() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, _) = setup(CURRENT, PROPOSED);
    let dir = fill(tmp.path(), "hoarder", 1);
    let file = dir.join(format!("{:032x}.yaml", 0));
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    cmd_decline_all(tmp.path(), "hoarder").unwrap();
    assert!(!file.exists());
}

/// Not being able to look is not the same as finding nothing.
#[cfg(unix)]
#[test]
fn an_agent_whose_directory_cannot_be_opened_is_named() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, good) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let dir = fill(home, "hoarder", 1);
    let mode = |m| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o000);
    if std::fs::read_dir(&dir).is_ok() {
        return; // root ignores permissions
    }
    let shown = listed(home);
    let mut alone = Vec::new();
    write_list(home, Some("hoarder"), &mut alone).unwrap();
    let declined = cmd_decline_all(home, "hoarder");
    // Restored before any assertion, so the temp dir can be removed.
    mode(0o700);
    let named = "the proposals of agent 'hoarder' could not be listed";
    assert!(shown.contains(named), "{shown}");
    assert!(shown.contains(&good), "the others still list: {shown}");
    let alone = String::from_utf8(alone).unwrap();
    assert!(alone.contains(named), "{alone}");
    assert!(!alone.contains("no pending"), "{alone}");
    let err = declined.unwrap_err().to_string();
    assert!(
        err.contains("open the proposals of agent 'hoarder'"),
        "{err}"
    );
}

/// A stray file under `agents/` is not an agent, and is not reported as one.
#[test]
fn a_file_beside_the_agents_is_not_reported() {
    let (tmp, _) = setup(CURRENT, PROPOSED);
    std::fs::write(tmp.path().join("agents").join("notes"), "x").unwrap();
    let shown = listed(tmp.path());
    assert!(!shown.contains("could not be listed"), "{shown}");
}
