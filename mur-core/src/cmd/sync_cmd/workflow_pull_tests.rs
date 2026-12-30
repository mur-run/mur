use super::*;
use std::fs;

fn wf(description: &str) -> String {
    format!("name: demo\ndescription: {description}\ncontent: body\nsteps: []\n")
}

struct Device(tempfile::TempDir);

impl Device {
    fn new() -> Self {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("workflows")).unwrap();
        Self(d)
    }
    /// A device that has synced `content`.
    fn synced(content: &str) -> Self {
        let d = Self::new();
        d.pull(content);
        d
    }
    fn path(&self) -> PathBuf {
        self.0.path().join("workflows/demo.yaml")
    }
    fn edit(&self, content: &str) {
        fs::write(self.path(), content).unwrap();
    }
    /// Save `content` and mark it as uploaded, as a push does. A push does not
    /// parse, so unlike `synced` this also works for content a pull rejects.
    fn uploaded(&self, content: &str) {
        self.edit(content);
        let marker = synced_path(&self.0.path().join("workflows"), "demo");
        fs::write(marker, content_hash(content)).unwrap();
    }
    fn local(&self) -> String {
        fs::read_to_string(self.path()).unwrap()
    }
    fn pull(&self, server: &str) -> PullReport {
        let data = [serde_json::json!({"name": "demo", "yaml_content": server})];
        apply_pulled(self.0.path(), &data, None).unwrap()
    }
    /// The test `push_unsynced_workflows` uses to decide what to upload.
    fn would_push(&self) -> bool {
        fs::read_to_string(synced_path(&self.0.path().join("workflows"), "demo"))
            .is_ok_and(|h| h.trim() != content_hash(&self.local()))
    }
}

#[test]
fn a_new_workflow_is_written_and_not_pushed_back() {
    let d = Device::new();
    assert_eq!(d.pull(&wf("v1")).pulled, 1);
    assert_eq!(d.local(), wf("v1"));
    assert!(d.path().with_extension("synced").exists());
    assert!(!d.would_push());
}

#[test]
fn an_edit_made_only_here_survives_and_is_still_pushed() {
    let d = Device::synced(&wf("v1"));
    d.edit(&wf("mine"));
    let r = d.pull(&wf("v1"));
    assert_eq!(d.local(), wf("mine"));
    assert_eq!((r.pulled, r.kept), (0, vec!["demo".to_string()]));
    assert!(d.would_push());
}

#[test]
fn an_edit_made_only_elsewhere_is_taken() {
    let d = Device::synced(&wf("v1"));
    let r = d.pull(&wf("v2"));
    assert_eq!(d.local(), wf("v2"));
    assert!(r.conflicts.is_empty());
    assert!(!d.would_push());
}

#[test]
fn edits_on_both_sides_take_the_server_and_save_the_local_one() {
    let d = Device::synced(&wf("v1"));
    d.edit(&wf("mine"));
    let r = d.pull(&wf("v2"));
    assert_eq!(d.local(), wf("v2"));
    let [(name, saved)] = r.conflicts.as_slice() else {
        panic!("expected one conflict: {r:?}");
    };
    assert_eq!(name, "demo");
    assert_eq!(fs::read_to_string(saved).unwrap(), wf("mine"));
    assert!(!saved.starts_with(d.0.path().join("workflows")));

    // A second conflict does not replace the first saved version.
    d.edit(&wf("mine again"));
    let r = d.pull(&wf("v3"));
    assert_eq!(fs::read_to_string(saved).unwrap(), wf("mine"));
    assert_eq!(
        fs::read_to_string(&r.conflicts[0].1).unwrap(),
        wf("mine again")
    );
}

#[test]
fn a_never_synced_local_workflow_is_saved_before_being_replaced() {
    let d = Device::new();
    d.edit(&wf("mine"));
    let r = d.pull(&wf("v1"));
    assert_eq!(d.local(), wf("v1"));
    assert_eq!(fs::read_to_string(&r.conflicts[0].1).unwrap(), wf("mine"));
}

/// Older builds did not update the marker on a pull.
#[test]
fn a_stale_marker_is_repaired_when_both_sides_match() {
    let d = Device::synced(&wf("v1"));
    d.edit(&wf("v2"));
    let r = d.pull(&wf("v2"));
    assert!(r.kept.is_empty() && r.conflicts.is_empty() && r.pulled == 0);
    assert!(!d.would_push());
}

/// Moving the mtime makes every sync reindex (#2326).
#[test]
fn identical_content_leaves_the_file_untouched() {
    let d = Device::synced(&wf("v1"));
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    let f = fs::File::options().write(true).open(d.path()).unwrap();
    f.set_modified(old).unwrap();
    d.pull(&wf("v1"));
    assert_eq!(fs::metadata(d.path()).unwrap().modified().unwrap(), old);
}

