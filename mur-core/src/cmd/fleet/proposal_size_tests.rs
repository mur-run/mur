//! #3049: an agent chooses how large its proposal files are, so the CLI reads
//! them only up to a limit — and says so instead of dropping the file.

use super::*;
use mur_common::fleet_proposal::testing::{Counting, padded_to};

/// Write a well-formed proposal from `agent` as `<id>.yaml`, padded so the
/// file is exactly `size` bytes. `id: None` uses the id its content hashes to.
fn write_sized(home: &Path, agent: &str, id: Option<&str>, size: usize) -> String {
    let p = FleetProposal {
        fleet: "council".into(),
        base_sha256: content_sha256(CURRENT.as_bytes()),
        fleet_yaml: PROPOSED.into(),
        reason: None,
        reply_to: None,
        proposed_at: "2026-01-02T00:00:00Z".into(),
    };
    let (p, text) = padded_to(p, size);
    let id = id.map_or_else(|| p.id(), str::to_string);
    let dir = proposal_dir(home, agent);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{id}.yaml")), text).unwrap();
    id
}

/// What `mur fleet proposal list` prints.
fn listed(home: &Path) -> String {
    let mut out = Vec::new();
    write_list(home, None, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn decline_line(agent: &str, id: &str) -> String {
    format!("mur fleet proposal decline {agent} {id}\n")
}

#[test]
fn an_oversized_proposal_is_reported_and_the_others_still_list() {
    let (tmp, good) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let big = write_sized(home, "hoarder", None, FLEET_PROPOSAL_MAX_BYTES + 1);

    let shown = listed(home);
    assert!(shown.contains(&decline_line("hoarder", &big)), "{shown}");
    assert!(
        shown.contains(&format!("{good}  coder  fleet 'council'")),
        "{shown}"
    );
}

#[test]
fn an_oversized_proposal_is_reported_when_it_is_the_only_one() {
    let (tmp, good) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    cmd_decline(home, "coder", &good).unwrap();
    let big = write_sized(home, "hoarder", None, FLEET_PROPOSAL_MAX_BYTES + 1);
    let shown = listed(home);
    assert!(shown.contains(&decline_line("hoarder", &big)), "{shown}");
    assert!(!shown.contains("no pending"), "{shown}");
    assert!(!shown.contains("review one with"), "{shown}");
}

#[test]
fn the_cli_stops_reading_at_the_limit() {
    use std::io::Read;
    let size = 4 * FLEET_PROPOSAL_MAX_BYTES as u64;
    let mut r = Counting::new(std::io::repeat(b'x').take(size));
    assert!(matches!(parse_one(&mut r), ReadOutcome::TooLarge));
    assert!(
        r.read <= FLEET_PROPOSAL_MAX_BYTES + 1,
        "read {} bytes",
        r.read
    );
}

#[test]
fn an_oversized_proposal_can_only_be_declined() {
    let (tmp, _) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let big = write_sized(home, "hoarder", None, FLEET_PROPOSAL_MAX_BYTES + 1);
    for err in [
        cmd_show(home, "hoarder", &big).unwrap_err(),
        cmd_accept(home, "hoarder", &big, true).unwrap_err(),
    ] {
        let err = err.to_string();
        assert!(err.contains("larger than"), "{err}");
        assert!(
            err.contains(&format!("mur fleet proposal decline hoarder {big}")),
            "{err}"
        );
    }
    assert_eq!(on_disk(home), CURRENT);
    cmd_decline(home, "hoarder", &big).unwrap();
    assert!(list(home, None).oversized.is_empty());
}

#[test]
fn an_oversized_old_id_proposal_is_listed_as_too_large() {
    let (tmp, _) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let old = "0123456789ab";
    write_sized(home, "coder", Some(old), FLEET_PROPOSAL_MAX_BYTES + 1);
    let legacy = find_legacy(home, None);
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].id, old);
    assert_eq!((&legacy[0].fleet, &legacy[0].reason), (&None, &None));
    let shown = listed(home);
    assert!(shown.contains("larger than"), "{shown}");
    assert!(!shown.contains("unreadable"), "{shown}");
    assert!(shown.contains(&decline_line("coder", old)), "{shown}");
}

/// Damaged is not the same as too large, and must not be reported as it.
#[test]
fn a_damaged_old_id_proposal_is_listed_as_unreadable() {
    let (tmp, _) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let old = "0123456789ab";
    let path = proposal_dir(home, "coder").join(format!("{old}.yaml"));
    std::fs::write(path, "not a proposal").unwrap();
    let shown = listed(home);
    assert!(shown.contains("(unreadable)"), "{shown}");
    assert!(!shown.contains("larger than"), "{shown}");
}

#[test]
fn a_proposal_exactly_at_the_limit_is_accepted() {
    let (tmp, _) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let id = write_sized(home, "hoarder", None, FLEET_PROPOSAL_MAX_BYTES);
    cmd_accept(home, "hoarder", &id, false).unwrap();
    assert_eq!(on_disk(home), PROPOSED);
}
