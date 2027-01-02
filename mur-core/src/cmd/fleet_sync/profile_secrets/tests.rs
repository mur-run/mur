use super::super::*;
use super::profile_for_device;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

const SECRET_REF: &str = "https://bob:s3cret@git.example.com/o/tools.git?token=t0ken";
const SHAREABLE_REF: &str = "https://git.example.com/o/tools.git";

/// A profile body with one add-on, plus a field this build does not know.
fn profile_with_fetch_ref(fetch_ref: &str) -> String {
    format!(
        "id: agent-scout\nname: scout\nfrom_a_newer_mur: kept\naddons:\n- id: tools\n  source: claude-local:tools@1.0.0\n  enabled: true\n  fetch_ref: {fetch_ref}\n"
    )
}

fn seed_scout(mur: &Path, body: &str) -> PathBuf {
    let dir = mur.join("agents/scout");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("profile.yaml");
    fs::write(&path, body).unwrap();
    path
}

fn pulled_scout(body: String) -> FleetEntity {
    FleetEntity {
        logical_id: profile_logical_id(&body).unwrap_or_default(),
        content_hash: "h".into(),
        version: 2,
        deleted: false,
        payload: Some(body),
    }
}

fn fetch_ref_of(body: &str) -> String {
    let v: serde_yaml_ng::Value = serde_yaml_ng::from_str(body).unwrap();
    v["addons"][0]["fetch_ref"].as_str().unwrap().to_string()
}

#[test]
fn profile_push_drops_credentials_from_addon_fetch_ref() {
    let mur = tempdir().unwrap();
    let on_disk = profile_with_fetch_ref(SECRET_REF);
    let path = seed_scout(mur.path(), &on_disk);

    let changes = build_fleet_profile_changes(mur.path(), &BTreeMap::new()).unwrap();

    let payload = changes[0].payload.as_ref().unwrap();
    assert_eq!(fetch_ref_of(payload), SHAREABLE_REF);
    assert!(payload.contains("from_a_newer_mur: kept"));
    assert_eq!(fs::read_to_string(path).unwrap(), on_disk);
}

/// The hash recorded by a build that uploaded the token must not make this one
/// skip the profile, or the server would keep the token.
#[test]
fn profile_push_replaces_an_already_uploaded_token_once() {
    let mur = tempdir().unwrap();
    let on_disk = profile_with_fetch_ref(SECRET_REF);
    seed_scout(mur.path(), &on_disk);
    let entry = |content_hash: String| {
        BTreeMap::from([(
            "agent-scout".to_string(),
            FleetManifestEntry {
                content_hash,
                version: 1,
                events_tail: 0,
                ..Default::default()
            },
        )])
    };

    let changes = build_fleet_profile_changes(mur.path(), &entry(hash(&on_disk))).unwrap();
    assert_eq!(changes.len(), 1);

    let again =
        build_fleet_profile_changes(mur.path(), &entry(changes[0].content_hash.clone())).unwrap();
    assert!(again.is_empty());
}

#[test]
fn profile_push_skips_a_profile_it_cannot_check() {
    let mur = tempdir().unwrap();
    seed_scout(
        mur.path(),
        &format!("id: agent-scout\nname: scout\naddons: [\n  fetch_ref: {SECRET_REF}\n"),
    );

    let changes = build_fleet_profile_changes(mur.path(), &BTreeMap::new()).unwrap();

    assert!(changes.is_empty());
}

#[test]
fn profile_pull_keeps_the_local_credentials_for_the_same_source() {
    let mur = tempdir().unwrap();
    let path = seed_scout(mur.path(), &profile_with_fetch_ref(SECRET_REF));
    let remote = profile_with_fetch_ref(SHAREABLE_REF).replace("enabled: true", "enabled: false");

    apply_fleet_pull(
        mur.path(),
        FleetEntityType::AgentProfile,
        &[pulled_scout(remote)],
    )
    .unwrap();

    let written = fs::read_to_string(path).unwrap();
    assert_eq!(fetch_ref_of(&written), SECRET_REF);
    assert!(written.contains("enabled: false"), "remote edit applied");
    assert!(written.contains("from_a_newer_mur: kept"));
}

