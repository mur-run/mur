//! #3049: an agent chooses how large its proposal files are, so the CLI reads
//! them only up to a limit — and says so instead of dropping the file.

use super::*;

/// Write a well-formed proposal from `agent` as `<id>.yaml`, padded so the
/// file is exactly `size` bytes. `id: None` uses the id its content hashes to.
fn write_sized(home: &Path, agent: &str, id: Option<&str>, size: usize) -> String {
    let mut p = FleetProposal {
        fleet: "council".into(),
        base_sha256: content_sha256(CURRENT.as_bytes()),
        fleet_yaml: PROPOSED.into(),
        reason: Some("x".into()),
        reply_to: None,
        proposed_at: "2026-01-02T00:00:00Z".into(),
    };
    let pad = size + 1 - serde_yaml_ng::to_string(&p).unwrap().len();
    p.reason = Some("x".repeat(pad));
    let text = serde_yaml_ng::to_string(&p).unwrap();
    assert_eq!(text.len(), size);
    let id = id.map_or_else(|| p.id(), str::to_string);
    let dir = proposal_dir(home, agent);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{id}.yaml")), text).unwrap();
    id
}

#[test]
fn an_oversized_proposal_is_reported_and_the_others_still_list() {
    let (tmp, good) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let big = write_sized(home, "hoarder", None, FLEET_PROPOSAL_MAX_BYTES + 1);

    let listing = list(home, None);
    let ids: Vec<&str> = listing.found.iter().map(|f| f.id.as_str()).collect();
    assert_eq!(ids, [good.as_str()]);
    assert_eq!(listing.oversized.len(), 1);
    let shown = oversized_section(&listing.oversized);
    assert!(
        shown.contains(&format!("mur fleet proposal decline hoarder {big}")),
        "{shown}"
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
fn an_oversized_old_id_proposal_is_listed_without_its_content() {
    let (tmp, _) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let old = "0123456789ab";
    write_sized(home, "coder", Some(old), FLEET_PROPOSAL_MAX_BYTES + 1);
    let legacy = find_legacy(home, None);
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].id, old);
    assert_eq!((&legacy[0].fleet, &legacy[0].reason), (&None, &None));
}

#[test]
fn a_proposal_exactly_at_the_limit_is_accepted() {
    let (tmp, _) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let id = write_sized(home, "hoarder", None, FLEET_PROPOSAL_MAX_BYTES);
    cmd_accept(home, "hoarder", &id, false).unwrap();
    assert_eq!(on_disk(home), PROPOSED);
}
