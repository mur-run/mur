use super::*;

#[path = "proposal_size_tests.rs"]
mod size;

#[path = "proposal_count_tests.rs"]
mod count;

#[path = "proposal_schedule_tests.rs"]
mod schedule;

/// The reviewable proposals `mur fleet proposal list` would show.
fn find(home: &Path, agent: Option<&str>) -> Vec<Found> {
    list(home, agent).found
}

thread_local! {
    /// How many proposal files this thread has read.
    pub(super) static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn find_legacy(home: &Path, agent: Option<&str>) -> Vec<LegacyProposal> {
    list(home, agent).legacy
}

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
    let (found, _dir) = get(home, "coder", id).unwrap();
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
fn widening_the_router_or_limits_needs_the_explicit_flag() {
    let wider = "name: council\nchannel_id: fleet-council\nmembers: [a, b]\nrouter: b\n\
                 limits:\n  cost_usd: 50\n";
    let (tmp, id) = setup(CURRENT, wider);
    let home = tmp.path();
    assert!(shown(home, &id).contains("changes router, limits"));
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
    let newest = history.join("fleet.29990000.yaml");
    std::fs::write(&newest, "x").unwrap();
    prune_history(history, &newest);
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

// ── Review of PR #3009: inputs from the proposal file or the command line
// never pick a path outside the places they name. ──

#[test]
fn decline_refuses_an_id_that_is_not_a_proposal_id() {
    let (tmp, _id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let victim = home.join("victim.yaml");
    std::fs::write(&victim, "keep").unwrap();
    for bad in [
        "../../../victim",
        "../../../fleets/council/fleet",
        "ABCDEF012345",
        "",
    ] {
        let err = cmd_decline(home, "coder", bad).unwrap_err().to_string();
        assert!(err.contains("not a proposal id"), "{bad}: {err}");
    }
    assert!(victim.exists());
    assert_eq!(on_disk(home), CURRENT);
}

#[test]
fn an_agent_name_that_is_a_path_is_refused() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    for cmd in [
        cmd_decline(home, "../agents/coder", &id),
        cmd_accept(home, "../agents/coder", &id, true),
        cmd_show(home, "../agents/coder", &id),
    ] {
        let err = cmd.unwrap_err().to_string();
        assert!(err.contains("invalid agent name"), "{err}");
    }
    assert_eq!(on_disk(home), CURRENT);
}

#[test]
fn a_fleet_name_in_the_proposal_file_is_validated_before_any_path_is_built() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    // A real fleet outside `fleets/`, reachable only by traversal.
    let outside = home.join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("fleet.yaml"), CURRENT).unwrap();
    let p = FleetProposal {
        fleet: "../elsewhere".into(),
        base_sha256: content_sha256(CURRENT.as_bytes()),
        fleet_yaml: PROPOSED.into(),
        reason: None,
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

    assert!(
        find(home, None).is_empty(),
        "an invalid fleet name is never listed"
    );
    assert!(cmd_accept(home, "coder", &id, true).is_err());
    assert_eq!(
        std::fs::read_to_string(outside.join("fleet.yaml")).unwrap(),
        CURRENT
    );
    assert!(!outside.join(FLEET_HISTORY_DIR).exists());
}

#[cfg(unix)]
#[test]
fn accept_never_writes_through_a_planted_temp_file() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let victim = home.join("victim.txt");
    std::fs::write(&victim, "keep").unwrap();
    let planted = store::fleet_path(home, "council").with_extension("yaml.tmp");
    std::os::unix::fs::symlink(&victim, &planted).unwrap();
    cmd_accept(home, "coder", &id, false).unwrap();
    assert_eq!(on_disk(home), PROPOSED);
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
}

#[test]
fn a_second_accept_is_refused_while_one_is_running() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let held = hold_accept_lock(home, "council").unwrap();
    let err = cmd_accept(home, "coder", &id, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("another command is changing fleet"), "{err}");
    assert_eq!(on_disk(home), CURRENT);
    assert!(history(home).is_empty());
    drop(held);
    cmd_accept(home, "coder", &id, false).unwrap();
    assert_eq!(on_disk(home), PROPOSED);
}

/// A staged action for [`BEFORE_SWAP`].
type SwapHook = Box<dyn FnOnce(&Path)>;