#[test]
fn profile_pull_does_not_carry_credentials_to_another_source() {
    let mur = tempdir().unwrap();
    let path = seed_scout(mur.path(), &profile_with_fetch_ref(SECRET_REF));
    let moved = "https://elsewhere.example.com/o/tools.git";

    apply_fleet_pull(
        mur.path(),
        FleetEntityType::AgentProfile,
        &[pulled_scout(profile_with_fetch_ref(moved))],
    )
    .unwrap();

    assert_eq!(fetch_ref_of(&fs::read_to_string(path).unwrap()), moved);
}

/// An older build on another device may have uploaded a token that has since
/// been revoked. It must not replace what this device uses for that source.
#[test]
fn profile_pull_prefers_the_local_fetch_ref_over_an_uploaded_token() {
    let rotated = "https://bob:rotated@git.example.com/o/tools.git";
    for local in [rotated, SHAREABLE_REF] {
        let mur = tempdir().unwrap();
        let path = seed_scout(mur.path(), &profile_with_fetch_ref(local));

        apply_fleet_pull(
            mur.path(),
            FleetEntityType::AgentProfile,
            &[pulled_scout(profile_with_fetch_ref(SECRET_REF))],
        )
        .unwrap();

        assert_eq!(fetch_ref_of(&fs::read_to_string(path).unwrap()), local);
    }
}

/// Upload removes a personal ssh login but keeps the shared `git@`, so the same
/// repository can arrive with another login than the one that works here.
#[test]
fn profile_pull_keeps_the_local_ssh_login_for_the_same_source() {
    let [shared, personal, bare] =
        ["git@", "alice@", ""].map(|login| format!("ssh://{login}git.example.com/o/tools.git"));
    for (local, pulled) in [(&shared, &bare), (&shared, &personal), (&personal, &shared)] {
        let written = profile_for_device(
            &profile_with_fetch_ref(pulled),
            Some(&profile_with_fetch_ref(local)),
        )
        .unwrap();
        assert_eq!(&fetch_ref_of(&written), local, "pulled {pulled}");
    }
}

/// A local URL without a login has nothing of this device's to keep, and may
/// have lost its `git@` to an earlier pull. The pulled one repairs it.
#[test]
fn profile_pull_restores_the_shared_ssh_login() {
    let [shared, personal, bare] =
        ["git@", "alice@", ""].map(|login| format!("ssh://{login}git.example.com/o/tools.git"));
    for (pulled, expected) in [(&shared, &shared), (&personal, &bare), (&bare, &bare)] {
        let written = profile_for_device(
            &profile_with_fetch_ref(pulled),
            Some(&profile_with_fetch_ref(&bare)),
        )
        .unwrap();
        assert_eq!(&fetch_ref_of(&written), expected, "pulled {pulled}");
    }
}

/// A profile body whose `on_error` holds `targets` (YAML flow items).
fn profile_with_on_error(targets: &str) -> String {
    format!(
        "schema: 2\nid: AID\nname: rev\nfrom_newer_mur: keep-me\n\
         notifications:\n  on_task_complete: []\n  on_error: [{targets}]\n"
    )
}

const WEBHOOK: &str = "{target: webhook, url: 'https://hooks.example.com/s3cret', auth: t0ken}";
const WEBPUSH: &str = "{target: webpush, url: 'https://push.example.com/s3cret'}";
/// Names an env var, so it is a reference and may travel.
const SLACK: &str = "{target: slack, webhook_url_env: SLACK_URL}";

