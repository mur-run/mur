//! The seam that connects triage to a real dispatch.
//!
//! [`super::triage`] decides, [`super::triage_model`] asks, and
//! [`super::triage_calibration`] scores — but until something calls them in
//! order around an actual run, all three are library surface producing no
//! numbers. This module is that call, and it is deliberately the only place
//! where the three meet.
//!
//! # Shadow mode, and why the default is not to enforce
//!
//! Triage ships OFF as a gate. It runs, it records, and it lets the dispatch
//! through regardless of what it decided. That is not timidity — it is the
//! only way the feedback loop can ever produce evidence.
//!
//! `triage_calibration` cannot score a hold-back: if triage stops a task, the
//! run never happens, so nobody can say whether it would have been fine. That
//! is the `held_back` counter, and it is unfalsifiable by construction. A
//! triage that enforces from day one therefore generates exactly the evidence
//! that cannot justify it, and the first time it wrongly blocks a task, the
//! user sees a fleet that refuses work for a reason nobody measured.
//!
//! Shadow mode inverts that. Every hold-back is recorded as a prediction and
//! the run proceeds anyway, so the outcome arrives and
//! `Calibration::shadow_precision` can answer the one question that matters:
//! when triage wanted to stop something, how often was it right? Turning
//! `triage.enforce` on before that number exists is a decision made on
//! nothing.
//!
//! # What is guaranteed regardless of configuration
//!
//! - **Nothing here can widen a limit.** The gate receives `ResolvedLimits`
//!   and passes them through untouched; there is no return path that grants
//!   budget.
//! - **A failure here never blocks a dispatch.** Model down, ledger
//!   unwritable, disk full — every path ends in the run proceeding, because a
//!   triage step that can stop the fleet is a new way to take the fleet down.
//!   This mirrors `triage::triage`, which never returns `Err`.
//! - **Recording is best-effort and says so.** A lost ledger write is logged
//!   at `warn` and dropped. It costs a sample, not a run.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use mur_common::limits::ResolvedLimits;
use tokio::sync::Semaphore;

use super::triage::{Decision, TriageOutcome};
use super::triage_calibration::{CalibrationLog, OutcomeRecord};
use super::triage_model::TriageModel;

/// How long triage may take before it is treated as unavailable.
///
/// Short on purpose: this is pure overhead on the dispatch path, paid before
/// any real work starts. A triage that takes longer than this has already
/// cost more than the mistake it was trying to prevent is worth catching
/// late.
pub const TRIAGE_TIMEOUT: Duration = Duration::from_secs(20);

/// Where the calibration ledger lives. One directory for the whole install:
/// the sample is small and thinly spread, and splitting it per fleet would
/// mean no fleet ever accumulates enough verdicts to compute a rate from.
pub fn calibration_dir(mur_home: &Path) -> std::path::PathBuf {
    mur_home.join("triage-calibration")
}

/// What the gate concluded, and whether that conclusion was allowed to act.
#[derive(Debug, Clone)]
pub struct GateResult {
    /// What triage decided, for the record and for display.
    pub outcome: TriageOutcome,
    /// Was the decision binding? False in shadow mode (the default).
    pub enforced: bool,
}

impl GateResult {
    /// Should the caller stop? Only ever true when triage decided against the
    /// task AND the user opted into enforcement.
    pub fn blocks(&self) -> bool {
        self.enforced && self.outcome.decision != Decision::Proceed
    }

    /// One line for the console, written so the shadow case cannot be mistaken
    /// for a block. Silence when triage had nothing to say: a gate that
    /// narrates every uneventful dispatch trains people to skip its output.
    pub fn console_line(&self) -> Option<String> {
        if self.outcome.decision == Decision::Proceed {
            return None;
        }
        let what = match self.outcome.decision {
            Decision::Proceed => unreachable!("guarded above"),
            Decision::Split => "should be split",
            Decision::AskHuman => "needs a human's call",
            Decision::Reject => "should not run",
        };
        Some(if self.enforced {
            format!("  ✗ triage: this task {what} — not dispatching")
        } else {
            format!(
                "  ℹ triage (shadow): this task {what} — dispatching anyway, recording the prediction"
            )
        })
    }
}

