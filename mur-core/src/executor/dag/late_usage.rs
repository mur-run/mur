//! What a delegated turn spent when the `channel/delegate` dial failed
//! (#2083, #2090).
//!
//! The member records a turn's usage only once the turn ends, and `tasks/get`
//! returns it from then on. A dial that fails while the turn is still running
//! — the likeliest shape of an io timeout — used to read a usage-less
//! `working` task once and count the step as free, while the turn went on
//! billing. Now the unwanted turn is cancelled (its reply can never reach the
//! run) and its final usage is waited for, bounded by the run's deadline.
//! Every call to the member is held to that bound. When the spend still
//! cannot be learned — including when the member has no record of the turn —
//! the step says so rather than reporting a silent zero.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;

use super::TokenUsage;

/// The longest a failed step spends learning its member's turn's spend,
/// calls to the member included. A cancelled turn ends at its next yield
/// point, normally within seconds; this only bounds a member that ignores the
/// cancel or stops answering. The run's own deadline, when nearer, wins.
pub(crate) const LATE_USAGE_WAIT: Duration = Duration::from_secs(120);

/// How often the member is asked again while its turn winds down.
const LATE_USAGE_POLL: Duration = Duration::from_millis(500);

/// How long an ended turn may go without usage before the member is taken
/// not to report it. A runtime from before the fix records usage a moment
/// after it marks the turn ended, so a probe can land in between; one that
/// predates usage reporting never records it, and must not hold every failed
/// step for the whole wait.
const ENDED_USAGE_GRACE: Duration = Duration::from_secs(10);

/// The runtime's `TaskNotFound` code.
const TASK_NOT_FOUND_CODE: &str = "\"code\":-32000";

/// What the member's turn is known to have spent.
#[derive(Debug)]
pub(crate) enum Recovered {
    /// The turn ended and reported this usage.
    Known(TokenUsage),
    /// The spend could not be learned; the reason is for the operator.
    Unknown(String),
}

/// What recovery learned: the spend, and whether the turn may still be
/// running. `unconfirmed` is false only on evidence that it stopped — a probe
/// saw it end, the member has no record of it, or the member accepted the
/// cancel. A refused cancel, a failed probe, or a wait that ran out before
/// either all leave it true: that turn may still be billing, so a stop is not
/// clean (#2590).
#[derive(Debug)]
pub(crate) struct LateUsage {
    pub(crate) spend: Recovered,
    pub(crate) unconfirmed: bool,
}

/// One `tasks/get` answer, reduced to what accounting needs.
enum Probe {
    NotFound,
    Running,
    Ended(Option<TokenUsage>),
}

