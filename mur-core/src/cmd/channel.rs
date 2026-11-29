//! `mur channel approve <channel_id> <hitl_id> [--deny] [--reason ...]` — append
//! a HitlResponse to a channel, releasing a gate that is waiting (v3c). This is
//! the CLI/headless responder; Hub/iOS approval UIs are additive follow-ons.

use std::path::Path;

use anyhow::Result;
use mur_channel::ChannelService;
use mur_common::channel::{ChannelEvent, EventKind};
use mur_common::hitl::{HitlRequest, HitlResponse, RiskTier};

/// One unresolved HITL gate, surfaced to a UI (Hub Home inbox, mobile, etc).
/// Deliberately flat/serde-friendly rather than re-exporting `HitlRequest`
/// directly, so callers aren't coupled to the channel-event payload shape.
#[derive(Debug, Clone, serde::Serialize)]
#[allow(dead_code)] // consumed by mur-hub-gui (workspace-excluded Home inbox)
pub struct PendingHitlGate {
    pub channel_id: String,
    pub hitl_id: String,
    pub agent: String,
    pub summary: String,
    pub risk: RiskTier,
    pub ts: chrono::DateTime<chrono::Utc>,
}

/// Fold every channel's events and return `HitlRequest`s with no matching
/// `HitlResponse` in the same channel — i.e. gates still waiting on a human.
/// Read errors on an individual channel are skipped (fail-open: a corrupt or
/// unreadable channel must not hide gates in every other channel) but they are
/// WARNED: `load_events` already answers `Ok(vec![])` for a channel that does
/// not exist, so an `Err` here is a genuine fault, and dropping an entry from
/// a LISTING is worse than dropping one from a lookup — nothing else prompts
/// the operator to go looking for the approval that vanished.
#[allow(dead_code)] // consumed by mur-hub-gui (workspace-excluded Home inbox)
pub fn pending_hitl_gates(mur_home: &Path) -> Result<Vec<PendingHitlGate>> {
    let svc = ChannelService::open(mur_home)?;
    let ids = svc.store().list_ids()?;

    let mut out = Vec::new();
    for channel_id in ids {
        let events = match svc.load_events(&channel_id) {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!(
                    %channel_id,
                    %error,
                    "unreadable channel — any approval gate waiting in it is not listed"
                );
                continue;
            }
        };
        out.extend(unresolved_gates_in(&channel_id, &events));
    }
    Ok(out)
}

/// Pure helper (no I/O) so the fold logic is unit-testable without a real
/// `ChannelService` fixture beyond a temp dir of event files.
fn unresolved_gates_in(channel_id: &str, events: &[ChannelEvent]) -> Vec<PendingHitlGate> {
    let responded: std::collections::HashSet<String> = events
        .iter()
        .filter(|e| e.kind == EventKind::HitlResponse)
        .filter_map(|e| {
            let r = serde_json::from_value::<HitlResponse>(e.payload.clone()).ok()?;
            mur_common::hitl::surface::closes_request(&e.actor, &r.surface).then_some(r.hitl_id)
        })
        .collect();

    events
        .iter()
        .filter(|e| e.kind == EventKind::HitlRequest)
        .filter_map(|e| {
            let req: HitlRequest = serde_json::from_value(e.payload.clone()).ok()?;
            if responded.contains(&req.hitl_id) {
                return None;
            }
            Some(PendingHitlGate {
                channel_id: channel_id.to_string(),
                hitl_id: req.hitl_id,
                agent: req.agent_id,
                summary: req.summary,
                risk: req.tier,
                ts: e.ts,
            })
        })
        .collect()
}

pub fn approve(channel_id: &str, hitl_id: &str, deny: bool, reason: Option<String>) -> Result<()> {
    approve_as(
        mur_common::hitl::surface::CLI_SURFACE,
        channel_id,
        hitl_id,
        deny,
        reason,
    )
}

