use super::*;

const CURRENT: &str = "name: council\nchannel_id: fleet-council\nmembers: [a, b]\n\
procedure:\n  - {id: s, member: a, task: one}\n";
const PROPOSED: &str = "name: council\nchannel_id: fleet-council\nmembers: [a, b]\n\
procedure:\n  - {id: s, member: a, task: two}\n";

/// A temp MUR home with fleet `council` and one proposal from `coder` whose
/// file is `proposed`, made against `base`. Returns the home and the id.
fn setup(base: &str, proposed: &str) -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    std::fs::create_dir_all(store::fleet_dir(home, "council")).unwrap();
    std::fs::write(store::fleet_path(home, "council"), CURRENT).unwrap();
    let id = write_proposal(home, base, proposed);
    (tmp, id)
}

fn write_proposal(home: &Path, base: &str, proposed: &str) -> String {
    let p = FleetProposal {
        fleet: "council".into(),
        base_sha256: content_sha256(base.as_bytes()),
        fleet_yaml: proposed.into(),
        reason: Some("step s should say two".into()),
        reply_to: None,
        proposed_at: "2026-01-01T00:00:00Z".into(),
    };
    let id = p.id();
    let dir = proposal_dir(home, "coder");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{id}.yaml")),
        serde_yaml_ng::to_string(&p).unwrap(),
    )
    .unwrap();
    id
}

fn on_disk(home: &Path) -> String {
    std::fs::read_to_string(store::fleet_path(home, "council")).unwrap()
}

fn history(home: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(store::fleet_dir(home, "council").join(FLEET_HISTORY_DIR))
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

fn shown(home: &Path, id: &str) -> String {
    let found = get(home, "coder", id).unwrap();
    let r = review(home, &found).unwrap();
    let mut out = Vec::new();
    write_review(&found, &r, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn the_reviewer_sees_a_diff_and_the_reason() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let text = shown(tmp.path(), &id);
    assert!(text.contains("reason: step s should say two"), "{text}");
    assert!(
        text.contains("-  - {id: s, member: a, task: one}"),
        "{text}"
    );
    assert!(
        text.contains("+  - {id: s, member: a, task: two}"),
        "{text}"
    );
    assert!(!text.contains("CANNOT BE ACCEPTED"), "{text}");
}

#[test]
fn accept_replaces_the_file_and_keeps_the_previous_version() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    cmd_accept(home, "coder", &id, false).unwrap();
    assert_eq!(on_disk(home), PROPOSED);
    let kept = history(home);
    assert_eq!(kept.len(), 1);
    assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), CURRENT);
    assert!(
        find(home, Some("coder")).is_empty(),
        "accepted proposal is gone"
    );
    assert!(store::load_fleet(home, "council").is_ok());
}

#[test]
fn decline_leaves_the_file_untouched() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    cmd_decline(home, "coder", &id).unwrap();
    assert_eq!(on_disk(home), CURRENT);
    assert!(history(home).is_empty());
    assert!(find(home, None).is_empty());
}

#[test]
fn a_proposal_against_an_older_file_is_refused() {
    let (tmp, id) = setup("name: council\nchannel_id: fleet-council\n", PROPOSED);
    let home = tmp.path();
    let err = cmd_accept(home, "coder", &id, true)
        .unwrap_err()
        .to_string();
    assert!(err.contains("changed since"), "{err}");
    assert_eq!(on_disk(home), CURRENT);
    assert!(shown(home, &id).contains("CANNOT BE ACCEPTED"));
}

#[test]
fn a_proposal_that_does_not_load_cannot_be_accepted() {
    let bad = PROPOSED.replace("member: a", "member: ghost");
    let (tmp, id) = setup(CURRENT, &bad);
    let home = tmp.path();
    let err = cmd_accept(home, "coder", &id, true)
        .unwrap_err()
        .to_string();
    assert!(err.contains("does not load"), "{err}");
    assert_eq!(on_disk(home), CURRENT);
}

#[test]
fn a_proposal_edited_after_it_was_written_is_refused() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let path = proposal_dir(home, "coder").join(format!("{id}.yaml"));
    let body = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, body.replace("task: two", "task: rm -rf")).unwrap();
    let err = cmd_accept(home, "coder", &id, true)
        .unwrap_err()
        .to_string();
    assert!(err.contains("changed after it was written"), "{err}");
    assert_eq!(on_disk(home), CURRENT);
}

#[test]
fn widening_the_roster_or_limits_needs_the_explicit_flag() {
    let wider = "name: council\nchannel_id: fleet-council\nmembers: [a, b, c]\n\
                 limits:\n  cost_usd: 50\n";
    let (tmp, id) = setup(CURRENT, wider);
    let home = tmp.path();
    assert!(shown(home, &id).contains("changes members, limits"));
    let err = cmd_accept(home, "coder", &id, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("--allow-sensitive"), "{err}");
    assert_eq!(on_disk(home), CURRENT);
    cmd_accept(home, "coder", &id, true).unwrap();
    assert_eq!(on_disk(home), wider);
}

#[test]
fn a_paused_run_blocks_accept() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    std::fs::write(
        super::super::control::paused_path(home, "council"),
        "run_id: run-1\n",
    )
    .unwrap();
    let err = cmd_accept(home, "coder", &id, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("paused run"), "{err}");
    assert_eq!(on_disk(home), CURRENT);
}

#[test]
fn history_is_bounded() {
    let tmp = tempfile::tempdir().unwrap();
    let history = tmp.path();
    for i in 0..FLEET_HISTORY_KEEP + 3 {
        std::fs::write(history.join(format!("fleet.2026{i:04}.yaml")), "x").unwrap();
    }
    std::fs::write(history.join("notes.txt"), "keep").unwrap();
    prune_history(history);
    let mut left: Vec<String> = std::fs::read_dir(history)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left.len(), FLEET_HISTORY_KEEP + 1);
    assert!(left.contains(&"notes.txt".to_string()));
    assert!(
        !left.contains(&"fleet.20260000.yaml".to_string()),
        "oldest goes first"
    );
}
