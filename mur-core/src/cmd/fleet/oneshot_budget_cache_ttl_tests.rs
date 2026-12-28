//! Cache writes under `cache_ttl: 1h`, as the `cost_usd` guard prices them.

use super::*;
use mur_common::model::{BillingMode, CacheTtl};

fn registry(cache_ttl: Option<CacheTtl>) -> BTreeMap<String, ModelEntry> {
    let opus = ModelEntry {
        model: "claude-opus-5-6".into(),
        billing: Some(BillingMode::UsageBilled),
        input_cost_per_1k: Some(0.004),
        output_cost_per_1k: Some(0.02),
        cache_read_cost_per_1k: Some(0.0002),
        cache_write_cost_per_1k: Some(0.005),
        cache_ttl,
        ..Default::default()
    };
    BTreeMap::from([("opus".to_string(), opus)])
}

#[test]
fn a_turn_on_a_1h_entry_is_charged_the_1h_write_rate() {
    let spent = |cache_ttl| {
        let agents = HashMap::from([(
            "api".to_string(),
            AgentBilling {
                bills: true,
                model_ref: None,
            },
        )]);
        let budget = OneShotBudget::new(100.0, 1.0, "router".into(), agents, registry(cache_ttl));
        let share = ModelShare {
            registry_key: Some("opus".into()),
            input: 10_000,
            cache_write: 10_000,
            ..Default::default()
        };
        let turn = TokenUsage {
            input: 10_000,
            output: 0,
            model_ref: None,
            by_model: vec![share],
        };
        budget.record_turn(Some("api"), &turn);
        budget.spent_usd()
    };
    assert!((spent(None) - 0.05).abs() < 1e-9);
    assert!((spent(Some(CacheTtl::OneHour)) - 0.08).abs() < 1e-9);
}

/// The fallback stands in for a model nobody can price, so it must not be
/// cheaper than what a 1h entry really charges.
#[test]
fn the_fallback_ceiling_uses_the_1h_write_rate() {
    let ceiling = |cache_ttl| {
        dearest_rates(&registry(cache_ttl))
            .unwrap()
            .cache_write_cost_per_1k
    };
    assert_eq!(ceiling(None), Some(0.005));
    assert_eq!(ceiling(Some(CacheTtl::OneHour)), Some(0.008));
}

/// An unpriced 1h entry is priced at the fallback, whose dearest entry may well
/// be a 5m one. Its writes still bill at twice the input rate it is guessed at.
#[test]
fn an_unpriced_1h_entry_is_not_guessed_below_a_priced_one() {
    let ceiling = |billing, cache_ttl| {
        let mut models = registry(None);
        let unpriced = ModelEntry {
            model: "claude-opus-5-6-guide".into(),
            billing: Some(billing),
            cache_ttl,
            ..Default::default()
        };
        models.insert("unpriced".into(), unpriced);
        dearest_rates(&models).unwrap().cache_write_cost_per_1k
    };
    let hour = Some(CacheTtl::OneHour);
    assert_eq!(ceiling(BillingMode::UsageBilled, None), Some(0.005));
    assert_eq!(ceiling(BillingMode::UsageBilled, hour), Some(0.008));
    // A subscription entry bills nobody, so its TTL raises no ceiling.
    assert_eq!(ceiling(BillingMode::Subscription, hour), Some(0.005));
}