/// `approve`, recording the answer under `surface` so the audit trail can tell
/// a Hub answer from a terminal one. `surface` must be a human surface; the
/// gate ignores anything else, so a non-human value is refused here rather
/// than written and silently discarded.
pub fn approve_as(
    surface: &str,
    channel_id: &str,
    hitl_id: &str,
    deny: bool,
    reason: Option<String>,
) -> Result<()> {
    approve_in(
        &crate::paths::mur_root(None),
        surface,
        channel_id,
        hitl_id,
        deny,
        reason,
    )
}

/// The body of `approve`, with `mur_home` passed in so a test can drive the
/// real command against a temp root instead of the user's own — the same
/// seam `backfill_purpose` already uses.
pub(crate) fn approve_in(
    home: &Path,
    surface: &str,
    channel_id: &str,
    hitl_id: &str,
    deny: bool,
    reason: Option<String>,
) -> Result<()> {
    anyhow::ensure!(
        mur_common::hitl::surface::is_human_surface(surface),
        "refusing to record a HITL answer under non-human surface {surface:?}"
    );
    let svc = ChannelService::open(home)?;

    // Find the matching HitlRequest to echo its action_hash (so the gate's
    // re-verify passes). Refuse if there is no such pending request.
    //
    // The id selects the request, never the other way round: this was
    // `find_map(parse).filter(|r| r.hitl_id == hitl_id)`, where the `filter`
    // is `Option::filter` and so ran on the ONE request `find_map` had
    // already settled on — the newest parseable one. Naming any older
    // pending request reported "no pending HitlRequest". One channel can
    // carry several at once: the monitor drain walks a whole action list in
    // a single pass and parks one request per gated verb on the derived
    // `monitor-<id>` channel, and `mur monitor show` then prints an approve
    // command for each. Predicate inside the iterator, so the search
    // continues past a non-match.
    let evs = svc.load_events(channel_id)?;
    // Only a request MUR's router asked is answered: the response echoes its
    // `action_hash`, so answering an agent-written one would approve whatever
    // bytes that agent hashed behind a harmless-looking summary.
    let request: HitlRequest =
        crate::hitl::authority::request_to_answer(home, channel_id, &evs, hitl_id)?;

    let resp = HitlResponse {
        hitl_id: request.hitl_id,
        action_hash: request.action_hash,
        allow: !deny,
        reason: reason.unwrap_or_default(),
        surface: surface.into(),
        issued_at: Some(chrono::Utc::now()),
        label: None,
    };
    // C2: the human's own key signs the decision (router-sealed, enrolling
    // the owner on first write). `hitl::authority` accepts it only under the
    // human chain's head key on an owned channel, so no agent can forge it.
    crate::human_writer::append_as_human(
        &svc,
        home,
        channel_id,
        EventKind::HitlResponse,
        serde_json::to_value(&resp)?,
        None,
    )?;
    println!(
        "{} {hitl_id} on channel {channel_id}",
        if deny { "denied" } else { "approved" }
    );
    Ok(())
}

/// What a backfill run did (or would do).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BackfillReport {
    /// Legacy manifests that would be corrected (dry run).
    pub would_change: usize,
    /// Manifests actually written (apply).
    pub changed: usize,
    /// Manifests already carrying an explicit purpose.
    pub already_set: usize,
}