/// What the delegation `task_id` on `member` spent, waiting at most `wait`
/// for a turn that is still running — every call to the member included. A
/// running turn is cancelled first: its reply was lost with the dial, so
/// finishing it only costs more.
pub(super) async fn recover_delegate_usage(
    mur_home: &Path,
    member: &str,
    task_id: &str,
    wait: Duration,
) -> LateUsage {
    let until = Instant::now() + wait;
    let mut cancelled = false;
    // The member accepted the cancel: as good as seeing the turn end, the
    // same trust the kill-switch's own cancel gets.
    let mut cancel_accepted = false;
    let done = |spend, unconfirmed| LateUsage { spend, unconfirmed };
    let mut ended_without_usage: Option<Instant> = None;
    loop {
        if Instant::now() >= until {
            return match ended_without_usage {
                Some(_) => done(Recovered::Unknown(no_usage_reported()), false),
                None => done(
                    Recovered::Unknown(format!(
                        "the turn was still running after {}s",
                        wait.as_secs()
                    )),
                    !cancel_accepted,
                ),
            };
        }
        match probe(mur_home, member, task_id, until).await {
            Err(error) => {
                tracing::warn!(member, task_id, %error, "delegate usage: tasks/get failed");
                // The turn's state is unknown: only an accepted cancel says
                // it stopped (an unreachable member proves nothing).
                return done(
                    Recovered::Unknown(format!("tasks/get failed: {error:#}")),
                    !cancel_accepted,
                );
            }
            // The member's task registry is in memory and capped: a restart
            // or an eviction loses a turn that ran and billed. Only a record
            // proves what was spent.
            Ok(Probe::NotFound) => {
                return done(
                    Recovered::Unknown(
                        "the member has no record of the turn (it restarted, evicted it, or \
                         never received it)"
                            .into(),
                    ),
                    false,
                );
            }
            Ok(Probe::Ended(Some(usage))) => return done(Recovered::Known(usage), false),
            Ok(Probe::Ended(None)) => {
                let since = *ended_without_usage.get_or_insert_with(Instant::now);
                if since.elapsed() >= ENDED_USAGE_GRACE {
                    return done(Recovered::Unknown(no_usage_reported()), false);
                }
            }
            Ok(Probe::Running) => {
                if !cancelled {
                    cancelled = true;
                    match call(mur_home, member, "tasks/cancel", task_id, until).await {
                        Ok(_) => cancel_accepted = true,
                        Err(error) => {
                            tracing::warn!(member, task_id, %error, "delegate usage: tasks/cancel failed");
                        }
                    }
                }
            }
        }
        let nap = LATE_USAGE_POLL.min(until.saturating_duration_since(Instant::now()));
        tokio::time::sleep(nap).await;
    }
}

/// [`recover_delegate_usage`] for a caller that is not async — the router's
/// planning turn (#2858). It runs on its own thread with its own runtime, so
/// it works whether or not the caller sits on a tokio worker, and the
/// recovery logic stays in one place.
pub(crate) fn recover_turn_usage_blocking(
    mur_home: &Path,
    agent: &str,
    task_id: &str,
    wait: Duration,
) -> LateUsage {
    let lost = |why: String| LateUsage {
        spend: Recovered::Unknown(why),
        unconfirmed: true,
    };
    std::thread::scope(|s| {
        s.spawn(|| {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(recover_delegate_usage(mur_home, agent, task_id, wait)),
                Err(e) => lost(format!("no runtime to ask with: {e}")),
            }
        })
        .join()
        .unwrap_or_else(|_| lost("usage recovery panicked".into()))
    })
}

fn no_usage_reported() -> String {
    "the turn ended but the member reported no usage for it (restart it on a current build)".into()
}

/// How long a failed step may wait: [`LATE_USAGE_WAIT`], or less when the
/// run's deadline is nearer.
pub(crate) fn wait_budget(deadline_at: Option<Instant>, now: Instant) -> Duration {
    match deadline_at {
        Some(d) => d.saturating_duration_since(now).min(LATE_USAGE_WAIT),
        None => LATE_USAGE_WAIT,
    }
}

async fn probe(mur_home: &Path, member: &str, task_id: &str, until: Instant) -> Result<Probe> {
    match call(mur_home, member, "tasks/get", task_id, until).await {
        Ok(task) => Ok(classify(&task)),
        Err(e) if format!("{e:#}").contains(TASK_NOT_FOUND_CODE) => Ok(Probe::NotFound),
        Err(e) => Err(e),
    }
}

/// The task's state in the legacy spelling (`working`, `input-required`), read
/// from either generation of the wire: the flat `state` string, or the 1.0
/// `status.state` enum (`TASK_STATE_INPUT_REQUIRED`).
fn state_name(task: &Value) -> Option<String> {
    let raw = task
        .get("state")
        .or_else(|| task.get("status").and_then(|s| s.get("state")))
        .and_then(Value::as_str)?;
    let bare = raw.strip_prefix("TASK_STATE_").unwrap_or(raw);
    Some(bare.to_ascii_lowercase().replace('_', "-"))
}

