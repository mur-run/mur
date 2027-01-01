//! `mur channel approve <channel_id> <hitl_id> [--deny] [--reason ...]` — append
//! a HitlResponse to a channel, releasing a gate that is waiting (v3c). This is
//! the CLI/headless responder; Hub/iOS approval UIs are additive follow-ons.

use std::path::Path;

use anyhow::Result;
use mur_channel::ChannelService;
use mur_common::channel::{ChannelEvent, EventKind};
use mur_common::hitl::asked::Asked;
use mur_common::hitl::{HitlRequest, HitlResponse, RiskTier};

use crate::hitl::authority::{AuthorityCtx, answerable_requests};

/// One unresolved HITL gate, surfaced to a UI (Hub Home inbox, mobile, etc).
/// Deliberately flat/serde-friendly rather than re-exporting `HitlRequest`
/// directly, so callers aren't coupled to the channel-event payload shape.
#[derive(Debug, Clone, serde::Serialize)]
#[allow(dead_code)] // consumed by mur-hub-gui (workspace-excluded Home inbox)
pub struct PendingHitlGate {
    pub channel_id: String,
    pub hitl_id: String,
    pub agent: String,
    /// What allowing it does and what its author called it (see [`Asked`]).
    /// `summary` alone is left out on purpose: it need not be the action.
    pub action: Option<String>,
    pub note: Option<String>,
    pub risk: RiskTier,
    pub ts: chrono::DateTime<chrono::Utc>,
}

/// What [`pending_hitl_gates`] found, and where it could not look.
#[derive(Debug, Clone, Default)]
#[allow(dead_code)] // consumed by mur-hub-gui (workspace-excluded Home inbox)
pub struct PendingHitlGates {
    pub gates: Vec<PendingHitlGate>,
    /// Ids of the channels that could not be read. A gate missing from `gates`
    /// may still be waiting in one of these, so its absence is not an answer.
    pub unreadable_channels: Vec<String>,
}

/// Fold every channel's events and return the gates still waiting on a human
/// that a human can actually answer: no closing `HitlResponse`, and
/// [`answerable_request`](crate::hitl::authority::answerable_request) accepts the request — the same rule `mur channel
/// approve` applies, so nothing is listed whose Approve and Deny would both
/// fail (#2836).
/// Read errors on an individual channel are skipped (fail-open: a corrupt or
/// unreadable channel must not hide gates in every other channel) but they are
/// NAMED in `unreadable_channels` and WARNED: `load_events` already answers
/// `Ok(vec![])` for a channel that does not exist, so an `Err` here is a
/// genuine fault, and dropping an entry from a LISTING is worse than dropping
/// one from a lookup — nothing else prompts the operator to go looking for the
/// approval that vanished.
#[allow(dead_code)] // consumed by mur-hub-gui (workspace-excluded Home inbox)
pub fn pending_hitl_gates(mur_home: &Path) -> Result<PendingHitlGates> {
    let svc = ChannelService::open(mur_home)?;
    let ids = svc.store().list_ids()?;
    let now = chrono::Utc::now();

    let mut out = PendingHitlGates::default();
    for channel_id in ids {
        let loaded = svc
            .load_events(&channel_id)
            .and_then(|events| Ok((AuthorityCtx::load(mur_home, &channel_id)?, events)));
        let (ctx, events) = match loaded {
            Ok(loaded) => loaded,
            Err(error) => {
                tracing::warn!(
                    %channel_id,
                    %error,
                    "unreadable channel — any approval gate waiting in it is not listed"
                );
                out.unreadable_channels.push(channel_id);
                continue;
            }
        };
        out.gates
            .extend(unresolved_gates_in(&ctx, &channel_id, &events, now));
    }
    Ok(out)
}

/// No I/O beyond what `ctx` already holds, so the fold is unit-testable
/// without a `ChannelService` fixture beyond a temp dir of event files.
/// One entry per `hitl_id`, in first-asked order; the request shown is the
/// one `answerable_request` would answer. Verdicts come from one fold over
/// the log ([`answerable_requests`]), not one rescan per id.
fn unresolved_gates_in(
    ctx: &AuthorityCtx,
    channel_id: &str,
    events: &[ChannelEvent],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<PendingHitlGate> {
    let responded: std::collections::HashSet<String> = events
        .iter()
        .filter(|e| e.kind == EventKind::HitlResponse)
        .filter_map(|e| {
            let r = serde_json::from_value::<HitlResponse>(e.payload.clone()).ok()?;
            mur_common::hitl::surface::closes_request(&e.actor, &r.surface).then_some(r.hitl_id)
        })
        .collect();

    let mut seen = std::collections::HashSet::new();
    let asked: Vec<String> = events
        .iter()
        .filter(|e| e.kind == EventKind::HitlRequest)
        .filter_map(|e| serde_json::from_value::<HitlRequest>(e.payload.clone()).ok())
        .map(|r| r.hitl_id)
        .filter(|id| !responded.contains(id) && seen.insert(id.clone()))
        .collect();

    let mut verdicts = answerable_requests(ctx, events, now);
    asked
        .into_iter()
        .filter_map(|hitl_id| {
            match verdicts
                .remove(&hitl_id)
                .unwrap_or(Err(crate::hitl::authority::Unanswerable::NotFound))
            {
                Ok((ts, req)) => {
                    let Asked { action, note } = Asked::of(&req);
                    Some(PendingHitlGate {
                        channel_id: channel_id.to_string(),
                        hitl_id: req.hitl_id,
                        agent: req.agent_id,
                        action,
                        note,
                        risk: req.tier,
                        ts,
                    })
                }
                Err(why) => {
                    tracing::debug!(
                        %channel_id,
                        %hitl_id,
                        ?why,
                        "unanswered gate not listed: it cannot be answered"
                    );
                    None
                }
            }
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
        crate::hitl::authority::request_to_answer(home, channel_id, &evs, hitl_id, !deny)?;
    let asked = Asked::of(&request);

    let resp = HitlResponse {
        reviewer_verdict: None,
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
        "{} {hitl_id} on channel {channel_id}\n{asked}",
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
#[path = "channel_pending_hitl_tests.rs"]
mod pending_hitl_tests;

#[cfg(test)]
#[path = "channel_approve_tests.rs"]
mod approve_tests;

#[cfg(test)]
#[path = "channel_backfill_tests.rs"]
mod backfill_tests;