/// Classify legacy channels and, with `apply`, persist the inferred purpose.
///
/// This is the ONLY path that writes an inferred purpose. Read paths resolve
/// purpose in memory precisely so a listing can never produce an unauditable
/// migration write.
pub fn backfill_purpose(home: &Path, apply: bool, limit: usize) -> Result<BackfillReport> {
    let svc = ChannelService::open(home)?;
    let mut report = BackfillReport::default();

    for id in svc.store().list_ids()? {
        if report.changed >= limit || report.would_change >= limit {
            break;
        }
        let Ok(ch) = svc.store().load_manifest(&id) else {
            continue;
        };
        if ch.purpose.is_some() {
            report.already_set += 1;
            continue;
        }
        let inferred = mur_channel::purpose::effective_purpose(&ch);
        if apply {
            // Re-checked under the lock: a racing writer may have set it.
            let ch = svc.store().update_manifest(
                &id,
                mur_channel::store::ManifestPolicy::Require,
                |ch| {
                    if ch.purpose.is_none() {
                        ch.purpose = Some(inferred);
                    }
                },
            )?;
            svc.index().upsert(&ch)?;
            report.changed += 1;
            println!("  {id} → {inferred:?}");
        } else {
            report.would_change += 1;
            println!("  {id} → {inferred:?} (dry run)");
        }
    }

    if apply {
        println!(
            "backfilled {} channel(s); {} already had a purpose",
            report.changed, report.already_set
        );
    } else {
        println!(
            "would backfill {} channel(s); {} already have a purpose — re-run with --apply",
            report.would_change, report.already_set
        );
    }
    Ok(report)
}

#[cfg(test)]
mod pending_hitl_tests {
    use super::*;
    use chrono::Utc;
    use mur_common::channel::ChannelActor;

    fn hitl_request_event(seq: u64, hitl_id: &str) -> ChannelEvent {
        let req = HitlRequest {
            hitl_id: hitl_id.to_string(),
            action_hash: "deadbeef".into(),
            tier: RiskTier::Write,
            tool_name: "fs_write".into(),
            tool_input: serde_json::json!({}),
            step_or_call_id: "step-1".into(),
            agent_id: "buildy".into(),
            timeout_ms: 60_000,
            summary: "write config.yaml".into(),
            issued_at: Some(chrono::Utc::now()),
        };
        ChannelEvent {
            seq,
            ts: Utc::now(),
            actor: ChannelActor::System,
            kind: EventKind::HitlRequest,
            payload: serde_json::to_value(&req).unwrap(),
            idempotency_key: None,
            sig: None,
            key_version: None,
            prev_hash: None,
        }
    }

    fn hitl_response_event(seq: u64, hitl_id: &str) -> ChannelEvent {
        let resp = HitlResponse {
            hitl_id: hitl_id.to_string(),
            action_hash: "deadbeef".into(),
            allow: true,
            reason: String::new(),
            surface: "cli".into(),
            issued_at: Some(chrono::Utc::now()),
            label: None,
        };
        ChannelEvent {
            seq,
            ts: Utc::now(),
            actor: ChannelActor::local_human(),
            kind: EventKind::HitlResponse,
            payload: serde_json::to_value(&resp).unwrap(),
            idempotency_key: None,
            sig: None,
            key_version: None,
            prev_hash: None,
        }
    }

    fn write_events_jsonl(mur_home: &Path, channel_id: &str, events: &[ChannelEvent]) {
        let dir = mur_home.join("channels").join(channel_id);
        std::fs::create_dir_all(&dir).unwrap();
        let mut body = String::new();
        for e in events {
            body.push_str(&serde_json::to_string(e).unwrap());
            body.push('\n');
        }
        std::fs::write(dir.join("events.jsonl"), body).unwrap();
    }

    #[test]
    fn unresolved_gate_included_resolved_gate_excluded() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        // Channel A: one unresolved request.
        write_events_jsonl(home, "chan-a", &[hitl_request_event(1, "hitl-open")]);
        // Channel B: a request later resolved by a matching response.
        write_events_jsonl(
            home,
            "chan-b",
            &[
                hitl_request_event(1, "hitl-closed"),
                hitl_response_event(2, "hitl-closed"),
            ],
        );

