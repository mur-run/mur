//! What a loop iteration really cost: every turn priced at its answering
//! model's own rates and billing, by the same pricer a one-shot run's
//! `cost_usd` guard uses ([`OneShotBudget`]). A subscription or local turn
//! adds nothing, so a fleet is no longer billed for every token at the
//! registry's dearest metered rate.
//!
//! #2082: the meter also holds the run's `cost_usd` DURING an iteration. The
//! loop arms it with the cap before each iteration ([`arm`]), and the DAG
//! polls it beside the kill-switch ([`iteration_halt`]), so spend that
//! reaches the cap mid-iteration starts no further step and cancels the
//! in-flight member turns — the same path a one-shot run's cap takes. That is
//! what lets iteration 1 run on a projection that only warns: the projection
//! is a guess, and the cap is now enforced on what was actually spent.
//!
//! Granularity is a member turn: a turn's usage is known when it ends, so one
//! turn can carry the total past the cap before anything can see it.

use std::path::Path;
use std::sync::Arc;

use mur_common::fleet::Fleet;

use crate::executor::dag::HaltSignal;

use super::super::oneshot_budget::OneShotBudget;
use super::{GuardRate, fleet_price_per_1k};

/// The meter for one loop run. `MUR_FLEET_COST_PER_1K` still pins one rate
/// for every metered token, as it did when the whole iteration was priced
/// flat. `capped` turns on the guessed-rate warnings: without a cap the
/// figure binds nothing, so a warning would only be noise.
pub(super) fn loop_meter(mur_home: &Path, fleet: &Fleet, capped: bool) -> Arc<OneShotBudget> {
    let pinned = fleet_price_per_1k(mur_home).1 == GuardRate::Env;
    let meter = OneShotBudget::meter(mur_home, fleet)
        .with_pinned_rate(pinned)
        .with_warnings(capped);
    if capped {
        meter.warn_unpriced();
    }
    Arc::new(meter)
}

/// What the meter counted since the last call: this iteration's spend. Always
/// moves `metered` forward, so a turn is never billed to two iterations, even
/// when the caller charges the projection instead.
pub(super) fn iteration_cost(meter: &OneShotBudget, metered: &mut f64) -> f64 {
    let now = meter.spent_usd();
    let cost = (now - *metered).max(0.0);
    *metered = now;
    cost
}

/// Hold this iteration to `cap` (`None` = uncapped). `spent` is the run's
/// total so far and `metered` the part of it the meter already counted; the
/// rest (a resumed run's earlier spend, a projection charged for an
/// iteration that reported no usage) is carried toward the cap. Returns
/// whether the cap is already reached, so the loop stops before planning.
pub(super) fn arm(meter: &OneShotBudget, cap: Option<f64>, spent: f64, metered: f64) -> bool {
    meter.set_cap(cap.unwrap_or(f64::INFINITY), spent - metered);
    meter.tripped()
}

/// What the DAG polls during an iteration. The cost cap rides as the control
/// signal's `inner`, so precedence is decided in one place
/// ([`halt_signal`](super::super::control::halt_signal)): Stop, Cancel, the
/// cap, Pause. A run whose budget is spent therefore ends on its limit instead
/// of parking as a resumable pause. `pausable` gates only the pause half; the
/// cap applies either way. `job_id` is the job a cancel must name (`None`: no
/// job is active, so cancel cannot fire); the returned latch records whether
/// one did.
pub(super) fn iteration_halt(
    mur_home: &Path,
    name: &str,
    run_id: &str,
    job_id: Option<&str>,
    pausable: bool,
    meter: &Arc<OneShotBudget>,
) -> (HaltSignal, super::super::control::CancelLatch) {
    super::super::control::halt_signal(
        mur_home,
        name,
        super::super::control::HaltScope {
            run_id,
            job_id,
            pausable,
            inner: Some(meter.halt_signal()),
        },
    )
}

/// What one iteration is charged. Usage reported by either the member turns or
/// the router's synthesis turn means `metered_cost` is real and is charged as is —
/// including 0.0 for a subscription or local turn. A 0-token result (older
/// runtime, stub, reply without usage) is charged the `projection`, so the
/// budget guard never silently under-counts.
pub(super) fn settle_iteration(
    member_tokens: u64,
    synthesis_tokens: u64,
    metered_cost: f64,
    projection: f64,
) -> f64 {
    if member_tokens.saturating_add(synthesis_tokens) > 0 {
        metered_cost
    } else {
        projection
    }
}

#[cfg(test)]
mod tests {
    use super::settle_iteration;

    #[test]
    fn reported_usage_charges_metered_cost_not_projection() {
        assert_eq!(settle_iteration(500, 0, 0.03, 0.40), 0.03, "member tokens");
        assert_eq!(
            settle_iteration(0, 300, 0.02, 0.40),
            0.02,
            "synthesis-only tokens"
        );
    }

    /// Tokens were used but the turn was free: the charge is the metered 0.0,
    /// never the projection.
    #[test]
    fn subscription_or_local_turn_charges_nothing() {
        assert_eq!(settle_iteration(500, 0, 0.0, 0.40), 0.0);
    }

    #[test]
    fn zero_token_iteration_falls_back_to_projection() {
        assert_eq!(settle_iteration(0, 0, 0.0, 0.40), 0.40);
    }
}