thread_local! {
    /// Set by a test to make [`remove_accepted`] fail.
    pub(super) static FAIL_CLEANUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Run once by [`apply`] after the backup is synced, just before its final
    /// re-read of `fleet.yaml`.
    pub(super) static BEFORE_SWAP: std::cell::RefCell<Option<SwapHook>> =
        const { std::cell::RefCell::new(None) };
}

#[test]
fn a_proposal_that_cannot_be_cleaned_up_still_reports_the_accept() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    FAIL_CLEANUP.with(|c| c.set(true));
    let res = cmd_accept(home, "coder", &id, false);
    FAIL_CLEANUP.with(|c| c.set(false));
    res.unwrap();
    assert_eq!(on_disk(home), PROPOSED);
    let kept = history(home);
    assert_eq!(kept.len(), 1);
    assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), CURRENT);
    assert!(
        proposal_dir(home, "coder")
            .join(format!("{id}.yaml"))
            .is_file(),
        "the cleanup really failed, so the proposal is still there to decline"
    );
}

// ── Re-review of PR #3009 ──

/// A writer outside the fleet lock (a hand edit) lands after the hash check
/// and before the swap: the accept must not replace it.
#[test]
fn an_edit_that_lands_mid_accept_is_never_overwritten() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    const HAND_EDIT: &str = "name: council\nchannel_id: fleet-council\nmembers: [a, b, c]\n";
    BEFORE_SWAP.with(|h| {
        *h.borrow_mut() = Some(Box::new(|p: &Path| std::fs::write(p, HAND_EDIT).unwrap()));
    });
    let err = cmd_accept(home, "coder", &id, false)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("changed while this accept was running"),
        "{err}"
    );
    assert_eq!(on_disk(home), HAND_EDIT);
    assert!(
        history(home).is_empty(),
        "nothing replaced, nothing backed up"
    );
    assert!(
        proposal_dir(home, "coder")
            .join(format!("{id}.yaml"))
            .is_file()
    );
}

/// `mur fleet` edits take the same lock, so an accept never interleaves with
/// one: while an edit holds it, accept is refused and the edit is kept.
#[test]
fn accept_and_fleet_edits_share_one_lock() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let held = store::lock_fleet(home, "council", store::LockWait::Try).unwrap();
    let err = cmd_accept(home, "coder", &id, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("another command is changing fleet"), "{err}");
    assert_eq!(on_disk(home), CURRENT);
    drop(held);

    let accept_lock = hold_accept_lock(home, "council").unwrap();
    assert!(
        store::lock_fleet(home, "council", store::LockWait::Try)
            .unwrap_err()
            .is::<store::LockBusy>(),
        "an edit sees the accept's hold"
    );
    drop(accept_lock);
}

/// Only contention reads as "busy"; a lock that cannot be taken at all says
/// why and where, so the user does not retry it forever.
#[cfg(unix)]
#[test]
fn a_lock_that_cannot_be_opened_is_not_reported_as_busy() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    // A directory where the lock file goes: opening it fails for every user,
    // root included.
    std::fs::create_dir(store::fleet_dir(home, "council").join(store::FLEET_LOCK_FILE)).unwrap();
    let err = format!("{:#}", cmd_accept(home, "coder", &id, false).unwrap_err());
    assert!(!err.contains("another command"), "{err}");
    assert!(err.contains(store::FLEET_LOCK_FILE), "{err}");
    assert_eq!(on_disk(home), CURRENT);
}

// ── Third review of PR #3009: the final check sits right before the swap ──

/// The edit lands after the backup is written and synced — the last moment
/// before the rename. It is kept, the proposal is kept, and the history that
/// was there before is untouched (no prune, no stray backup).
#[test]
fn an_edit_after_the_backup_is_written_is_never_overwritten() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let hist = store::fleet_dir(home, "council").join(FLEET_HISTORY_DIR);
    std::fs::create_dir_all(&hist).unwrap();
    let mut before: Vec<PathBuf> = (0..FLEET_HISTORY_KEEP)
        .map(|i| {
            let p = hist.join(format!("fleet.2020{i:04}.yaml"));
            std::fs::write(&p, "old").unwrap();
            p
        })
        .collect();
    before.sort();
    const HAND_EDIT: &str = "name: council\nchannel_id: fleet-council\nmembers: [a, b, c]\n";
    let seen = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let seen2 = seen.clone();
    let hist2 = hist.clone();
    BEFORE_SWAP.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |p: &Path| {
            seen2.set(std::fs::read_dir(&hist2).unwrap().count());
            std::fs::write(p, HAND_EDIT).unwrap();
        }));
    });
    let err = cmd_accept(home, "coder", &id, false)
        .unwrap_err()
        .to_string();
    assert_eq!(
        seen.get(),
        FLEET_HISTORY_KEEP + 1,
        "the hook runs after the backup is on disk"
    );
    assert!(
        err.contains("changed while this accept was running"),
        "{err}"
    );
    assert_eq!(on_disk(home), HAND_EDIT);
    let mut after = history(home);
    after.sort();
    assert_eq!(after, before, "old history kept, the fresh backup dropped");
    assert!(
        proposal_dir(home, "coder")
            .join(format!("{id}.yaml"))
            .is_file()
    );
}