/// No saved copy, no overwrite.
#[test]
fn the_local_edit_stays_when_it_cannot_be_saved() {
    let d = Device::synced(&wf("v1"));
    d.edit(&wf("mine"));
    fs::write(d.0.path().join(CONFLICTS_DIR), "not a directory").unwrap();
    let data = [serde_json::json!({"name": "demo", "yaml_content": wf("v2")})];
    let r = apply_pulled(d.0.path(), &data, None).unwrap();
    assert_eq!(r.failed[0].0, "demo");
    assert_eq!(d.local(), wf("mine"));
}

/// A conflict claims the server's version is in use.
#[test]
fn a_failed_replacement_is_not_reported_as_a_conflict() {
    let d = Device::synced(&wf("v1"));
    d.edit(&wf("mine"));
    // Blocks the temporary file, after the local version was saved.
    let tmp = format!("yaml.{}.tmp", std::process::id());
    fs::create_dir(d.path().with_extension(tmp)).unwrap();
    let r = d.pull(&wf("v2"));
    assert_eq!(d.local(), wf("mine"));
    assert_eq!((r.pulled, r.conflicts.len()), (0, 0));
    assert_eq!(r.not_applied().collect::<Vec<_>>(), ["demo"]);
    let copies = fs::read_dir(d.0.path().join(CONFLICTS_DIR)).unwrap();
    let copies: Vec<_> = copies.map(|c| c.unwrap().path()).collect();
    let [copy] = copies.as_slice() else {
        panic!("expected one saved copy: {copies:?}");
    };
    assert_eq!(fs::read_to_string(copy).unwrap(), wf("mine"));
    let reason = &r.failed[0].1;
    assert!(reason.contains(&copy.display().to_string()), "{reason}");
}

/// The path taken where the filesystem cannot swap, such as on Windows.
#[test]
fn a_failed_rename_names_the_edit_it_saved() {
    let d = Device::new();
    d.edit(&wf("saved meanwhile"));
    let missing = d.0.path().join("missing.tmp");
    let save = |found: &[u8]| save_conflict(d.0.path(), "demo", found).map(Some);
    let e = rename_over(&missing, &d.path(), save).unwrap_err();
    let copy = save(wf("saved meanwhile").as_bytes()).unwrap().unwrap();
    let e = format!("{e:#}");
    assert!(e.contains(&copy.display().to_string()), "{e}");
    assert_eq!(d.local(), wf("saved meanwhile"));
}

#[test]
fn unparseable_and_unsafe_entries_are_not_written() {
    let d = Device::new();
    let data = [
        serde_json::json!({"name": "bad", "yaml_content": "steps: ["}),
        serde_json::json!({"name": "..", "yaml_content": wf("v1")}),
        serde_json::json!({"name": "-x", "yaml_content": wf("v1")}),
    ];
    let r = apply_pulled(d.0.path(), &data, None).unwrap();
    assert_eq!((r.pulled, r.rejected.len()), (0, 1));
    assert_eq!(
        fs::read_dir(d.0.path().join("workflows")).unwrap().count(),
        0
    );
}

#[test]
fn a_teammates_workflow_of_the_same_name_does_not_replace_the_users_own() {
    let own = serde_json::json!({"name": "demo", "user_id": "me", "yaml_content": wf("mine")});
    let team = serde_json::json!({"name": "demo", "user_id": "you", "yaml_content": wf("theirs")});
    for data in [[own.clone(), team.clone()], [team, own]] {
        let d = Device::synced(&wf("mine"));
        let r = apply_pulled(d.0.path(), &data, Some("me")).unwrap();
        assert_eq!(d.local(), wf("mine"));
        assert_eq!(r.pulled, 0);
    }
}

/// The hash alone cannot tell this edit from no edit.
#[test]
fn an_edit_that_restores_the_synced_content_is_saved() {
    let d = Device::synced(&wf("v1"));
    d.edit(&wf("v1"));
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    let f = fs::File::options().write(true).open(d.path()).unwrap();
    f.set_modified(later).unwrap();
    let r = d.pull(&wf("v2"));
    assert_eq!(d.local(), wf("v2"));
    assert_eq!(fs::read_to_string(&r.conflicts[0].1).unwrap(), wf("v1"));
}

fn replace_demo(d: &Device, seen: Option<&str>) -> Option<PathBuf> {
    replace(d.0.path(), "demo", &d.path(), &wf("v2"), seen).unwrap()
}

