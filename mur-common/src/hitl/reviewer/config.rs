//! `hitl.reviewer` in `profile.yaml`, with a global default in `config.yaml`.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::ResolvedModel;
use super::eval_record::{self, RecordCheck};
use crate::model::ModelRegistry;

pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_BREAKER_FAILURES: u32 = 3;
/// Provisional: the live runs only touched small files, so no measured size
/// backs it. Revisit with `shadow-report baseline` p99 from real use.
pub const DEFAULT_CHECKPOINT_CAP_BYTES: u64 = 64 * 1024 * 1024;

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
    /// Largest checkpoint a release may take; a call over it goes to the human.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_cap_bytes: Option<u64>,
}

impl ReviewerConfig {
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS))
    }

    pub fn breaker_failures(&self) -> u32 {
        self.breaker_failures.unwrap_or(DEFAULT_BREAKER_FAILURES)
    }

    pub fn checkpoint_cap_bytes(&self) -> u64 {
        self.checkpoint_cap_bytes
            .unwrap_or(DEFAULT_CHECKPOINT_CAP_BYTES)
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
pub const WHY_NO_TRACKS: &str =
    "hitl.reviewer.mode=on needs turn tracks, which MUR_TURN_TRACK turns off; reviewer is off";

/// The mode that actually runs, plus why it differs from the configured one.
/// `on` runs only when `home` holds a passing eval record for `resolved`, what
/// `cfg.model` means now, and turn tracks are on.
pub fn effective_mode(
    cfg: Option<&ReviewerConfig>,
    home: &Path,
    resolved: anyhow::Result<ResolvedModel>,
) -> (ReviewerMode, Option<String>) {
    let off = |why: String| (ReviewerMode::Off, Some(why));
    let Some(cfg) = cfg else {
        return (ReviewerMode::Off, None);
    };
    match cfg.mode {
        ReviewerMode::Off => (ReviewerMode::Off, None),
        _ if cfg.model.is_none() => off(WHY_NO_MODEL.into()),
        ReviewerMode::Shadow => (ReviewerMode::Shadow, None),
        ReviewerMode::On if !crate::track_env::turn_tracks_enabled() => off(WHY_NO_TRACKS.into()),
        ReviewerMode::On => match resolved {
            Err(e) => off(format!("hitl.reviewer.mode=on: {e:#}; reviewer is off")),
            Ok(m) => match eval_record::check(home, &m) {
                RecordCheck::Pass => (ReviewerMode::On, None),
                bad => off(format!(
                    "hitl.reviewer.mode=on: {bad} (model `{}`); reviewer is off",
                    m.id
                )),
            },
        },
    }
}

/// [`effective_mode`] with the model resolved from `<home>/models.yaml`. The
/// CLI and the runtime both call this, so they cannot disagree.
pub fn mode_in_force(cfg: Option<&ReviewerConfig>, home: &Path) -> (ReviewerMode, Option<String>) {
    // The TUI asks before every gate: do not read the registry to say "off".
    if cfg.is_none_or(|c| c.mode == ReviewerMode::Off) {
        return (ReviewerMode::Off, None);
    }
    let model = cfg.and_then(|c| c.model.as_deref()).unwrap_or_default();
    let resolved = ModelRegistry::load_from(&home.join("models.yaml"))
        .and_then(|reg| super::resolve(&reg, model));
    effective_mode(cfg, home, resolved)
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
    fn without_a_record_only_shadow_runs() {
        let home = tempfile::tempdir().unwrap();
        let mode = |c: Option<&ReviewerConfig>| mode_in_force(c, home.path());
        assert_eq!(mode(None), (ReviewerMode::Off, None));
        assert_eq!(
            mode(Some(&cfg(ReviewerMode::Shadow, None))),
            (ReviewerMode::Off, Some(WHY_NO_MODEL.into()))
        );
        assert_eq!(
            mode(Some(&cfg(ReviewerMode::Shadow, Some("m")))),
            (ReviewerMode::Shadow, None)
        );
        let (on, why) = mode(Some(&cfg(ReviewerMode::On, Some("m"))));
        assert_eq!(on, ReviewerMode::Off);
        assert!(why.unwrap().contains("`m` is not in models.yaml"));
    }

    #[test]
    fn an_unset_checkpoint_cap_uses_the_default_and_a_set_one_wins() {
        let mut c = cfg(ReviewerMode::On, Some("m"));
        assert_eq!(c.checkpoint_cap_bytes(), DEFAULT_CHECKPOINT_CAP_BYTES);
        c.checkpoint_cap_bytes = Some(0);
        assert_eq!(c.checkpoint_cap_bytes(), 0);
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