fn classify(task: &Value) -> Probe {
    // An interrupted turn (`input-required`, `auth-required`) is parked, not
    // finished: it can still resume and spend, so it must not be read as ended.
    match state_name(task).as_deref() {
        Some("submitted" | "working" | "input-required" | "auth-required") => Probe::Running,
        _ => Probe::Ended(usage_holder(task).map(super::extract_usage)),
    }
}

/// The object whose `usage` field carries the turn's spend: the task itself on
/// the legacy wire, or its `metadata` on 1.0, where the Task has no top-level
/// `usage` and the runtime reports it under `metadata.usage`.
fn usage_holder(task: &Value) -> Option<&Value> {
    if task.get("usage").is_some() {
        return Some(task);
    }
    task.get("metadata").filter(|m| m.get("usage").is_some())
}

/// One call to the member, finished by `until` on the socket itself — so
/// the blocking dial cannot outlive the wait on its thread.
async fn call(
    mur_home: &Path,
    member: &str,
    method: &'static str,
    task_id: &str,
    until: Instant,
) -> Result<Value> {
    let home = mur_home.to_path_buf();
    let (m, id) = (member.to_string(), task_id.to_string());
    tokio::task::spawn_blocking(move || {
        crate::a2a_dial::dial_method_until(
            &home,
            &m,
            method,
            serde_json::json!({ "id": id }),
            until,
        )
    })
    .await
    .unwrap_or_else(|e| Err(anyhow::anyhow!("{method} task failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_is_capped_by_the_run_deadline() {
        let now = Instant::now();
        assert_eq!(wait_budget(None, now), LATE_USAGE_WAIT);
        assert_eq!(
            wait_budget(Some(now + Duration::from_secs(5)), now),
            Duration::from_secs(5)
        );
        assert_eq!(
            wait_budget(Some(now + LATE_USAGE_WAIT * 10), now),
            LATE_USAGE_WAIT
        );
        assert_eq!(wait_budget(Some(now), now), Duration::ZERO);
    }

    #[test]
    fn only_an_ended_turn_with_usage_counts_as_known() {
        let running = serde_json::json!({"state": "working"});
        assert!(matches!(classify(&running), Probe::Running));
        let old = serde_json::json!({"state": "completed"});
        assert!(matches!(classify(&old), Probe::Ended(None)));
        let done = serde_json::json!({"state": "failed",
            "usage": {"input_tokens": 10, "output_tokens": 2}});
        match classify(&done) {
            Probe::Ended(Some(u)) => assert_eq!(u.total(), 12),
            _ => panic!("an ended turn with usage is known"),
        }
    }

    #[test]
    fn a_parked_or_v1_spelled_turn_is_still_running() {
        for state in ["input-required", "auth-required"] {
            let t = serde_json::json!({ "state": state });
            assert!(matches!(classify(&t), Probe::Running), "{state}");
        }
        for state in [
            "TASK_STATE_WORKING",
            "TASK_STATE_SUBMITTED",
            "TASK_STATE_INPUT_REQUIRED",
            "TASK_STATE_AUTH_REQUIRED",
        ] {
            let t = serde_json::json!({ "status": { "state": state } });
            assert!(matches!(classify(&t), Probe::Running), "{state}");
        }
        for state in [
            "TASK_STATE_COMPLETED",
            "TASK_STATE_REJECTED",
            "TASK_STATE_CANCELED",
        ] {
            let t = serde_json::json!({ "status": { "state": state } });
            assert!(matches!(classify(&t), Probe::Ended(None)), "{state}");
        }
    }

    #[test]
    fn a_v1_ended_turn_reports_usage_from_metadata() {
        let t = serde_json::json!({
            "status": { "state": "TASK_STATE_COMPLETED" },
            "metadata": { "usage": { "input_tokens": 7, "output_tokens": 3 } }
        });
        match classify(&t) {
            Probe::Ended(Some(u)) => assert_eq!(u.total(), 10),
            _ => panic!("a v1 ended turn with metadata.usage is known"),
        }
    }
}