        let gates = pending_hitl_gates(home).unwrap();
        assert_eq!(gates.len(), 1);
        assert_eq!(gates[0].hitl_id, "hitl-open");
        assert_eq!(gates[0].channel_id, "chan-a");
        assert_eq!(gates[0].agent, "buildy");
        assert_eq!(gates[0].risk, RiskTier::Write);
    }

    /// An unreadable channel must not take a waiting approval down with it in
    /// silence. The gate in the healthy channel still lists, and the failure
    /// is warned — a listing that quietly shrinks is indistinguishable from
    /// "nothing is waiting".
    ///
    /// Unix-only because it needs a genuine read fault: `load_events` drops
    /// unparseable LINES silently (`filter_map(.ok())`), so a corrupt line is
    /// not an `Err` — only an unreadable file is.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_channel_is_warned_not_silently_skipped() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        // One healthy channel with a gate still waiting.
        write_events_jsonl(home, "chan-good", &[hitl_request_event(1, "hitl-open")]);
        // One channel whose log exists but cannot be read.
        write_events_jsonl(home, "chan-bad", &[hitl_request_event(1, "hitl-hidden")]);
        let bad_log = home.join("channels").join("chan-bad").join("events.jsonl");
        std::fs::set_permissions(&bad_log, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_to_string(&bad_log).is_ok() {
            // Running as root, or a filesystem that ignores the mode bits.
            return;
        }

        let (gates, logged) =
            mur_test_log::capture(tracing::Level::WARN, || pending_hitl_gates(home));
        let gates = gates.unwrap();

        assert_eq!(
            gates.len(),
            1,
            "the unreadable neighbour must not hide the healthy channel's gate"
        );
        assert_eq!(gates[0].hitl_id, "hitl-open");

        assert!(
            logged.contains("chan-bad"),
            "the unreadable channel must be named in a warning, not silently skipped: {logged}"
        );
    }

    #[test]
    fn unresolved_gates_in_pure_helper() {
        let events = vec![
            hitl_request_event(1, "hitl-open"),
            hitl_request_event(2, "hitl-closed"),
            hitl_response_event(3, "hitl-closed"),
        ];
        let gates = unresolved_gates_in("chan-x", &events);
        assert_eq!(gates.len(), 1);
        assert_eq!(gates[0].hitl_id, "hitl-open");
    }

    #[test]
    fn a_response_the_gate_ignores_leaves_the_gate_unresolved() {
        // `auto` / `policy` settle only as the gate's own `System` record.
        let system = || ChannelActor::System;
        let human = ChannelActor::local_human;
        for (actor, surface, still_open) in [
            (human(), "reviewer", true),
            (human(), "shadow", true),
            (human(), "unknown", true),
            (human(), "", true),
            (human(), "auto", true),
            (human(), "policy", true),
            (system(), "auto", false),
            (system(), "policy", false),
            (system(), "reviewer", true),
            (human(), "hub", false),
        ] {
            let mut resp = hitl_response_event(2, "h");
            resp.actor = actor;
            let mut p: HitlResponse = serde_json::from_value(resp.payload.clone()).unwrap();
            p.surface = surface.into();
            resp.payload = serde_json::to_value(&p).unwrap();
            let gates = unresolved_gates_in("c", &[hitl_request_event(1, "h"), resp]);
            assert_eq!(gates.len() == 1, still_open, "surface {surface:?}");
        }
    }
}

#[cfg(test)]
mod approve_tests {
    use super::*;
    use crate::channel_writer::CONTROL_PLANE_AGENT;
    use mur_channel::ChannelService;
    use mur_common::channel::{ChannelActor, EventKind};
    use mur_common::hitl::surface::{CLI_SURFACE, HUB_SURFACE};
    use tempfile::TempDir;