fn on_error_kinds(body: &str) -> Vec<String> {
    let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(body).unwrap();
    doc["notifications"]["on_error"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|t| t["target"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn profile_upload_leaves_out_notification_targets_with_plaintext_secrets() {
    let body = profile_with_on_error(&format!("{WEBHOOK}, {SLACK}, {WEBPUSH}"));
    let uploaded = profile_for_upload(body).unwrap().0;
    assert!(!uploaded.contains("s3cret") && !uploaded.contains("t0ken"));
    assert_eq!(on_error_kinds(&uploaded), ["slack"]);
    assert!(uploaded.contains("from_newer_mur: keep-me"));
}

#[test]
fn profile_pull_keeps_this_devices_secret_notification_targets() {
    let local = profile_with_on_error(WEBHOOK);
    let pulled = profile_with_on_error(SLACK);
    let written = profile_for_device(&pulled, Some(&local)).unwrap();
    assert_eq!(on_error_kinds(&written), ["slack", "webhook"]);
    assert!(written.contains("https://hooks.example.com/s3cret"));
}

/// An older build may have uploaded a webhook this device has since replaced.
#[test]
fn profile_pull_prefers_the_local_webhook_over_an_uploaded_one() {
    let local = profile_with_on_error(&WEBHOOK.replace("s3cret", "r0tated"));
    let pulled = profile_with_on_error(WEBHOOK);
    let written = profile_for_device(&pulled, Some(&local)).unwrap();
    assert_eq!(on_error_kinds(&written), ["webhook"]);
    assert!(written.contains("r0tated") && !written.contains("s3cret"));
}

#[test]
fn profile_pull_restores_targets_into_a_profile_without_notifications() {
    let local = profile_with_on_error(WEBHOOK);
    let written = profile_for_device("id: AID\nname: rev\n", Some(&local)).unwrap();
    assert_eq!(on_error_kinds(&written), ["webhook"]);
}

fn pull(mur: &Path, body: &str) -> ApplyReport {
    apply_fleet_pull(
        mur,
        FleetEntityType::AgentProfile,
        &[pulled_scout(body.to_string())],
    )
    .unwrap()
}

/// `profile_with_on_error`, stored where `seed_scout` puts it.
fn scout_with_on_error(targets: &str) -> String {
    profile_with_on_error(targets).replace("name: rev", "name: scout")
}

const UNKNOWN_KIND: &str = "{target: pager, key: s3cret}";

#[test]
fn profile_pull_it_cannot_apply_leaves_the_local_file_alone() {
    let good = scout_with_on_error(WEBHOOK);
    let broken = format!("{good}broken: [\n");
    let unknown = scout_with_on_error(UNKNOWN_KIND);
    let slack = scout_with_on_error(SLACK);
    let malformed = "id: AID\nname: scout\nnotifications: oops\n".to_string();
    let unparsable = "id: AID\nname: scout\nbroken: [\n".to_string();
    for (local, pulled) in [
        (&good, &malformed),
        (&good, &unparsable),
        (&good, &unknown),
        (&broken, &slack),
        (&unknown, &slack),
    ] {
        let mur = tempdir().unwrap();
        let path = seed_scout(mur.path(), local);

        let report = pull(mur.path(), pulled);

        assert_eq!(&fs::read_to_string(path).unwrap(), local);
        assert_eq!((report.written, report.skipped.len()), (0, 1));
        assert!(!report.skipped[0].reason.contains("s3cret"));
    }
}

/// Why an unknown kind is not simply kept: the agent would stop loading.
#[test]
fn a_target_of_an_unknown_kind_does_not_load() {
    let target: serde_yaml_ng::Value = serde_yaml_ng::from_str(UNKNOWN_KIND).unwrap();
    assert!(serde_yaml_ng::from_value::<mur_common::agent::NotificationTarget>(target).is_err());
}

#[test]
fn profile_pull_to_a_new_device_drops_uploaded_secrets() {
    let mur = tempdir().unwrap();
    let body = format!(
        "{}notifications:\n  on_error: [{WEBHOOK}, {SLACK}]\n",
        profile_with_fetch_ref(SECRET_REF)
    );

    assert_eq!(pull(mur.path(), &body).written, 1);

    let written = fs::read_to_string(mur.path().join("agents/scout/profile.yaml")).unwrap();
    assert_eq!(on_error_kinds(&written), ["slack"]);
    assert_eq!(fetch_ref_of(&written), SHAREABLE_REF);
    assert!(!written.contains("s3cret") && !written.contains("t0ken"));
}

#[test]
fn profile_pull_it_cannot_check_creates_nothing_on_a_new_device() {
    let mur = tempdir().unwrap();
    let report = pull(mur.path(), &scout_with_on_error(UNKNOWN_KIND));
    assert_eq!(report.skipped.len(), 1);
    assert!(!mur.path().join("agents/scout").exists());
}

#[test]
fn profile_upload_checks_events_this_build_does_not_know() {
    let body = format!("id: AID\nnotifications:\n  on_start: [{WEBHOOK}, {SLACK}]\n");
    let (uploaded, left_out) = profile_for_upload(body).unwrap();
    assert!(!uploaded.contains("s3cret") && uploaded.contains("slack"));
    assert_eq!(left_out, ["1 notifications.on_start target(s)"]);
}

#[test]
fn profile_upload_refuses_notifications_it_cannot_judge() {
    for notifications in [
        "oops".to_string(),
        format!("{{on_error: {WEBHOOK}}}"),
        format!("{{on_start: {WEBHOOK}}}"),
        format!("{{on_error: [{UNKNOWN_KIND}]}}"),
    ] {
        let err = profile_for_upload(format!("id: AID\nnotifications: {notifications}\n"))
            .expect_err(&notifications);
        assert!(!format!("{err:#}").contains("s3cret"));
    }
}

#[test]
fn profile_upload_accepts_empty_notifications() {
    for body in [
        "id: AID\nnotifications:\n",
        "id: AID\nnotifications:\n  on_error:\n",
    ] {
        let (uploaded, left_out) = profile_for_upload(body.into()).unwrap();
        assert_eq!((uploaded.as_str(), left_out.len()), (body, 0));
    }
}

/// A skipped profile is not pushed over, comes back on the next pull without
/// the ones already applied, and is released once it applies.
#[test]
fn a_skipped_profile_is_held_until_a_pull_applies_it() {
    let ent = |id: &str, version| FleetEntity {
        logical_id: id.into(),
        version,
        ..pulled_scout(String::new())
    };
    let change = |id: &str| FleetChange {
        action: "upsert".into(),
        logical_id: id.into(),
        content_hash: "h".into(),
        payload: None,
    };
    let stored = 5;
    let all = vec![ent("held", 4), ent("applied", 5)];
    let mut manifest = FleetManifest::new();
    assert_eq!(pull_since(&manifest, stored), stored);

    let skipped = [Skipped {
        id: "held".into(),
        hold: Hold::Failed,
        reason: "why".into(),
    }];
    update_held(&mut manifest, &all, &skipped);
    assert_eq!(pull_since(&manifest, stored), 0);

    // Unchanged since its last push, yet offered again for --force-local.
    let mur = tempdir().unwrap();
    let body = "id: held\nname: scout\n";
    seed_scout(mur.path(), body);
    manifest.get_mut("held").unwrap().content_hash = hash(body);
    let offered = build_fleet_profile_changes(mur.path(), &manifest).unwrap();
    assert_eq!(offered.len(), 1);

    let mut changes = vec![change("held"), change("applied")];
    drop_held(
        FleetEntityType::AgentProfile,
        &mut changes,
        &manifest,
        false,
    );
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].logical_id, "applied");

    let mut again = [all, vec![ent("new", 6)]].concat();
    retain_unapplied(&mut again, &manifest, stored);
    let ids: Vec<_> = again.iter().map(|e| e.logical_id.as_str()).collect();
    assert_eq!(ids, ["held", "new"]);

    update_held(&mut manifest, &again, &[]);
    assert_eq!(pull_since(&manifest, stored), stored);
}

#[test]
fn profile_upload_refuses_a_reference_target_with_an_unknown_setting() {
    let slack = "{target: slack, webhook_url: 'https://hooks.example.com/s3cret'}";
    let err = profile_for_upload(profile_with_on_error(slack)).unwrap_err();
    assert!(!format!("{err:#}").contains("s3cret"));
}

#[test]
fn profile_upload_cleans_the_fetch_ref_of_an_addon_without_an_id() {
    for id in ["", "id: 7, "] {
        let body = format!("id: AID\naddons: [{{{id}fetch_ref: '{SECRET_REF}'}}]\n");
        let (uploaded, left_out) = profile_for_upload(body).unwrap();
        assert_eq!(fetch_ref_of(&uploaded), SHAREABLE_REF);
        assert_eq!(left_out.len(), 1);
    }
}

#[test]
fn profile_upload_refuses_addons_it_cannot_judge() {
    for addons in [
        format!("{{id: a, fetch_ref: '{SECRET_REF}'}}"),
        format!("['{SECRET_REF}']"),
        format!("[{{id: a, fetch_ref: ['{SECRET_REF}']}}]"),
    ] {
        let err = profile_for_upload(format!("id: AID\naddons: {addons}\n")).expect_err(&addons);
        assert!(!format!("{err:#}").contains(SECRET_REF));
    }
    for addons in ["", "[]", "[{id: a}]", "[{id: a, fetch_ref: }]"] {
        profile_for_upload(format!("id: AID\naddons: {addons}\n")).unwrap();
    }
}