/// Run triage for one about-to-be-dispatched task and record the verdict.
///
/// `task_id` MUST be the same id later handed to [`record_outcome`], or the
/// two halves never pair and the verdict counts as `unpaired_verdicts`.
///
/// Never fails: every error path yields a `Proceed` outcome. See the module
/// header for why that is a design guarantee rather than leniency.
pub async fn gate(
    mur_home: &Path,
    task_id: &str,
    description: &str,
    limits: &ResolvedLimits,
    enforce: bool,
) -> GateResult {
    gate_within(
        TRIAGE_TIMEOUT,
        mur_home,
        task_id,
        description,
        limits,
        enforce,
    )
    .await
}

/// The triage model, built on a thread of its own because that reads its key.
/// A keychain may ask the user first, and the read blocks until somebody
/// answers; the caller's time limit cannot interrupt it.
///
/// Not `spawn_blocking`: the async runtime waits for those threads when it
/// shuts down, so the wait would only move to the end of the command. A thread
/// left behind here ends with the process, and there is never more than one for
/// each home: the daemon would otherwise gather one for every dispatch. Later
/// dispatches wait for it within their own time limit.
async fn open_model(mur_home: &Path) -> Result<TriageModel, String> {
    static OPENING: LazyLock<Mutex<HashMap<PathBuf, Arc<Semaphore>>>> =
        LazyLock::new(Mutex::default);
    let home = mur_home.to_owned();
    let opening = OPENING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(home.clone())
        .or_insert_with(|| Arc::new(Semaphore::new(1)))
        .clone();
    let permit = opening.acquire_owned().await.map_err(|e| e.to_string())?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("triage-model".into())
        .spawn(move || {
            let _permit = permit;
            // Nobody listens any more once the time is up.
            let _ = tx.send(TriageModel::from_home(&home));
        })
        .map_err(|e| format!("triage model could not be opened: {e}"))?;
    rx.await
        .map_err(|_| "triage model could not be opened".to_string())?
}

/// [`gate`] with its time limit passed in, for tests.
async fn gate_within(
    timeout: Duration,
    mur_home: &Path,
    task_id: &str,
    description: &str,
    limits: &ResolvedLimits,
    enforce: bool,
) -> GateResult {
    let outcome = super::triage::triage(description, limits, timeout, |prompt| async move {
        open_model(mur_home).await?.ask(prompt, timeout).await
    })
    .await;

    // Best-effort: a verdict that cannot be written costs a sample, never a
    // run. Logged rather than swallowed so a permanently broken ledger is
    // findable — a silently empty calibration reads exactly like a triage
    // that never fires.
    match CalibrationLog::open(&calibration_dir(mur_home)) {
        Ok(mut log) => {
            if let Err(error) = log.record_verdict(task_id, &outcome, enforce) {
                tracing::warn!(%task_id, %error, "triage verdict not recorded; calibration will show it unpaired");
            }
        }
        Err(error) => {
            tracing::warn!(%error, "triage calibration ledger unavailable; verdict not recorded");
        }
    }

    GateResult {
        outcome,
        enforced: enforce,
    }
}