/// A successful accept still bounds the history, after the swap.
#[test]
fn a_successful_accept_still_prunes_history() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let hist = store::fleet_dir(home, "council").join(FLEET_HISTORY_DIR);
    std::fs::create_dir_all(&hist).unwrap();
    for i in 0..FLEET_HISTORY_KEEP {
        std::fs::write(hist.join(format!("fleet.2020{i:04}.yaml")), "old").unwrap();
    }
    cmd_accept(home, "coder", &id, false).unwrap();
    assert_eq!(on_disk(home), PROPOSED);
    let h = history(home);
    assert_eq!(h.len(), FLEET_HISTORY_KEEP);
    assert!(!h.iter().any(|p| p.ends_with("fleet.20200000.yaml")));
    assert!(
        h.iter()
            .any(|p| std::fs::read_to_string(p).unwrap() == CURRENT)
    );
}

// ── Fourth review of PR #3009 ──

/// A backup that sorts before every older one — the clock stepped back — is
/// still the one version prune never takes.
#[test]
fn prune_never_drops_the_backup_it_was_called_for() {
    let tmp = tempfile::tempdir().unwrap();
    let history = tmp.path();
    for i in 0..FLEET_HISTORY_KEEP {
        std::fs::write(history.join(format!("fleet.2026{i:04}.yaml")), "x").unwrap();
    }
    let newest = history.join("fleet.19700101.yaml");
    std::fs::write(&newest, "just replaced").unwrap();
    prune_history(history, &newest);
    assert!(
        newest.is_file(),
        "the fresh backup survives a stepped-back clock"
    );
    assert_eq!(
        std::fs::read_dir(history).unwrap().count(),
        FLEET_HISTORY_KEEP
    );
}

/// Adding or removing a member through a proposal would leave the signed
/// channel's participants behind: refused even with --allow-sensitive.
#[test]
fn a_roster_change_is_never_accepted_through_a_proposal() {
    for roster in ["[a, b, c]", "[a]"] {
        let proposed = PROPOSED.replace("[a, b]", roster);
        let (tmp, id) = setup(CURRENT, &proposed);
        let home = tmp.path();
        assert!(shown(home, &id).contains("CANNOT BE ACCEPTED"));
        let err = cmd_accept(home, "coder", &id, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("mur fleet "), "{roster}: {err}");
        assert_eq!(on_disk(home), CURRENT);
        assert!(history(home).is_empty());
    }
}

/// Reordering is not a roster change: the channel holds a set.
#[test]
fn reordering_members_is_not_a_roster_change() {
    let (tmp, id) = setup(CURRENT, &PROPOSED.replace("[a, b]", "[b, a]"));
    cmd_accept(tmp.path(), "coder", &id, true).unwrap();
}

/// Turning a manual fleet into a scheduled one needs the explicit flag.
#[test]
fn scheduling_a_fleet_needs_the_explicit_flag() {
    let scheduled = format!("{PROPOSED}loop:\n  trigger: \"0 * * * *\"\n");
    let (tmp, id) = setup(CURRENT, &scheduled);
    let home = tmp.path();
    assert!(shown(home, &id).contains("changes loop"));
    let err = cmd_accept(home, "coder", &id, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("--allow-sensitive"), "{err}");
    assert_eq!(on_disk(home), CURRENT);
}