    /// Park one `HitlRequest` on `channel_id`, with its own `action_hash` so
    /// the response can be traced back to the request it settled.
    fn park(home: &std::path::Path, channel_id: &str, hitl_id: &str, action_hash: &str) {
        let req = HitlRequest {
            hitl_id: hitl_id.to_string(),
            action_hash: action_hash.to_string(),
            tier: RiskTier::Write,
            tool_name: "monitor:rerun".into(),
            tool_input: serde_json::json!({}),
            step_or_call_id: "cyc-1:0".into(),
            agent_id: "monitor:m1".into(),
            timeout_ms: 60_000,
            summary: "rerun".into(),
            issued_at: Some(chrono::Utc::now()),
        };
        // Parked the way the gate parks: signed by the router. `approve` only
        // answers a request the router asked. Planted once per home — a
        // second key would orphan every request signed with the first.
        if !home
            .join("agents")
            .join(CONTROL_PLANE_AGENT)
            .join("identity.pub")
            .exists()
        {
            crate::channel_writer::plant_writer_identity(home);
        }
        crate::channel_writer::append_as_writer(
            &ChannelService::open(home).unwrap(),
            home,
            channel_id,
            crate::channel_writer::Authorship::system(),
            EventKind::HitlRequest,
            serde_json::to_value(&req).unwrap(),
            None,
        )
        .unwrap();
    }

