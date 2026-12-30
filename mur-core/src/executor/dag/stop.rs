//! #2036: the launching scope's kill-switch, honoured inside a DAG run.
//!
//! The fleet loop used to check `mur fleet stop` only between iterations, and
//! the one-shot run only before it started. A run already inside
//! `execute_dag` ran every step to completion — billed — and could even end
//! `done`. The executor knows nothing about fleets, so the caller hands it a
//! [`StopSignal`]; the executor polls it at every step boundary and, while a
//! delegated member turn is in flight, every [`STOP_POLL_INTERVAL`]. A trip
//! mid-turn sends `tasks/cancel` for the member's task, as the review
//! watchdog does (#1758).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde_json::Value;

use super::DagExecOptions;
use crate::run_status::{RunKind, State, store};

/// "Has the operator asked this run to stop?" MUST be cheap: it is polled
/// once a second for every in-flight delegate.
pub type StopSignal = Arc<dyn Fn() -> bool + Send + Sync>;

/// How often an in-flight delegate re-reads the stop signal. Matches the
/// review watchdog's cadence, so a stop takes effect within about a second
/// on both paths.
pub(crate) const STOP_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// What a stopped step says about itself, in the step event and its output.
pub(crate) const STOPPED_REASON: &str = "stopped: the kill-switch was engaged (`mur fleet stop`)";

/// What a step halted by a pause says about itself.
pub const PAUSED_REASON: &str =
    "paused: `mur fleet pause` halted this run at a safe point; it resumes from here";

/// What a step halted by a single-job cancel says about itself. Unlike the
/// kill-switch it ends one job, not the fleet: the loop goes on to the next.
pub const CANCELED_REASON: &str =
    "canceled: `mur fleet cancel` ended this job; the loop continues with the next one";

/// What a step halted by `mur job stop` says about itself.
pub(crate) const JOB_STOPPED_REASON: &str = "stopped: `mur job stop` ended this run";

/// Why a run was halted from outside. `Stop` is the kill-switch and ends the
/// run for good; `Pause` halts it the same way but leaves it resumable, so the
/// executor must close the channel differently (pause/resume design §5.2).
/// `Pause` is graceful: it starts no further step but lets every member turn
/// already in flight finish, so nothing is discarded or repeated on resume.
/// `PauseNow` (#2492, `mur fleet pause --now`) is the same halt that also
/// cancels those turns with `tasks/cancel`; they re-run from their start.
/// `Limit` is a run limit (e.g. `cost_usd`) that ended the run as `Stop`
/// does; it carries the text halted steps report, so a limit is never
/// mistaken for an operator's `mur fleet stop` (#2130). `Cancel` ends one job
/// the same way but is not a fleet-wide stop: the run halts as `Stopped` and
/// its steps carry [`CANCELED_REASON`]. `JobStop` is `mur job stop` (#3313),
/// for the runs that belong to no fleet. Precedence, highest first: Stop,
/// JobStop, Cancel, Limit, PauseNow, Pause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HaltReason {
    Stop,
    JobStop,
    Pause,
    PauseNow,
    Cancel,
    Limit(String),
}

impl HaltReason {
    /// Does this halt cancel a member turn already in flight? Every halt does
    /// except the graceful [`HaltReason::Pause`], which waits the turn out.
    ///
    /// This also decides which halts a later `Cancel` must not take over: the
    /// fleet halt signal settles on the first reason that interrupts a turn,
    /// and a graceful `Pause` is not one, so a cancel that lands during it
    /// still takes effect. The precedence order above and that rule in
    /// `cmd::fleet::control` must change together.
    pub fn interrupts_turn(&self) -> bool {
        !matches!(self, HaltReason::Pause)
    }

    /// Is this halt a pause, of either kind (the run stays resumable)?
    pub fn is_pause(&self) -> bool {
        matches!(self, HaltReason::Pause | HaltReason::PauseNow)
    }
}

/// "Should this run halt, and why?" Same cost contract as [`StopSignal`]: it
/// is polled once a second per in-flight delegate. Stop MUST be reported ahead
/// of pause when both are set.
pub type HaltSignal = Arc<dyn Fn() -> Option<HaltReason> + Send + Sync>;

/// `opts` with `mur job stop` on this run as a halt, ahead of the caller's own
/// (#3313). The run's record is the request: the command marks it `stopped`.
/// A fleet run is left alone: its kill-switch is `mur fleet stop`, already in
/// `opts`.
pub(super) fn with_job_stop<'a>(
    opts: &DagExecOptions<'a>,
    recorded: Option<RunKind>,
    record_dir: &Path,
) -> DagExecOptions<'a> {
    let mut opts = opts.clone();
    if recorded.is_some_and(|kind| kind != RunKind::Fleet) {
        let (dir, halt) = (record_dir.to_path_buf(), opts.halt.take());
        opts.halt = Some(Arc::new(move || {
            let record = store::load_dir(&dir).ok().flatten();
            if record.is_some_and(|r| r.state == State::Stopped) {
                return Some(HaltReason::JobStop);
            }
            halt.as_ref().and_then(|h| h())
        }));
    }
    opts
}

/// Why the run should halt right now, if it should. The plain `stop` signal
/// is always a [`HaltReason::Stop`] and is read first, so a stop outranks a
/// pause whichever signal carried it.
pub(super) fn halt_reason(opts: &DagExecOptions<'_>) -> Option<HaltReason> {
    if opts.stop.as_ref().is_some_and(|s| s()) {
        return Some(HaltReason::Stop);
    }
    opts.halt.as_ref().and_then(|h| h())
}

/// True when either signal says the run should halt.
pub(super) fn stop_requested(opts: &DagExecOptions<'_>) -> bool {
    halt_reason(opts).is_some()
}