/// Record what the run actually cost, closing the loop on an earlier
/// [`gate`] call with the same `task_id`.
///
/// Best-effort by the same rule: a lost outcome makes its verdict unpaired,
/// which `Calibration` reports rather than hides.
pub fn record_outcome(
    mur_home: &Path,
    task_id: &str,
    spent_usd: Option<f64>,
    elapsed: Duration,
    stop_reason: Option<String>,
    success: bool,
) {
    let rec = OutcomeRecord {
        task_id: task_id.to_string(),
        spent_usd,
        elapsed_secs: elapsed.as_secs(),
        stop_reason,
        success,
    };
    match CalibrationLog::open(&calibration_dir(mur_home)) {
        Ok(mut log) => {
            if let Err(error) = log.record_outcome(rec) {
                tracing::warn!(%task_id, %error, "triage outcome not recorded; its verdict stays unpaired");
            }
        }
        Err(error) => {
            tracing::warn!(%error, "triage calibration ledger unavailable; outcome not recorded");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::triage::{Basis, Prefilter};
    use crate::executor::triage_calibration::{CalibrationEvent, calibrate};
    use mur_common::limits::{Resolved, Source, Stuck};

    fn limits(cost: Option<f64>) -> ResolvedLimits {
        ResolvedLimits {
            deadline: Resolved {
                value: Some(Duration::from_secs(600)),
                source: Source::BuiltIn,
            },
            stuck: Resolved {
                value: Stuck::After(Duration::from_secs(600)),
                source: Source::BuiltIn,
            },
            cost_usd: Resolved {
                value: cost,
                source: Source::BuiltIn,
            },
        }
    }

    fn result(decision: Decision, enforced: bool) -> GateResult {
        GateResult {
            outcome: TriageOutcome {
                decision,
                basis: Basis::NoRuleFired,
                prefilter: Prefilter::Skip,
                limits: limits(None),
            },
            enforced,
        }
    }

    /// The default posture: triage disagrees, the work happens anyway.
    #[test]
    fn a_shadow_hold_back_never_blocks() {
        for d in [Decision::Split, Decision::AskHuman, Decision::Reject] {
            assert!(
                !result(d, false).blocks(),
                "shadow mode must never stop a dispatch"
            );
        }
    }

    /// Enforcement is the only thing that can stop a dispatch.
    #[test]
    fn only_an_enforced_hold_back_blocks() {
        for d in [Decision::Split, Decision::AskHuman, Decision::Reject] {
            assert!(result(d, true).blocks());
        }
    }

    /// A proceed cannot block in either mode — enforcing must not invent a
    /// refusal out of agreement.
    #[test]
    fn a_proceed_never_blocks_in_either_mode() {
        assert!(!result(Decision::Proceed, false).blocks());
        assert!(!result(Decision::Proceed, true).blocks());
    }

    /// The console must not let a shadow note read as a refusal — that is the
    /// exact confusion that would make someone "fix" a fleet that is fine.
    #[test]
    fn the_shadow_line_says_it_is_dispatching_anyway() {
        let line = result(Decision::Reject, false).console_line().unwrap();
        assert!(line.contains("shadow"), "{line}");
        assert!(line.contains("dispatching anyway"), "{line}");
        assert!(!line.contains("not dispatching"), "{line}");
    }

    /// An enforced refusal must say plainly that nothing ran.
    #[test]
    fn the_enforced_line_says_nothing_was_dispatched() {
        let line = result(Decision::Reject, true).console_line().unwrap();
        assert!(line.contains("not dispatching"), "{line}");
        assert!(!line.contains("shadow"), "{line}");
    }

    /// An uneventful triage says nothing at all.
    #[test]
    fn a_proceed_prints_nothing() {
        assert!(result(Decision::Proceed, false).console_line().is_none());
        assert!(result(Decision::Proceed, true).console_line().is_none());
    }

    /// End to end through the real ledger: a gate call followed by an outcome
    /// with the same id must pair, because an id mismatch is the one bug that
    /// would silently produce a permanently empty calibration.
    #[tokio::test]
    async fn a_gated_dispatch_and_its_outcome_pair_in_the_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        // A temp home sets no triage model, so triage degrades to Proceed —
        // exactly the path a real machine takes when its model is down, and
        // it must still record.
        let g = gate(
            home,
            "task-1",
            "refactor mur-core and mur-common end to end",
            &limits(Some(1.0)),
            false,
        )
        .await;
        assert_eq!(
            g.outcome.decision,
            Decision::Proceed,
            "an unavailable model must degrade to Proceed, never block"
        );

        record_outcome(
            home,
            "task-1",
            Some(2.0),
            Duration::from_secs(30),
            Some("deadline".into()),
            false,
        );

        let events: Vec<CalibrationEvent> =
            mur_common::ledger::Ledger::<CalibrationEvent>::scan_days(&calibration_dir(home), 2)
                .into_iter()
                .flatten()
                .collect();
        assert_eq!(events.len(), 2, "one verdict + one outcome");

        let c = calibrate(events);
        assert_eq!(c.paired, 1, "the two halves must pair on task_id");
        assert_eq!(c.unpaired_verdicts, 0);
        assert_eq!(c.unpaired_outcomes, 0);
        // Degraded proceed = a default, not a judgement.
        assert_eq!(c.proceeded, 0);
        assert_eq!(c.proceeded_by_default, 1);
        assert_eq!(c.default_overran, 1, "it blew past a $1.00 cap at $2.00");
    }

    /// A mismatched id is the silent failure mode this seam exists to avoid,
    /// so it is asserted to be VISIBLE rather than merely absent.
    #[tokio::test]
    async fn a_mismatched_id_shows_up_as_unpaired_not_as_success() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let _ = gate(home, "task-a", "migrate everything", &limits(None), false).await;
        record_outcome(home, "task-b", None, Duration::from_secs(1), None, true);

        let c = CalibrationLog::calibration(&calibration_dir(home), 2);
        assert_eq!(c.paired, 0);
        assert_eq!(c.unpaired_verdicts, 1);
        assert_eq!(c.unpaired_outcomes, 1);
    }

    /// A home whose triage model gets its key from `command`.
    #[cfg(unix)]
    fn home_with_key_from(command: &str, privacy_local_only: bool) -> tempfile::TempDir {
        use mur_common::model::{BillingMode, ModelEntry, ModelRegistry, RoleEntry, TRIAGE_ROLE};
        let tmp = tempfile::tempdir().unwrap();
        let mut reg = ModelRegistry::default();
        reg.models.insert(
            "m".into(),
            ModelEntry {
                provider: "openai".into(),
                model: "some-model".into(),
                // Port 1 is reserved and nothing listens there.
                base_url: Some("http://127.0.0.1:1/v1".into()),
                secret: Some(mur_common::secret::SecretRef::Cmd(command.into())),
                billing: Some(BillingMode::Local),
                ..Default::default()
            },
        );
        reg.roles.insert(
            TRIAGE_ROLE.into(),
            RoleEntry {
                primary: "m".into(),
                privacy_local_only,
                ..Default::default()
            },
        );
        reg.save_to(&tmp.path().join("models.yaml")).unwrap();
        tmp
    }

    /// A key can come from a slow command, or from a keychain that asks the
    /// user first. Dispatch waits for neither.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_that_does_not_arrive_cannot_hold_up_a_dispatch() {
        const KEY_SECS: u64 = 30;
        let home = home_with_key_from(&format!("sleep {KEY_SECS}"), false);
        let started = std::time::Instant::now();
        let g = gate_within(
            Duration::from_millis(200),
            home.path(),
            "t",
            "migrate everything",
            &limits(None),
            true,
        )
        .await;
        assert!(
            started.elapsed() < Duration::from_secs(KEY_SECS / 2),
            "waited {:?} for the key",
            started.elapsed()
        );
        assert!(!g.blocks());
        assert!(
            matches!(g.outcome.basis, Basis::Degraded(_)),
            "{:?}",
            g.outcome.basis
        );
    }

    /// The daemon runs for days; a key prompt that nobody answers must not
    /// cost it a thread for every dispatch.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_that_does_not_arrive_is_waited_for_only_once() {
        for local_only in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let reads = dir.path().join("reads");
            let command = format!("sh -c 'echo x >> \"{}\"; sleep 30'", reads.display());
            let home = home_with_key_from(&command, local_only);
            for _ in 0..3 {
                let g = gate_within(
                    Duration::from_secs(1),
                    home.path(),
                    "t",
                    "migrate everything",
                    &limits(None),
                    true,
                )
                .await;
                assert!(
                    matches!(g.outcome.basis, Basis::Degraded(_)),
                    "{:?}",
                    g.outcome.basis
                );
            }
            let reads = std::fs::read_to_string(&reads).unwrap();
            assert_eq!(reads.lines().count(), 1, "local only: {local_only}");
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_no_rule_flags_does_not_read_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let read = dir.path().join("read");
        let home = home_with_key_from(&format!("touch '{}'", read.display()), false);
        let g = gate(home.path(), "t", "fix a typo", &limits(Some(1.0)), true).await;
        assert!(
            matches!(g.outcome.basis, Basis::NoRuleFired),
            "{:?}",
            g.outcome.basis
        );
        assert!(!read.exists());
    }
}
