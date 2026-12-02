use super::*;
use mur_channel::ChannelService;
use mur_common::channel::{ChannelActor, ChannelPurpose, EventKind};
use tempfile::TempDir;

/// Strip `purpose` from a manifest on disk, simulating a legacy channel.
/// Manifests are YAML (`channel.yaml`), written by `ChannelStore::save_manifest`.
fn make_legacy(home: &std::path::Path, id: &str) {
    let path = home.join("channels").join(id).join("channel.yaml");
    let mut v: serde_yaml::Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    v.as_mapping_mut()
        .unwrap()
        .remove(serde_yaml::Value::String("purpose".into()));
    std::fs::write(&path, serde_yaml::to_string(&v).unwrap()).unwrap();
}

#[test]
fn dry_run_reports_but_writes_nothing() {
    // The fixture MUST make the index's recorded purpose disagree with
    // what fresh inference would produce from the (legacy) manifest.
    // `create_for_agent` + `make_legacy` alone is NOT enough: it strips
    // `purpose` but leaves a UUID id and a plain title, so
    // `effective_purpose` still infers `Conversation` — the exact same
    // string the index already holds ("conversation"). Under that
    // fixture, a regression that let dry-run call `index().upsert(&ch)`
    // would recompute "conversation" and write back the identical value,
    // and the "index unchanged" assertion below would pass with the bug
    // present. So instead we create a *workflow* channel (index row =
    // "workflow-run"), then simulate the legacy state by clearing
    // `purpose` AND stripping the "workflow: " title prefix, so a fresh
    // inference lands on `Conversation` ("conversation") while the index
    // still says "workflow-run". Only then does an untouched index prove
    // dry-run truly wrote nothing — a premature upsert would visibly
    // flip it to "conversation".
    let tmp = TempDir::new().unwrap();
    let svc = ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow("release", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    svc.append_message(
        &ch.id,
        ChannelActor::local_human(),
        EventKind::Message,
        "hi",
        None,
    )
    .unwrap();

    let mut manifest = svc.store().load_manifest(&ch.id).unwrap();
    manifest.purpose = None;
    manifest.title = "hello".to_string();
    svc.store().save_manifest(&manifest).unwrap();

    let index_purpose_before = svc
        .index()
        .list(100)
        .unwrap()
        .into_iter()
        .find(|r| r.id == ch.id)
        .unwrap()
        .purpose;
    assert_eq!(
        index_purpose_before, "workflow-run",
        "fixture sanity: the index must still hold the value written at creation"
    );

    let report = backfill_purpose(tmp.path(), false, 100).unwrap();

    assert_eq!(report.would_change, 1);
    assert_eq!(report.changed, 0);
    assert_eq!(
        svc.store().load_manifest(&ch.id).unwrap().purpose,
        None,
        "a dry run must not touch disk"
    );
    let index_purpose_after = svc
        .index()
        .list(100)
        .unwrap()
        .into_iter()
        .find(|r| r.id == ch.id)
        .unwrap()
        .purpose;
    assert_eq!(
        index_purpose_after, "workflow-run",
        "a dry run must not touch the SQLite index either — a premature \
         index.upsert would have recomputed effective_purpose from the \
         now-legacy manifest and rewritten this to \"conversation\""
    );
}

#[test]
fn apply_writes_the_inferred_purpose() {
    let tmp = TempDir::new().unwrap();
    let svc = ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_agent("mur", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    svc.append_message(
        &ch.id,
        ChannelActor::local_human(),
        EventKind::Message,
        "hi",
        None,
    )
    .unwrap();
    make_legacy(tmp.path(), &ch.id);

    let report = backfill_purpose(tmp.path(), true, 100).unwrap();

    assert_eq!(report.changed, 1);
    assert_eq!(
        svc.store().load_manifest(&ch.id).unwrap().purpose,
        Some(ChannelPurpose::Conversation)
    );
}

#[test]
fn apply_is_idempotent() {
    let tmp = TempDir::new().unwrap();
    let svc = ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_agent("mur", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    svc.append_message(
        &ch.id,
        ChannelActor::local_human(),
        EventKind::Message,
        "hi",
        None,
    )
    .unwrap();
    make_legacy(tmp.path(), &ch.id);

    backfill_purpose(tmp.path(), true, 100).unwrap();
    let second = backfill_purpose(tmp.path(), true, 100).unwrap();

    assert_eq!(second.changed, 0, "a second run must find nothing to do");
}

#[test]
fn an_explicit_purpose_is_never_overwritten() {
    let tmp = TempDir::new().unwrap();
    let svc = ChannelService::open(tmp.path()).unwrap();
    // A fleet-shaped id (`fleet-projectx`) that inference would classify
    // as FleetRun, but whose stored purpose was explicitly recorded as a
    // conversation. Only this id/purpose mismatch can distinguish "left
    // alone" from "re-derived and happened to match".
    let ch = svc
        .create_for_fleet(
            "projectx",
            "router",
            &["worker".to_string()],
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();
    let mut manifest = svc.store().load_manifest(&ch.id).unwrap();
    manifest.purpose = Some(ChannelPurpose::Conversation);
    svc.store().save_manifest(&manifest).unwrap();

    let report = backfill_purpose(tmp.path(), true, 100).unwrap();

    assert_eq!(report.changed, 0);
    assert_eq!(
        svc.store().load_manifest(&ch.id).unwrap().purpose,
        Some(ChannelPurpose::Conversation),
        "inference must not reclassify an explicitly-set purpose as FleetRun"
    );
}

#[test]
fn limit_bounds_the_batch() {
    let tmp = TempDir::new().unwrap();
    let svc = ChannelService::open(tmp.path()).unwrap();
    for _ in 0..3 {
        let ch = svc
            .create_for_agent("mur", mur_channel::service::ChannelOwner::Legacy)
            .unwrap();
        svc.append_message(
            &ch.id,
            ChannelActor::local_human(),
            EventKind::Message,
            "hi",
            None,
        )
        .unwrap();
        make_legacy(tmp.path(), &ch.id);
    }

    let report = backfill_purpose(tmp.path(), true, 2).unwrap();
    assert_eq!(report.changed, 2);
}
