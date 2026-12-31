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
fn loop_spend_and_trigger_edits_are_sensitive() {
    // A legacy fleet with no `limits:` derives its cap from `loop:`, so the
    // loop's trigger / iteration / budget / deadline fields are limits too.
    let base = "loop:\n  trigger: manual\n  budget_usd: 1\n  deadline: 10m\n";
    let cur = parsed(base);
    for (label, extra) in [
        (
            "budget",
            "loop:\n  trigger: manual\n  budget_usd: 99\n  deadline: 10m\n",
        ),
        (
            "deadline",
            "loop:\n  trigger: manual\n  budget_usd: 1\n  deadline: 24h\n",
        ),
        (
            "trigger",
            "loop:\n  trigger: cron\n  budget_usd: 1\n  deadline: 10m\n",
        ),
        (
            "iterations",
            "loop:\n  trigger: manual\n  budget_usd: 1\n  deadline: 10m\n  max_iterations: 500\n",
        ),
        ("removed", ""),
    ] {
        let new = parsed(extra);
        assert_eq!(sensitive_changes(&cur, &new), vec!["loop"], "{label}");
    }
}

#[test]
fn adding_a_loop_block_is_sensitive_but_tuning_convergence_is_not() {
    let none = parsed("");
    let with_loop = parsed("loop:\n  trigger: manual\n  budget_usd: 5\n");
    assert_eq!(sensitive_changes(&none, &with_loop), vec!["loop"]);

    let a = parsed("loop:\n  trigger: manual\n  done_when: x\n");
    let b = parsed("loop:\n  trigger: manual\n  done_when: y\n  min_synthesis_chars: 10\n");
    assert!(sensitive_changes(&a, &b).is_empty());
}

#[test]
fn proposal_id_carries_at_least_128_bits() {
    // 4 bits per hex digit. Shorter ids let an agent grind two different
    // files onto one id, so what the reviewer read is not what accept applies.
    const { assert!(PROPOSAL_ID_LEN * 4 >= 128) };
    let id = proposal_id("council", "abc", BASE);
    assert!(is_proposal_id(&id));
    assert!(
        !is_proposal_id(&id[..12]),
        "a 12-digit id is no longer valid"
    );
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

#[test]
fn membership_changes_are_refused_but_order_is_not() {
    let cur = parsed("");
    let added = parse_fleet(
        "name: council\nchannel_id: fleet-council\nmembers: [a, b, c]\n",
        "council",
    )
    .unwrap();
    let e = check_identity(&cur, &added).unwrap_err();
    assert!(e.contains("mur fleet add council c"), "{e}");
    let removed = parse_fleet(
        "name: council\nchannel_id: fleet-council\nmembers: [a]\n",
        "council",
    )
    .unwrap();
    let e = check_identity(&cur, &removed).unwrap_err();
    assert!(e.contains("mur fleet remove council b"), "{e}");
    let reordered = parse_fleet(
        "name: council\nchannel_id: fleet-council\nmembers: [b, a]\n",
        "council",
    )
    .unwrap();
    assert!(check_identity(&cur, &reordered).is_ok());
}

#[test]
fn a_schedule_is_a_sensitive_change() {
    let cur = parsed("");
    let new = parsed("loop:\n  trigger: \"cron:0 * * * *\"\n");
    assert_eq!(sensitive_changes(&cur, &new), vec!["loop"]);
    // The daemon starts this fleet only once `done_when` can be checked, so
    // adding one turns the schedule on (#3312).
    let armed = parsed("loop:\n  trigger: \"cron:0 * * * *\"\n  done_when: \"marker:DONE\"\n");
    assert_eq!(sensitive_changes(&new, &armed), vec!["loop"]);
    let tuned = parsed(
        "loop:\n  trigger: \"cron:0 * * * *\"\n  done_when: \"marker:DONE\"\n  min_synthesis_chars: 10\n",
    );
    assert!(sensitive_changes(&armed, &tuned).is_empty());
}

/// Review of PR #3025: `parse_fleet` takes the fleet name, so it must refuse a
/// file naming another fleet itself — a caller that skips its own check (the
/// proposal path did) would otherwise admit one.
#[test]
fn parse_fleet_refuses_a_file_that_names_another_fleet() {
    let beta = "name: beta\nchannel_id: fleet-beta\nmembers: [a, b]\n";
    let e = parse_fleet(beta, "alpha").unwrap_err();
    assert!(e.contains("names fleet 'beta', not 'alpha'"), "{e}");
    assert!(parse_fleet(beta, "beta").is_ok());
}

#[test]
fn legacy_ids_are_recognised_but_never_current() {
    assert!(is_legacy_proposal_id("0123456789ab"));
    assert!(!is_proposal_id("0123456789ab"));
    assert!(!is_legacy_proposal_id("0123456789AB"));
    assert!(!is_legacy_proposal_id("../../victim"));
    let current = proposal_id("council", "base", "yaml");
    assert!(is_proposal_id(&current) && !is_legacy_proposal_id(&current));
}

#[test]
fn an_oversized_proposal_is_not_read_to_the_end() {
    use std::io::Read;
    let size = 4 * FLEET_PROPOSAL_MAX_BYTES as u64;
    let mut r = testing::Counting::new(std::io::repeat(b'x').take(size));
    assert_eq!(read_proposal_text(&mut r).unwrap(), None);
    assert!(
        r.read <= FLEET_PROPOSAL_MAX_BYTES + 1,
        "read {} bytes",
        r.read
    );
}

#[test]
fn the_proposal_size_limit_is_inclusive() {
    let at = "x".repeat(FLEET_PROPOSAL_MAX_BYTES);
    assert_eq!(read_proposal_text(at.as_bytes()).unwrap(), Some(at.clone()));
    assert_eq!(
        read_proposal_text(format!("{at}x").as_bytes()).unwrap(),
        None
    );
    // The byte past the limit is the first half of a two-byte character.
    assert_eq!(
        read_proposal_text(format!("{at}\u{e9}").as_bytes()).unwrap(),
        None
    );
    assert!(read_proposal_text(&[0xff_u8][..]).is_err());
}

fn dir_with(names: impl IntoIterator<Item = String>) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    for n in names {
        std::fs::write(tmp.path().join(n), "x").unwrap();
    }
    tmp
}