#[test]
fn an_edit_saved_while_the_pull_runs_is_kept_as_a_conflict() {
    for seen in [Some(wf("v1")), None] {
        let d = Device::synced(&wf("v1"));
        d.edit(&wf("saved meanwhile"));
        let saved = replace_demo(&d, seen.as_deref()).unwrap();
        assert_eq!(fs::read_to_string(saved).unwrap(), wf("saved meanwhile"));
        assert_eq!(d.local(), wf("v2"));
    }
}

#[test]
fn replacing_what_was_read_saves_nothing_and_leaves_no_temp_file() {
    let d = Device::synced(&wf("v1"));
    assert_eq!(replace_demo(&d, Some(&wf("v1"))), None);
    // Another process already wrote the same server version.
    assert_eq!(replace_demo(&d, Some(&wf("v1"))), None);
    fs::remove_file(d.path()).unwrap();
    assert_eq!(replace_demo(&d, None), None);
    assert_eq!(d.local(), wf("v2"));
    let left = fs::read_dir(d.0.path().join("workflows")).unwrap().count();
    assert_eq!(left, 3, "only demo.yaml and its two markers");
}

#[test]
fn one_unreadable_workflow_does_not_stop_the_rest_or_hide_a_conflict() {
    let d = Device::synced(&wf("v1"));
    d.edit(&wf("mine"));
    fs::create_dir(d.0.path().join("workflows/broken.yaml")).unwrap();
    let data = ["demo", "broken", "last"]
        .map(|n| serde_json::json!({"name": n, "yaml_content": wf("v2")}));
    let r = apply_pulled(d.0.path(), &data, None).unwrap();
    assert_eq!((r.pulled, r.conflicts.len()), (2, 1));
    assert_eq!(r.failed.len(), 1);
    assert_eq!(r.failed[0].0, "broken");
}

/// Without the account, the more recent entry could be a teammate's.
#[test]
fn a_name_several_people_use_is_left_alone_when_the_account_is_unknown() {
    let own = serde_json::json!({"name": "demo", "user_id": "me", "yaml_content": wf("v2")});
    let team = serde_json::json!({"name": "demo", "user_id": "you", "yaml_content": wf("theirs")});
    let d = Device::synced(&wf("v1"));
    d.edit(&wf("mine"));
    let r = apply_pulled(d.0.path(), &[team, own], None).unwrap();
    assert_eq!(d.local(), wf("mine"));
    assert_eq!(r.pulled, 0);
    assert_eq!(r.not_applied().collect::<Vec<_>>(), ["demo"]);
}

/// Uploading over content this version cannot read could lose a newer one.
#[test]
fn only_an_unparseable_entry_of_the_user_holds_back_the_local_one() {
    let entry = |owner: &str| serde_json::json!({"name": "demo", "user_id": owner, "yaml_content": "steps: ["});
    for (owner, user, held) in [
        ("me", Some("me"), true),
        ("you", None, true),
        ("you", Some("me"), false),
    ] {
        let d = Device::synced(&wf("v1"));
        d.edit(&wf("mine"));
        let r = apply_pulled(d.0.path(), &[entry(owner)], user).unwrap();
        assert_eq!(d.local(), wf("mine"));
        assert_eq!(r.rejected.len(), 1);
        assert_eq!(r.not_applied().any(|n| n == "demo"), held);
    }
}

#[test]
fn an_unparseable_version_synced_from_here_is_reported_until_it_is_edited() {
    let d = Device::new();
    d.uploaded("steps: [");
    let r = d.pull("steps: [");
    assert_eq!((r.rejected.len(), r.kept.len()), (1, 0));
    d.edit(&wf("fixed"));
    let r = d.pull("steps: [");
    assert_eq!((r.rejected.len(), r.kept.len()), (0, 1));
    assert_eq!(r.not_applied().count(), 0);
    assert_eq!(d.local(), wf("fixed"));
    assert!(d.would_push());
}

/// `mur workflow delete` also removes the local file, so following such advice
/// would lose both versions.
#[test]
fn the_help_for_unreadable_workflows_does_not_suggest_deleting() {
    assert!(!UNREADABLE_HELP.contains("delete"));
    assert!(UNREADABLE_HELP.contains("mur update"));
}

#[test]
fn only_uploads_that_were_held_back_are_reported() {
    let names = HeldBack::Names(["demo".to_string()].into());
    for (held_back, held) in [
        (HeldBack::Nothing, false),
        (names, true),
        (HeldBack::All, true),
    ] {
        let mut skipped = Vec::new();
        assert_eq!(held_back.hold("demo", &mut skipped), held);
        let notice = held_back.notice(&skipped);
        assert_eq!(notice.is_some_and(|n| n.contains("demo")), held);
        assert_eq!(held_back.notice(&[]), None);
    }
}