/// True when the halt in force cancels a turn already in flight. Failure
/// paths ask this, not [`stop_requested`]: a step that failed on its own while
/// a graceful pause waited it out was not cancelled by anything, so its
/// failure is real and must not be hidden as a stop (#2492).
pub(super) fn interrupt_requested(opts: &DagExecOptions<'_>) -> bool {
    halt_reason(opts).is_some_and(|r| r.interrupts_turn())
}

/// What a halted step reports, matched to why it halted.
pub(super) fn halted_reason_text(opts: &DagExecOptions<'_>) -> String {
    match halt_reason(opts) {
        Some(r) if r.is_pause() => PAUSED_REASON.to_string(),
        Some(HaltReason::JobStop) => JOB_STOPPED_REASON.to_string(),
        Some(HaltReason::Cancel) => CANCELED_REASON.to_string(),
        Some(HaltReason::Limit(why)) => why,
        _ => STOPPED_REASON.to_string(),
    }
}

/// Both signals folded into the one boolean an in-flight delegate polls. A
/// graceful pause is deliberately not part of it: that halt must not cancel
/// the turn (#2492) — it only keeps the run from starting the next step.
pub(super) fn watch_signal(opts: &DagExecOptions<'_>) -> Option<StopSignal> {
    if opts.stop.is_none() && opts.halt.is_none() {
        return None;
    }
    let (stop, halt) = (opts.stop.clone(), opts.halt.clone());
    Some(Arc::new(move || {
        stop.as_ref().is_some_and(|s| s())
            || halt
                .as_ref()
                .is_some_and(|h| h().is_some_and(|r| r.interrupts_turn()))
    }))
}

/// How a watched delegate dial ended.
pub(super) enum DelegateDial {
    /// The member answered (or the dial failed) before any stop.
    Replied(Result<Value>),
    /// The stop signal tripped first; `tasks/cancel` has been sent and the
    /// member accepted it.
    Stopped,
    /// The stop signal tripped first but the member refused the
    /// `tasks/cancel` (or it never reached it) — its turn may still be
    /// running and spending, so this is NOT a clean stop (#2503).
    CancelRefused(anyhow::Error),
}

/// Dial `channel/delegate` on a blocking thread, polling `stop` while it is
/// in flight. On a trip, ask the member to cancel `task_id` and return at
/// once — the abandoned dial ends on its own when the member answers the
/// cancel (or its io timeout fires).
///
/// The dial always runs on the blocking pool, stop signal or not: it is a
/// synchronous socket read that can last many minutes, and it used to sit on
/// an async worker thread for all of them.
pub(super) async fn dial_delegate_watched(
    mur_home: &Path,
    member: &str,
    task_id: &str,
    params: Value,
    stop: Option<&StopSignal>,
) -> DelegateDial {
    let home = mur_home.to_path_buf();
    let target = member.to_string();
    let mut dial = tokio::task::spawn_blocking(move || {
        crate::a2a_dial::dial_method(
            &home,
            &target,
            "channel/delegate",
            params,
            crate::a2a_dial::DialMode::RequireRunning,
        )
    });
    let joined = |r: std::result::Result<Result<Value>, tokio::task::JoinError>| {
        r.unwrap_or_else(|e| Err(anyhow!("delegate dial task failed: {e}")))
    };
    let Some(stop) = stop else {
        return DelegateDial::Replied(joined(dial.await));
    };
    // First poll one interval out, not at once: the step already read the
    // signal right before dialing (`step.rs`), so an immediate tick only
    // re-reads it, and when the task is scheduled late that read lands after
    // the member has answered — a pause or cap raised by the reply then
    // cancels a turn that already spent (#2815).
    let mut tick = tokio::time::interval_at(
        tokio::time::Instant::now() + STOP_POLL_INTERVAL,
        STOP_POLL_INTERVAL,
    );
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            // A finished dial wins over a tick that is ready at the same
            // time (#2815): the member already answered and spent, so
            // cancelling it would throw the reply away and book a spend-less
            // `Stopped` where the cap — or the pause — should read it. The
            // default random pick made that a coin flip whenever the task was
            // scheduled late.
            biased;
            r = &mut dial => return DelegateDial::Replied(joined(r)),
            _ = tick.tick() => {
                if stop() {
                    return match cancel_member_task(mur_home, member, task_id).await {
                        Ok(()) => DelegateDial::Stopped,
                        Err(error) => DelegateDial::CancelRefused(error),
                    };
                }
            }
        }
    }
}

/// Ask the member's runtime to stop working (and spending) on `task_id`.
/// The runtime registers a `run_sync` turn under the caller's `ct-…` id, so
/// the id we minted for the delegation is the one it cancels by. A refusal is
/// returned (and logged): the member's turn may keep running and billing, so
/// the caller must not report the delegation as cleanly stopped (#2503).
async fn cancel_member_task(mur_home: &Path, member: &str, task_id: &str) -> Result<()> {
    let home = mur_home.to_path_buf();
    let (m, id) = (member.to_string(), task_id.to_string());
    let res = tokio::task::spawn_blocking(move || {
        crate::a2a_dial::dial_method(
            &home,
            &m,
            "tasks/cancel",
            serde_json::json!({ "id": id }),
            crate::a2a_dial::DialMode::RequireRunning,
        )
    })
    .await;
    match res {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => {
            tracing::warn!(member, task_id, %error, "kill-switch: tasks/cancel failed");
            Err(error)
        }
        Err(error) => {
            tracing::warn!(member, task_id, %error, "kill-switch: tasks/cancel task failed");
            Err(anyhow!("tasks/cancel task failed: {error}"))
        }
    }
}
