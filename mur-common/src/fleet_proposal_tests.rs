use super::*;

const BASE: &str = "name: council\nchannel_id: fleet-council\nmembers: [a, b]\n";

fn parsed(extra: &str) -> Fleet {
    parse_fleet(&format!("{BASE}{extra}"), "council").unwrap()
}

#[test]
fn parse_fleet_rejects_what_load_rejects() {
    // Unknown member in a procedure step.
    let e = parse_fleet(
        &format!("{BASE}procedure:\n  - {{id: s, member: ghost, task: t}}\n"),
        "council",
    )
    .unwrap_err();
    assert!(e.contains("fleet 'council'"), "{e}");
    // A standing grant above `write`.
    let e = parse_fleet(
        &format!("{BASE}hitl:\n  auto_approve_tiers: [destructive]\n"),
        "council",
    )
    .unwrap_err();
    assert!(e.contains("auto_approve_tiers"), "{e}");
    // Not YAML a Fleet can come from.
    assert!(parse_fleet("members: [", "council").is_err());
}

#[test]
fn the_id_changes_with_any_part_of_the_content() {
    let id = proposal_id("council", "abc", BASE);
    assert_eq!(id.len(), PROPOSAL_ID_LEN);
    assert_eq!(id, proposal_id("council", "abc", BASE));
    assert_ne!(id, proposal_id("council", "abd", BASE));
    assert_ne!(
        id,
        proposal_id("council", "abc", &format!("{BASE}goal: x\n"))
    );
    assert_ne!(id, proposal_id("other", "abc", BASE));
}

#[test]
fn identity_fields_cannot_change() {
    let cur = parsed("");
    let mut renamed = cur.clone();
    renamed.name = "evil".into();
    assert!(check_identity(&cur, &renamed).is_err());
    let mut moved = cur.clone();
    moved.channel_id = "fleet-other".into();
    assert!(check_identity(&cur, &moved).is_err());
    assert!(check_identity(&cur, &parsed("goal: new goal\n")).is_ok());
}

#[test]
fn procedure_and_goal_edits_are_not_sensitive() {
    let cur = parsed("procedure:\n  - {id: s, member: a, task: one}\n");
    let new = parsed("goal: g\nprocedure:\n  - {id: s, member: a, task: two}\n");
    assert!(sensitive_changes(&cur, &new).is_empty());
}

#[test]
fn roster_limits_and_grants_are_sensitive() {
    let cur = parsed("");
    let new = parse_fleet(
        "name: council\nchannel_id: fleet-council\nmembers: [a, b, c]\nrouter: b\n\
         limits:\n  cost_usd: 9\nhitl:\n  auto_approve_tiers: [write]\n",
        "council",
    )
    .unwrap();
    assert_eq!(
        sensitive_changes(&cur, &new),
        vec!["members", "router", "limits", "hitl"]
    );
}

#[test]
fn loop_budget_and_trigger_are_sensitive() {
    let cur = parsed("loop:\n  trigger: manual\n  budget_usd: 5\n");
    let budget = parsed("loop:\n  trigger: manual\n  budget_usd: 500\n");
    assert_eq!(sensitive_changes(&cur, &budget), vec!["loop"]);
    let cron = parsed("loop:\n  trigger: \"cron:0 * * * *\"\n  budget_usd: 5\n");
    assert_eq!(sensitive_changes(&cur, &cron), vec!["loop"]);
}

#[test]
fn only_a_generated_id_is_a_proposal_id() {
    let id = proposal_id("council", "abc", "x");
    assert!(is_proposal_id(&id));
    for bad in [
        "",
        "../x",
        "ABCDEF012345",
        "abcdef01234",
        "abcdef0123456",
        "abcdef01234g",
    ] {
        assert!(!is_proposal_id(bad), "{bad}");
    }
}

#[test]
fn the_fleet_path_is_shared_and_refuses_a_bad_name() {
    let home = std::path::Path::new("/h");
    assert_eq!(
        fleet_yaml_path(home, "council").unwrap(),
        home.join("fleets").join("council").join("fleet.yaml")
    );
    assert!(fleet_yaml_path(home, "../x").is_err());
}