/// Agent text reaches the reviewer's terminal escaped: no escape sequence,
/// carriage return or bidi override survives, and the diff keeps its lines.
#[test]
fn agent_text_cannot_drive_the_reviewers_terminal() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    std::fs::create_dir_all(store::fleet_dir(home, "council")).unwrap();
    std::fs::write(store::fleet_path(home, "council"), CURRENT).unwrap();
    let p = FleetProposal {
        fleet: "council".into(),
        base_sha256: content_sha256(CURRENT.as_bytes()),
        fleet_yaml: PROPOSED.replace("task: two", "task: \"two\u{202E}\u{061C}\u{2060}\""),
        reason: Some("ok\x1b[2J\x1b]0;pwned\x07\rlooks safe".into()),
        reply_to: None,
        proposed_at: "2026-01-01T00:00:00Z\x1b[1A".into(),
    };
    let id = p.id();
    let dir = proposal_dir(home, "coder");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{id}.yaml")),
        serde_yaml_ng::to_string(&p).unwrap(),
    )
    .unwrap();
    let text = shown(home, &id);
    for bad in ['\x1b', '\x07', '\r', '\u{202E}', '\u{061C}', '\u{2060}'] {
        assert!(!text.contains(bad), "{bad:?} leaked: {text:?}");
    }
    assert!(text.contains("\\u{1b}[2J"), "{text}");
    assert!(
        text.contains("\n-  - {id: s, member: a, task: one}"),
        "{text}"
    );
}

/// The agent swaps its proposal directory for a link into another agent's:
/// nothing there is listed, shown or deleted on its behalf.
#[cfg(unix)]
#[test]
fn a_symlinked_proposal_dir_is_never_followed() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let real = proposal_dir(home, "coder");
    let other = proposal_dir(home, "victim");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::rename(&real, &other).unwrap();
    std::os::unix::fs::symlink(&other, &real).unwrap();
    assert!(find(home, Some("coder")).is_empty());
    assert!(cmd_show(home, "coder", &id).is_err());
    assert!(cmd_decline(home, "coder", &id).is_err());
    assert!(cmd_accept(home, "coder", &id, true).is_err());
    assert!(other.join(format!("{id}.yaml")).is_file());
    assert_eq!(on_disk(home), CURRENT);
}

/// A proposal file that is a link — even to a valid proposal — is not one.
#[cfg(unix)]
#[test]
fn a_symlinked_proposal_file_is_never_read_or_removed_through() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let dir = proposal_dir(home, "coder");
    let target = home.join("elsewhere.yaml");
    std::fs::rename(dir.join(format!("{id}.yaml")), &target).unwrap();
    std::os::unix::fs::symlink(&target, dir.join(format!("{id}.yaml"))).unwrap();
    assert!(find(home, None).is_empty());
    assert!(cmd_decline(home, "coder", &id).is_err());
    assert!(target.is_file());
}

/// Accept removes the proposal through the handle it read it from: a
/// directory swapped in after the read loses nothing.
#[cfg(unix)]
#[test]
fn accept_cleanup_goes_through_the_pinned_dir() {
    let (tmp, id) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let real = proposal_dir(home, "coder");
    let decoy = home.join("decoy");
    std::fs::create_dir_all(&decoy).unwrap();
    std::fs::write(decoy.join(format!("{id}.yaml")), "keep").unwrap();
    let moved = home.join("moved");
    let (r2, d2, m2) = (real.clone(), decoy.clone(), moved.clone());
    BEFORE_SWAP.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |_p: &Path| {
            std::fs::rename(&r2, &m2).unwrap();
            std::os::unix::fs::symlink(&d2, &r2).unwrap();
        }));
    });
    cmd_accept(home, "coder", &id, false).unwrap();
    assert_eq!(on_disk(home), PROPOSED);
    assert_eq!(
        std::fs::read_to_string(decoy.join(format!("{id}.yaml"))).unwrap(),
        "keep"
    );
    assert!(
        !moved.join(format!("{id}.yaml")).exists(),
        "the read file is gone"
    );
}

/// Review of PR #3025: both `alpha/fleet.yaml` and its proposal say
/// `name: beta`. Review used to pass and accept installed a file that
/// `load_fleet` refuses; now neither admits it.
#[test]
fn a_proposal_for_a_file_naming_another_fleet_is_refused() {
    let wrong = |s: &str| s.replace("name: council", "name: beta");
    let (tmp, _) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    std::fs::write(store::fleet_path(home, "council"), wrong(CURRENT)).unwrap();
    let id = write_proposal(home, &wrong(CURRENT), &wrong(PROPOSED));
    let err = format!("{:#}", cmd_accept(home, "coder", &id, true).unwrap_err());
    assert!(err.contains("names fleet 'beta'"), "{err}");
    assert_eq!(on_disk(home), wrong(CURRENT), "fleet.yaml untouched");
}

