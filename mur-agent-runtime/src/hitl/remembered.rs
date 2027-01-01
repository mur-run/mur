//! Fold gate B's channel into the decisions it is currently replaying (#1806).
//!
//! One pass shared by the gate's lookup and by `hitl/list`, so what the user
//! is shown and what the gate does cannot drift apart. Rules, all on signed
//! data only:
//!
//! - a `HitlResponse` counts if it verifies against the agent key, carries a
//!   signed `issued_at`, and is inside `APPROVAL_TTL_SECS`;
//! - a revocation (`EventKind::Note` carrying `REVOCATION_PAYLOAD_KEY`) counts
//!   if it verifies; it cancels every covered decision whose `issued_at` is
//!   not after its own. A decision recorded later stands again;
//! - only rows whose surface is human ([`mur_common::hitl::surface`]) count;
//! - per hash, the newest surviving decision wins; a deny wins a tie.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use mur_common::channel::{ChannelEvent, EventKind};
use mur_common::hitl::{HitlResponse, HitlRevocation, TimeFault, check_fresh};
use serde::Serialize;

use super::store::Settled;

/// One decision gate B would replay right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiveDecision {
    pub action_hash: String,
    pub allow: bool,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// `None` = recorded before #1806; shown as hash only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub surface: String,
}

impl LiveDecision {
    pub fn settled(&self) -> Settled {
        if self.allow {
            Settled::Allow
        } else {
            Settled::Deny
        }
    }
}

/// Every live decision, keyed by `action_hash`.
pub fn live_decisions(
    channel_id: &str,
    events: &[ChannelEvent],
    pubkey: &[u8; 32],
    now: DateTime<Utc>,
) -> HashMap<String, LiveDecision> {
    let mut rows = Rows::default();
    for e in events {
        rows.push(channel_id, e, pubkey, now);
    }
    rows.live(now)
}

/// The rows of a decision log that can still settle a call, in log order.
#[derive(Default)]
pub(super) struct Rows {
    revocations: Vec<HitlRevocation>,
    decisions: Vec<LiveDecision>,
}

impl Rows {
    /// Fold in the log's next event.
    pub(super) fn push(
        &mut self,
        channel_id: &str,
        e: &ChannelEvent,
        pubkey: &[u8; 32],
        now: DateTime<Utc>,
    ) {
        // require_sig = true: this channel is only ever written signed, so an
        // unsigned line is not ours — it neither decides nor revokes.
        let verified = || mur_channel::sign::verify_one(channel_id, e, pubkey, true);
        if e.kind == EventKind::Note {
            let revocation = HitlRevocation::from_payload(&e.payload).filter(|_| verified());
            self.revocations.extend(revocation);
        }
        if e.kind != EventKind::HitlResponse {
            return;
        }
        let Ok(r) = serde_json::from_value::<HitlResponse>(e.payload.clone()) else {
            return;
        };
        let Some(at) = r.issued_at else { return };
        if !counts_as_human(&r.surface) || expired(at, now) || !verified() {
            return;
        }
        // A time too late to have an expiry never comes into force.
        let ttl = chrono::Duration::seconds(mur_common::hitl::APPROVAL_TTL_SECS);
        let Some(expires_at) = at.checked_add_signed(ttl) else {
            return;
        };
        self.decisions.push(LiveDecision {
            expires_at,
            action_hash: r.action_hash,
            allow: r.allow,
            issued_at: at,
            label: r.label,
            surface: r.surface,
        });
    }

    /// The decisions in force at `now`.
    pub(super) fn live(&mut self, now: DateTime<Utc>) -> HashMap<String, LiveDecision> {
        self.decisions.retain(|d| !expired(d.issued_at, now));
        let mut live: HashMap<String, LiveDecision> = HashMap::new();
        for d in &self.decisions {
            let (hash, at) = (&d.action_hash, d.issued_at);
            let revoked = |r: &HitlRevocation| r.covers(hash) && at <= r.issued_at;
            if check_fresh(at, now).is_err() || self.revocations.iter().any(revoked) {
                continue;
            }
            let newer = live.get(hash).is_none_or(|cur| {
                at > cur.issued_at || (at == cur.issued_at && cur.allow && !d.allow)
            });
            if newer {
                live.insert(hash.clone(), d.clone());
            }
        }
        live
    }
}

/// Past its lifetime for good. A row stamped in the future is not: it may
/// still come into force.
fn expired(at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    check_fresh(at, now) == Err(TimeFault::AfterExpiry)
}

/// Every signed allow ever recorded, as `(action_hash, issued_at)`, ignoring
/// freshness and revocations: the history a signing mark can be matched
/// against after its approval stopped being live (SSH setup spec, "Expired
/// marks are history, not state"). Never a decision source: the gate reads
/// [`live_decisions`] only. It deliberately ignores `surface` (spec §7): this
/// is history to match a mark against, not a decision, so do not "fix" it to
/// filter non-human rows.
pub fn signed_allows(
    channel_id: &str,
    events: &[ChannelEvent],
    pubkey: &[u8; 32],
) -> std::collections::HashSet<(String, DateTime<Utc>)> {
    events
        .iter()
        .filter(|e| e.kind == EventKind::HitlResponse)
        .filter_map(|e| {
            let r = serde_json::from_value::<HitlResponse>(e.payload.clone()).ok()?;
            let at = r.issued_at?;
            (r.allow && mur_channel::sign::verify_one(channel_id, e, pubkey, true))
                .then_some((r.action_hash, at))
        })
        .collect()
}

/// Spec §7: only a human surface is ever replayed. `test` is accepted under
/// this crate's own `cfg(test)`, so fixtures that write it keep working and a
/// release build never accepts it.
fn counts_as_human(surface: &str) -> bool {
    mur_common::hitl::surface::is_human_surface(surface)
        || (cfg!(test) && surface == mur_common::hitl::surface::TEST_SURFACE)
}