#[test]
fn a_directory_at_the_file_limit_is_listed_whole() {
    let tmp = dir_with((0..FLEET_PROPOSAL_MAX_FILES).map(|i| format!("{i:032x}.yaml")));
    let dir = crate::pinned_dir::PinnedDir::open(tmp.path()).unwrap();
    let files = proposal_files(&dir, None).unwrap();
    assert_eq!((files.ids.len(), files.unread), (64, 0));
}

#[test]
fn past_the_file_limit_the_lowest_ids_are_kept_and_the_rest_counted() {
    let id = |i: usize| format!("{i:032x}");
    let ids = |r: std::ops::Range<usize>| r.map(id).collect::<Vec<_>>();
    let tmp = dir_with(ids(0..67).into_iter().map(|i| i + ".yaml"));
    let dir = crate::pinned_dir::PinnedDir::open(tmp.path()).unwrap();
    let files = |except: Option<usize>| {
        let f = proposal_files(&dir, except.map(id).as_deref()).unwrap();
        (f.ids, f.unread)
    };
    assert_eq!(files(None), (ids(0..64), 3));
    assert_eq!(files(Some(0)), (ids(1..65), 2), "left out of those kept");
    assert_eq!(files(Some(66)), (ids(0..64), 2), "left out of the rest");
    assert_eq!(files(Some(99)), (ids(0..64), 3), "not there");
}

#[test]
fn an_entry_that_is_not_a_regular_file_does_not_use_up_the_limit() {
    let tmp = dir_with((1..=FLEET_PROPOSAL_MAX_FILES).map(|i| format!("{i:032x}.yaml")));
    std::fs::create_dir(tmp.path().join(format!("{:032x}.yaml", 0))).unwrap();
    let dir = crate::pinned_dir::PinnedDir::open(tmp.path()).unwrap();
    let files = proposal_files(&dir, None).unwrap();
    assert_eq!((files.ids.len(), files.unread), (64, 0));
    assert_eq!(files.ids[0], format!("{:032x}", 1));
}

#[test]
fn only_names_with_a_proposal_id_are_listed() {
    let old = "0123456789ab";
    let new = "0123456789abcdef0123456789abcdef";
    let names = [old, new, "notes"].map(|s| format!("{s}.yaml"));
    let tmp = dir_with(
        names
            .into_iter()
            .chain([".council.lock".into(), new.into()]),
    );
    let dir = crate::pinned_dir::PinnedDir::open(tmp.path()).unwrap();
    let files = proposal_files(&dir, None).unwrap();
    assert_eq!((files.ids, files.unread), (vec![old.into(), new.into()], 0));
}
