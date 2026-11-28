//! `hitl.reviewer` in `profile.yaml`, with a global default in `config.yaml`.

use serde::{Deserialize, Serialize};

pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_BREAKER_FAILURES: u32 = 3;

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum ReviewerMode {
    #[default]
    Off,
    Shadow,
    On,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReviewerConfig {
    #[serde(default)]
    pub mode: ReviewerMode,
    /// A `~/.mur/models.yaml` id. `None` = mode is effectively `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breaker_failures: Option<u32>,
}

impl ReviewerConfig {
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS))
    }

    pub fn breaker_failures(&self) -> u32 {
        self.breaker_failures.unwrap_or(DEFAULT_BREAKER_FAILURES)
    }

    /// The profile's block wins whole; otherwise the global default.
    pub fn resolve<'a>(profile: Option<&'a Self>, global: Option<&'a Self>) -> Option<&'a Self> {
        profile.or(global)
    }
}

/// The reviewer block in force: the profile's, else the global default.
pub fn resolved(
    profile: &crate::agent::HitlConfig,
    global: &crate::config::Config,
) -> Option<ReviewerConfig> {
    ReviewerConfig::resolve(profile.reviewer.as_ref(), global.hitl.reviewer.as_ref()).cloned()
}

pub const WHY_NO_MODEL: &str = "hitl.reviewer.model is not set; reviewer is off";
pub const WHY_ON_REFUSED: &str = "hitl.reviewer.mode=on needs a passing offline-eval record, which this build cannot verify; reviewer is off";

/// The mode that actually runs, plus why it differs from the configured one.
/// PR-1: `on` is always refused (spec §9; no eval record exists yet).
pub fn effective_mode(cfg: Option<&ReviewerConfig>) -> (ReviewerMode, Option<&'static str>) {
    let Some(cfg) = cfg else {
        return (ReviewerMode::Off, None);
    };
    match cfg.mode {
        ReviewerMode::Off => (ReviewerMode::Off, None),
        _ if cfg.model.is_none() => (ReviewerMode::Off, Some(WHY_NO_MODEL)),
        ReviewerMode::Shadow => (ReviewerMode::Shadow, None),
        ReviewerMode::On => (ReviewerMode::Off, Some(WHY_ON_REFUSED)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(mode: ReviewerMode, model: Option<&str>) -> ReviewerConfig {
        ReviewerConfig {
            mode,
            model: model.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn on_is_refused_in_pr1_and_no_model_means_off() {
        assert_eq!(effective_mode(None), (ReviewerMode::Off, None));
        assert_eq!(
            effective_mode(Some(&cfg(ReviewerMode::Shadow, None))),
            (ReviewerMode::Off, Some(WHY_NO_MODEL))
        );
        assert_eq!(
            effective_mode(Some(&cfg(ReviewerMode::Shadow, Some("m")))),
            (ReviewerMode::Shadow, None)
        );
        assert_eq!(
            effective_mode(Some(&cfg(ReviewerMode::On, Some("m")))),
            (ReviewerMode::Off, Some(WHY_ON_REFUSED))
        );
    }

    #[test]
    fn profile_block_wins_global_is_fallback_neither_is_none() {
        let mut profile = crate::agent::HitlConfig::default();
        let mut global = crate::config::Config::default();
        assert_eq!(resolved(&profile, &global), None);

        global.hitl.reviewer = Some(cfg(ReviewerMode::Shadow, Some("global-m")));
        assert_eq!(
            resolved(&profile, &global).unwrap().model.as_deref(),
            Some("global-m")
        );

        profile.reviewer = Some(cfg(ReviewerMode::Off, Some("profile-m")));
        let r = resolved(&profile, &global).unwrap();
        assert_eq!(r.model.as_deref(), Some("profile-m"));
        assert_eq!(r.mode, ReviewerMode::Off);
    }

    #[test]
    fn global_hitl_yaml_parses_and_absent_is_none() {
        let c: crate::config::Config =
            serde_yaml::from_str("hitl:\n  reviewer:\n    mode: shadow\n    model: m\n").unwrap();
        assert_eq!(c.hitl.reviewer.unwrap().mode, ReviewerMode::Shadow);
        let c: crate::config::Config = serde_yaml::from_str("{}").unwrap();
        assert!(c.hitl.reviewer.is_none());
    }

    #[test]
    fn yaml_round_trip_and_default_is_off() {
        let c: ReviewerConfig = serde_yaml::from_str("mode: shadow\nmodel: m1\n").unwrap();
        assert_eq!(c.mode, ReviewerMode::Shadow);
        assert_eq!(c.model.as_deref(), Some("m1"));
        let d: ReviewerConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(d.mode, ReviewerMode::Off);
        assert_eq!(
            d.timeout(),
            std::time::Duration::from_millis(DEFAULT_TIMEOUT_MS)
        );
        assert_eq!(d.breaker_failures(), DEFAULT_BREAKER_FAILURES);
    }
}