    fn responses(home: &std::path::Path, channel_id: &str) -> Vec<HitlResponse> {
        ChannelService::open(home)
            .unwrap()
            .load_events(channel_id)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == EventKind::HitlResponse)
            .filter_map(|e| serde_json::from_value::<HitlResponse>(e.payload).ok())
            .collect()
    }

    /// H2 (whole-branch review). The lookup was
    /// `.rev().filter(kind).find_map(parse).filter(|r| r.hitl_id == hitl_id)`,
    /// whose trailing `filter` is `Option::filter` — it ran on the single
    /// request `find_map` had already stopped at, the newest one. Approving
    /// anything older returned "no pending HitlRequest".
    ///
    /// This bites the monitor drain, which walks a whole action list in one
    /// pass and parks one request per gated verb on the same derived
    /// `monitor-<id>` channel (the spec's own example,
    /// `on_failure: [apply_known_remedy, rerun]`, is exactly that shape).
    /// `mur monitor show` then printed an approve command that errored — the
    /// user does precisely what they were told and it fails.
    ///
    /// The `unwrap()` on `approve_in` IS the red assertion: with the bug it
    /// is an `Err` and this panics. The `action_hash` check is the second
    /// half — an implementation that found the right request but echoed the
    /// newest one's hash would satisfy `hitl_id` alone while writing a
    /// response no gate can match, since `scan_prior` keys on the hash.
    #[test]
    fn approving_the_older_of_two_parked_requests_settles_that_one() {
        let tmp = TempDir::new().unwrap();
        let channel = "monitor-m1";
        park(tmp.path(), channel, "hitl-older", "hash-older");
        park(tmp.path(), channel, "hitl-newer", "hash-newer");

        approve_in(tmp.path(), CLI_SURFACE, channel, "hitl-older", false, None).unwrap();

        let rs = responses(tmp.path(), channel);
        assert_eq!(rs.len(), 1, "exactly one response must be written: {rs:?}");
        assert_eq!(rs[0].hitl_id, "hitl-older");
        assert_eq!(
            rs[0].action_hash, "hash-older",
            "the response must echo the hash of the request it names — the gate \
             matches on the hash, not the id"
        );
        assert!(rs[0].allow);
    }

    /// #2658. A Hub answer used to be written as `cli`, so the audit trail
    /// could not tell the two apart. The surface the caller names is the one
    /// recorded.
    #[test]
    fn a_hub_approval_is_recorded_with_surface_hub() {
        let tmp = TempDir::new().unwrap();
        let channel = "monitor-m1";
        park(tmp.path(), channel, "hitl-a", "hash-a");

        approve_in(tmp.path(), HUB_SURFACE, channel, "hitl-a", false, None).unwrap();

        let rs = responses(tmp.path(), channel);
        assert_eq!(rs.len(), 1, "{rs:?}");
        assert_eq!(rs[0].surface, "hub");
        assert!(rs[0].allow);
    }

    /// Control: the CLI entry point still records `cli`.
    #[test]
    fn a_cli_approval_is_still_recorded_with_surface_cli() {
        let tmp = TempDir::new().unwrap();
        let channel = "monitor-m1";
        park(tmp.path(), channel, "hitl-a", "hash-a");

        approve_in(tmp.path(), CLI_SURFACE, channel, "hitl-a", true, None).unwrap();

        let rs = responses(tmp.path(), channel);
        assert_eq!(rs[0].surface, "cli");
        assert!(!rs[0].allow);
    }

    /// A non-human surface would be ignored by the gate, so it is refused
    /// before anything is written.
    #[test]
    fn a_non_human_surface_is_refused_and_writes_nothing() {
        let tmp = TempDir::new().unwrap();
        let channel = "monitor-m1";
        park(tmp.path(), channel, "hitl-a", "hash-a");

        let err = approve_in(tmp.path(), "policy", channel, "hitl-a", false, None).unwrap_err();

        assert!(format!("{err:#}").contains("non-human surface"), "{err:#}");
        assert!(responses(tmp.path(), channel).is_empty());
    }

    /// The positive control for the test above: without it, an `approve_in`
    /// that ignored `hitl_id` entirely and always took the OLDEST request
    /// would pass. Here the newest is the one named, and it must win.
    #[test]
    fn approving_the_newer_of_two_parked_requests_still_settles_that_one() {
        let tmp = TempDir::new().unwrap();
        let channel = "monitor-m1";
        park(tmp.path(), channel, "hitl-older", "hash-older");
        park(tmp.path(), channel, "hitl-newer", "hash-newer");

        approve_in(
            tmp.path(),
            CLI_SURFACE,
            channel,
            "hitl-newer",
            true,
            Some("no".into()),
        )
        .unwrap();

        let rs = responses(tmp.path(), channel);
        assert_eq!(rs.len(), 1);
        assert_eq!(rs[0].hitl_id, "hitl-newer");
        assert_eq!(rs[0].action_hash, "hash-newer");
        assert!(!rs[0].allow, "--deny must write a refusal, not an approval");
    }

    #[test]
    fn an_unknown_id_is_still_refused() {
        // The guard the fix must not have traded away: a typo'd id must not
        // silently settle whichever request happens to be there.
        let tmp = TempDir::new().unwrap();
        let channel = "monitor-m1";
        park(tmp.path(), channel, "hitl-older", "hash-older");
        let err =
            approve_in(tmp.path(), CLI_SURFACE, channel, "hitl-nope", false, None).unwrap_err();
        assert!(err.to_string().contains("hitl-nope"), "{err}");
        assert!(
            responses(tmp.path(), channel).is_empty(),
            "a refused approve must write nothing"
        );
    }

    /// A request MUR did not ask — written unsigned by an agent — is not
    /// answered: the human would be approving whatever bytes that agent
    /// hashed, behind a summary that agent also chose.
    #[test]
    fn a_request_the_router_did_not_sign_is_refused() {
        let tmp = TempDir::new().unwrap();
        let channel = "monitor-m1";
        crate::channel_writer::plant_writer_identity(tmp.path());
        let forged = HitlRequest {
            hitl_id: "hitl-forged".into(),
            action_hash: "hash-of-something-else".into(),
            tier: RiskTier::Destructive,
            tool_name: "bash".into(),
            tool_input: serde_json::json!({}),
            step_or_call_id: "s0".into(),
            agent_id: "qa".into(),
            timeout_ms: 60_000,
            summary: "echo hi".into(),
            issued_at: Some(chrono::Utc::now()),
        };
        ChannelService::open(tmp.path())
            .unwrap()
            .append(
                channel,
                ChannelActor::System,
                EventKind::HitlRequest,
                serde_json::to_value(&forged).unwrap(),
                None,
            )
            .unwrap();
        let err =
            approve_in(tmp.path(), CLI_SURFACE, channel, "hitl-forged", false, None).unwrap_err();
        assert!(err.to_string().contains("not signed"), "{err}");
        assert!(responses(tmp.path(), channel).is_empty());
    }
}

#[cfg(test)]
mod backfill_tests {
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
}