/// Review of PR #3025: a proposal written with the old 12-digit id is listed
/// for discarding, explained by show/accept, and removable by decline —
/// never silently invisible.
#[test]
fn a_proposal_with_an_old_id_is_reported_and_can_be_declined() {
    let (tmp, _) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let old = "0123456789ab";
    let path = proposal_dir(home, "coder").join(format!("{old}.yaml"));
    let original = std::fs::read_dir(proposal_dir(home, "coder"))
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path();
    // The reason is the agent's text: it is shown, and shown inert.
    let body = std::fs::read_to_string(original).unwrap();
    let body = body.replace("reason: step s should say two", "reason: \"sneaky \\e[2J\"");
    assert!(body.contains("sneaky"), "fixture carries a reason: {body}");
    std::fs::write(&path, body).unwrap();
    let legacy = find_legacy(home, None);
    assert_eq!(legacy.len(), 1, "{legacy:?}");
    assert_eq!(
        (legacy[0].agent.as_str(), legacy[0].id.as_str()),
        ("coder", old)
    );
    assert_eq!(
        legacy[0].fleet.as_deref(),
        Some("council"),
        "shows what it proposed"
    );
    assert_eq!(legacy[0].reason.as_deref(), Some("sneaky \u{1b}[2J"));
    let shown = legacy_entry(&legacy[0]);
    assert!(!shown.contains('\u{1b}'), "{shown:?}");
    assert!(shown.contains("sneaky \\u{1b}[2J"), "{shown:?}");
    assert!(shown.contains("fleet 'council'"), "{shown:?}");
    assert!(
        shown.contains(&format!("mur fleet proposal decline coder {old}")),
        "{shown:?}"
    );
    for err in [
        cmd_show(home, "coder", old).unwrap_err(),
        cmd_accept(home, "coder", old, true).unwrap_err(),
    ] {
        let err = err.to_string();
        assert!(err.contains("propose the change again"), "{err}");
        assert!(err.contains("mur fleet proposal decline"), "{err}");
    }
    cmd_decline(home, "coder", old).unwrap();
    assert!(!path.exists());
    assert!(find_legacy(home, None).is_empty());
    assert_eq!(on_disk(home), CURRENT);
}

/// Review of PR #3039: an old-id name that is not a regular file is not a
/// proposal — decline would refuse it — so list must not offer it either.
#[cfg(unix)]
#[test]
fn an_old_id_link_or_fifo_is_not_listed() {
    let (tmp, _) = setup(CURRENT, PROPOSED);
    let home = tmp.path();
    let dir = proposal_dir(home, "coder");
    // The link leads to a proposal that would list fine if it were followed.
    let real = std::fs::read_dir(&dir).unwrap().flatten().next().unwrap();
    let target = home.join("elsewhere.yaml");
    std::fs::copy(real.path(), &target).unwrap();
    std::os::unix::fs::symlink(&target, dir.join("0123456789ab.yaml")).unwrap();
    let fifo = std::process::Command::new("mkfifo")
        .arg(dir.join("0123456789ac.yaml"))
        .status()
        .unwrap();
    assert!(fifo.success());
    assert!(
        find_legacy(home, None).is_empty(),
        "{:?}",
        find_legacy(home, None)
    );
}

/// Review of PR #3039: the hand-kept list of invisible characters missed the
/// tag block (hidden-ASCII smuggling), U+180E, the soft hyphen and the
/// combining grapheme joiner. Review of PR #3042: the format category alone
/// still missed variation selectors (`Mn`) and Hangul fillers (`Lo`).
#[test]
fn every_invisible_format_character_is_escaped() {
    for c in [
        '\u{E0041}',
        '\u{E007F}',
        '\u{180E}',
        '\u{00AD}',
        '\u{034F}',
        '\u{FE0F}',
        '\u{E0100}',
        '\u{180B}',
        '\u{115F}',
        '\u{3164}',
        '\u{FFA0}',
        '\u{2028}',
        '\u{200B}',
        '\u{202E}',
        '\u{061C}',
        '\u{FEFF}',
        '\u{1B}',
        '\r',
    ] {
        let out = terminal_safe(&format!("a{c}b"));
        assert!(!out.contains(c), "{:?} passed through: {out:?}", c);
        assert!(out.contains("\\u{"), "{out:?}");
    }
    assert_eq!(
        terminal_safe("x\n\ty é 中"),
        "x\n\ty é 中",
        "plain text is untouched"
    );
}
