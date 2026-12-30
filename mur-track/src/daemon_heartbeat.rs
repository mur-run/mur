//! The daemon heartbeat (#2547): how a sealed agent learns whether the
//! running `mur-daemon` will serve a dispatch request it is about to drop.
//!
//! Written by the daemon's fleet-dispatch sweeper to
//! `mur_common::paths::daemon_heartbeat_path`, read by the runtime before
//! `fleet_run` / `parallel_jobs` hand a run to the daemon. Freshness alone
//! cannot say WHICH accept/refuse rules the daemon applies, so the file also
//! carries [`DAEMON_PROTOCOL`] and whether the last pass actually swept.
//!
//! Both ends share this type and [`DaemonHeartbeat::classify`], so the writer
//! and the reader cannot drift apart on field names or meaning.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The daemon's dispatch protocol. Bump it whenever the daemon's accept /
/// refuse rules for dispatch requests change in a way the runtime relies on
/// (e.g. #2536 accepting self-routed fleets, #2542 refusing unsandboxed
/// one-shot worktree runs), and raise [`MIN_DAEMON_PROTOCOL`] when the runtime
/// starts depending on the new rule.
pub const DAEMON_PROTOCOL: u32 = 1;

/// The oldest daemon protocol this build's runtime will dispatch to.
pub const MIN_DAEMON_PROTOCOL: u32 = 1;

/// The heartbeat file body. Unknown fields are ignored on read, so a newer
/// daemon never breaks an older runtime's parse.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonHeartbeat {
    pub pid: u32,
    /// Absent in heartbeats written before #2547: such a daemon is too old.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<u32>,
    pub heartbeat_at: DateTime<Utc>,
    /// The last pass that could read `config.yaml` and so swept the inbox.
    /// `None` / old while the config is unreadable: up, but not serving.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sweep_ok_at: Option<DateTime<Utc>>,
    /// Does this daemon know `JobsDispatch::deadline_secs` (#3313)? An older
    /// one refuses a request that carries it, and only its log says so. Not a
    /// protocol bump: that would cut off every agent not restarted yet, over
    /// an optional field.
    #[serde(default)]
    pub jobs_deadline: bool,
}

/// What a requester may conclude from the heartbeat, worst first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonState {
    /// No heartbeat file, or one that does not parse.
    Absent,
    /// The last beat is older than the staleness window.
    Stale { age_secs: i64 },
    /// The beat is dated after `now`; it cannot vouch for anything yet.
    FutureDated { ahead_secs: i64 },
    /// Live, but predates the rules this runtime relies on. `None` = the
    /// daemon predates protocol versioning altogether.
    TooOld { protocol: Option<u32> },
    /// Live, but newer than this runtime understands.
    TooNew { protocol: u32 },
    /// Live and current, but its config is unreadable, so nothing is swept.
    NotServing,
    /// Requests dropped now will be served.
    Serving,
}

impl DaemonHeartbeat {
    /// A heartbeat from a daemon of this build. `last_sweep_ok_at` is the
    /// last pass that could read the config and so swept the inbox.
    pub fn current(pid: u32, now: DateTime<Utc>, last_sweep_ok_at: Option<DateTime<Utc>>) -> Self {
        Self {
            pid,
            protocol: Some(DAEMON_PROTOCOL),
            heartbeat_at: now,
            last_sweep_ok_at,
            jobs_deadline: true,
        }
    }

    /// Will the daemon that wrote `body` accept a `parallel_jobs` request with
    /// a deadline?
    pub fn takes_jobs_deadline(body: Option<&str>) -> bool {
        body.and_then(|b| serde_json::from_str::<Self>(b).ok())
            .is_some_and(|hb| hb.jobs_deadline)
    }

    /// Classify a heartbeat file body (`None` = no file) at `now`.
    pub fn classify(body: Option<&str>, stale_secs: u64, now: DateTime<Utc>) -> DaemonState {
        let Some(hb) = body.and_then(|b| serde_json::from_str::<Self>(b).ok()) else {
            return DaemonState::Absent;
        };
        let stale = chrono::Duration::seconds(i64::try_from(stale_secs).unwrap_or(i64::MAX));
        let age = now.signed_duration_since(hb.heartbeat_at);
        if age < chrono::Duration::zero() {
            return DaemonState::FutureDated {
                ahead_secs: -age.num_seconds(),
            };
        }
        if age > stale {
            return DaemonState::Stale {
                age_secs: age.num_seconds(),
            };
        }
        match hb.protocol {
            None => return DaemonState::TooOld { protocol: None },
            Some(p) if p < MIN_DAEMON_PROTOCOL => {
                return DaemonState::TooOld { protocol: Some(p) };
            }
            Some(p) if p > DAEMON_PROTOCOL => return DaemonState::TooNew { protocol: p },
            Some(_) => {}
        }
        let swept_recently = hb.last_sweep_ok_at.is_some_and(|at| {
            let since = now.signed_duration_since(at);
            since >= chrono::Duration::zero() && since <= stale
        });
        if swept_recently {
            DaemonState::Serving
        } else {
            DaemonState::NotServing
        }
    }
}

#[cfg(test)]
#[path = "daemon_heartbeat_tests.rs"]
mod tests;
