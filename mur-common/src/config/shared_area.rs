//! Agent Shared Area retention (`shared:`): how long a run directory under
//! `<mur_home>/shared/<agent>/` lives, and how often the daemon sweeps.

use std::time::Duration;

use super::*;

/// Default `shared.retention`: a run directory whose newest file is older than
/// this is deleted by the sweep.
pub const SHARED_DEFAULT_RETENTION: &str = "7d";
/// Default `shared.sweep_interval`: how often the daemon runs the sweep.
pub const SHARED_DEFAULT_SWEEP_INTERVAL: &str = "1h";
/// Floor for `shared.sweep_interval`. A zero or tiny value would turn the
/// daemon's sweep into a busy loop over the whole shared tree.
pub const SHARED_MIN_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// `shared:` in `config.yaml`. Durations use the `mur limits` syntax
/// (`30m`, `12h`, `7d`, `1h30m`, or bare seconds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedConfig {
    #[serde(default = "shared_default_retention")]
    pub retention: String,
    #[serde(default = "shared_default_sweep_interval")]
    pub sweep_interval: String,
}

fn shared_default_retention() -> String {
    SHARED_DEFAULT_RETENTION.to_string()
}

fn shared_default_sweep_interval() -> String {
    SHARED_DEFAULT_SWEEP_INTERVAL.to_string()
}

impl Default for SharedConfig {
    fn default() -> Self {
        Self {
            retention: shared_default_retention(),
            sweep_interval: shared_default_sweep_interval(),
        }
    }
}

impl SharedConfig {
    /// The retention window. An unparsable or zero value falls back to the
    /// default and is logged: deleting everything immediately because of a
    /// typo is the worse failure.
    pub fn retention(&self) -> Duration {
        parse_or_default(
            "shared.retention",
            &self.retention,
            SHARED_DEFAULT_RETENTION,
            Duration::ZERO,
        )
    }

    /// The sweep period, never below [`SHARED_MIN_SWEEP_INTERVAL`].
    pub fn sweep_interval(&self) -> Duration {
        parse_or_default(
            "shared.sweep_interval",
            &self.sweep_interval,
            SHARED_DEFAULT_SWEEP_INTERVAL,
            SHARED_MIN_SWEEP_INTERVAL,
        )
    }
}

/// `value` parsed, or `default` when it does not parse; either way at least
/// `floor` (`ZERO` floor additionally rejects `0`, see below).
fn parse_or_default(key: &str, value: &str, default: &str, floor: Duration) -> Duration {
    let parsed = crate::limits::parse_duration(value);
    let fallback = || {
        tracing::warn!(
            key,
            value,
            default,
            "invalid duration in config; using the default"
        );
        crate::limits::parse_duration(default).expect("built-in default parses")
    };
    match parsed {
        // A zero floor means "must be positive": zero is rejected, not clamped.
        Some(d) if floor.is_zero() && d.is_zero() => fallback(),
        Some(d) => d.max(floor),
        None => fallback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_without_shared_block_uses_defaults() {
        let c: Config = serde_yaml::from_str("llm: {}\n").unwrap();
        assert_eq!(c.shared, SharedConfig::default());
        assert_eq!(c.shared.retention(), Duration::from_secs(7 * 86_400));
        assert_eq!(c.shared.sweep_interval(), Duration::from_secs(3600));
    }

    #[test]
    fn partial_block_keeps_the_other_default() {
        let p: SharedConfig = serde_yaml::from_str("retention: 12h\n").unwrap();
        assert_eq!(p.retention(), Duration::from_secs(12 * 3600));
        assert_eq!(p.sweep_interval, SHARED_DEFAULT_SWEEP_INTERVAL);
    }

    #[test]
    fn a_bad_retention_falls_back_instead_of_deleting_everything() {
        for bad in ["soon", "", "0", "0s"] {
            let c = SharedConfig {
                retention: bad.into(),
                ..Default::default()
            };
            assert_eq!(c.retention(), Duration::from_secs(7 * 86_400), "{bad:?}");
        }
    }

    #[test]
    fn sweep_interval_has_a_floor() {
        let c = SharedConfig {
            sweep_interval: "1s".into(),
            ..Default::default()
        };
        assert_eq!(c.sweep_interval(), SHARED_MIN_SWEEP_INTERVAL);
        let c = SharedConfig {
            sweep_interval: "nope".into(),
            ..Default::default()
        };
        assert_eq!(c.sweep_interval(), Duration::from_secs(3600));
    }
}
