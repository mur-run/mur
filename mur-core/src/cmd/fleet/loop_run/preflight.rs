//! What a fleet run tells the operator about its bounds and spend before the
//! first iteration, and the spend figures the guards then enforce.

use std::path::Path;

use mur_common::fleet::Fleet;

use super::super::billing::FleetBilling;
use super::{
    FleetBounds, GuardRate, estimate_iteration_cost_usd, fleet_price_per_1k, no_cap_notice,
};

/// The spend side of a run's bounds, resolved once at its start.
pub(super) struct SpendPlan {
    pub billing: FleetBilling,
    /// The cap the budget guard enforces (`None` = no positive cap). Held on
    /// every fleet, free ones included: a fallback can hand any turn to a
    /// metered model, and the meter counts only metered shares.
    pub budget: Option<f64>,
    /// Forward estimate of one iteration's cost before any real data, and the
    /// fail-safe fallback when an iteration reports no token usage, so spend
    /// can never silently under-count.
    pub projection: f64,
}

/// Name missing program dependencies and ignored settings. Never blocks the run.
pub(super) fn warn_before_run(mur_home: &Path, fleet: &Fleet, name: &str) {
    // Best-effort program-deps preflight — informational only, never blocks
    // the loop. A load/aggregate error is swallowed.
    let _ = (|| -> anyhow::Result<()> {
        let deps = crate::cmd::deps::aggregate_fleet(mur_home, name)?;
        let report = crate::cmd::deps::doctor::build_report(&deps, mur_home);
        if crate::cmd::deps::doctor::missing_count(&report) > 0 {
            eprintln!(
                "warning: fleet '{name}' has missing program dependencies — run `mur fleet doctor {name}` for details or `mur fleet install-deps {name}` to install them."
            );
        }
        Ok(())
    })();

    if fleet
        .loop_cfg
        .as_ref()
        .is_some_and(|l| l.max_iterations != 0)
    {
        println!(
            "  ℹ fleet.yaml loop.max_iterations is IGNORED since 2.79 — remove it (mur fleet limits {name})"
        );
    }
}

/// Print the run's bounds and every spend caveat, and resolve the spend plan.
pub(super) fn spend_plan(
    mur_home: &Path,
    fleet: &Fleet,
    name: &str,
    bounds: &FleetBounds,
) -> SpendPlan {
    let deadline = Some(bounds.deadline);
    println!(
        "  bounds: deadline {} ← {}; stuck {}",
        crate::cmd::limits::fmt_dur(bounds.deadline),
        bounds.deadline_source.label(),
        match bounds.stuck {
            mur_common::limits::Stuck::Off => "off".to_string(),
            mur_common::limits::Stuck::After(d) => crate::cmd::limits::fmt_dur(d),
        }
    );
    let billing = super::super::billing::fleet_billing(mur_home, fleet);
    // #2082: the cap is enforced on actual metered spend, so it holds on a
    // fleet whose primaries are free exactly as a one-shot run's does. It
    // used to be dropped there because it guarded a projection of money
    // nobody was paying; it no longer guards a projection.
    let budget = bounds.cost_usd.filter(|&b| b > 0.0);
    if budget.is_some() && !billing.billable {
        println!(
            "  ℹ fleet '{name}' runs on local/subscription models — cost_usd counts only turns \
             a fallback hands to a metered model"
        );
    }
    if !billing.unknown.is_empty() {
        let who: Vec<String> = billing
            .unknown
            .iter()
            .map(|(a, m)| format!("{a} ({m})"))
            .collect();
        println!(
            "  ⚠ billing unknown for {} — treated as metered. Mark a local model with `billing: local` in models.yaml",
            who.join(", ")
        );
    }
    let price_per_1k = fleet_price_per_1k(mur_home);
    if let (rate, GuardRate::Default) = price_per_1k
        && budget.is_some()
    {
        // Enforcing on a guess is better than not enforcing, but silently
        // enforcing on one turns "stopped on budget" into a number the user
        // has no way to reconcile against a real bill.
        println!(
            "  ⚠ budget enforced at the default ${rate}/1k — no metered model in \
             models.yaml carries a rate, so spend is a guess. `mur model add` records a real one."
        );
    }
    let price_per_1k = price_per_1k.0;
    if let Some(line) = no_cap_notice(&billing, budget, deadline, price_per_1k) {
        println!("  {line}");
    }
    let projection = member_projection(mur_home, fleet, price_per_1k);
    SpendPlan {
        billing,
        budget,
        projection,
    }
}

/// Iteration-1 forward estimate, member by member. A subscription or local
/// member cannot spend, so it adds nothing; a metered member is priced at its
/// own model's output rate, falling back to the fleet-wide `fallback_per_1k`
/// when that model carries no rate or cannot be resolved (never cheaper than
/// the conservative reading for an unknown).
pub(super) fn member_projection(mur_home: &Path, fleet: &Fleet, fallback_per_1k: f64) -> f64 {
    let lookup = super::super::billing::billing_lookup(mur_home);
    let registry = mur_common::model::ModelRegistry::load_from(&mur_home.join("models.yaml")).ok();
    let own_rate = |agent: &str| -> Option<f64> {
        let model_ref = mur_common::agent::AgentProfile::load(mur_home, agent)
            .ok()?
            .model_ref?;
        registry
            .as_ref()?
            .models
            .get(&model_ref)?
            .effective_costs()
            .1
    };
    // An explicit override pins one rate for everyone, as it does elsewhere.
    // Same test as the loop meter's, so a value it rejects pins nothing here.
    let pinned = fleet_price_per_1k(mur_home).1 == GuardRate::Env;
    fleet
        .members
        .iter()
        .filter(|m| super::super::billing::agent_bills(lookup(m)))
        .map(|m| {
            let rate = if pinned { None } else { own_rate(m) };
            estimate_iteration_cost_usd(1, rate.unwrap_or(fallback_per_1k))
        })
        .sum()
}
