use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::auto::AutoCfg;

/// Deep-merge `overlay` onto `base` (user values win; missing keys keep base).
fn merge_yaml(base: &mut serde_yaml::Value, overlay: serde_yaml::Value) {
    use serde_yaml::Value;
    match (base, overlay) {
        (Value::Mapping(b), Value::Mapping(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(bv) => merge_yaml(bv, v),
                    None => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompressConfig {
    pub enabled: bool,
    pub tokenizer: String,
    pub target_ratio: f32,
    pub bloat_threshold: f32,
    pub protect_head_lines: usize,
    pub protect_tail_lines: usize,
    pub retrieve_top_k: usize,
    pub retrieve_score_threshold: f32,
    pub detect: DetectCfg,
    pub store: StoreCfg,
    pub stats: StatsCfg,
    #[serde(default)]
    pub auto: AutoCfg,
    #[serde(default)]
    pub json: JsonCfg,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectCfg {
    pub search_min_ratio: f32,
    pub log_min_ratio: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreCfg {
    pub dir: Option<String>,
    pub ttl_days: u64,
    pub max_entries: usize,
    pub max_bytes: u64,
    pub compress_at_rest: bool,
    /// Entry cap for each per-agent store (`agents/<name>/compress`). Smaller
    /// than `max_entries` because there is one such store per agent.
    #[serde(default = "default_agent_max_entries")]
    pub agent_max_entries: usize,
    /// Byte cap for each per-agent store; see `agent_max_entries`.
    #[serde(default = "default_agent_max_bytes")]
    pub agent_max_bytes: u64,
}

fn default_agent_max_entries() -> usize {
    500
}

fn default_agent_max_bytes() -> u64 {
    64 * 1024 * 1024
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsCfg {
    pub cost_per_mtok_usd: f64,
}

/// `json:` section — knobs for the JSON deep-collapse compressor.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct JsonCfg {
    /// String leaves whose token count is at/above this get elided
    /// (head kept, remainder offloaded).
    pub max_string_tokens: usize,
}

impl Default for JsonCfg {
    fn default() -> Self {
        Self {
            max_string_tokens: 200,
        }
    }
}

impl Default for CompressConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            tokenizer: "cl100k_base".into(),
            target_ratio: 0.30,
            bloat_threshold: 0.20,
            protect_head_lines: 20,
            protect_tail_lines: 10,
            retrieve_top_k: 20,
            retrieve_score_threshold: 0.30,
            detect: DetectCfg::default(),
            store: StoreCfg::default(),
            stats: StatsCfg::default(),
            auto: AutoCfg::default(),
            json: JsonCfg::default(),
        }
    }
}

impl Default for DetectCfg {
    fn default() -> Self {
        Self {
            search_min_ratio: 0.6,
            log_min_ratio: 0.5,
        }
    }
}

impl Default for StoreCfg {
    fn default() -> Self {
        Self {
            dir: None,
            ttl_days: 7,
            max_entries: 2000,
            max_bytes: 536_870_912,
            compress_at_rest: true,
            agent_max_entries: default_agent_max_entries(),
            agent_max_bytes: default_agent_max_bytes(),
        }
    }
}

impl Default for StatsCfg {
    fn default() -> Self {
        Self {
            cost_per_mtok_usd: 3.0,
        }
    }
}

impl CompressConfig {
    /// Load config from a directory, falling back to defaults if no file is found.
    ///
    /// A partial `compress.yaml` is merged *onto* the defaults: any field the
    /// user omits keeps its default value, rather than silently reverting the
    /// whole config. Only a syntactically malformed file or a field with an
    /// invalid value falls back to full defaults (with a stderr warning).
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("compress.yaml");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        let overlay: serde_yaml::Value = match serde_yaml::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[mur-compress] ignoring malformed {}: {e}", path.display());
                return Self::default();
            }
        };
        let mut merged =
            serde_yaml::to_value(Self::default()).expect("CompressConfig is serializable");
        merge_yaml(&mut merged, overlay);
        match serde_yaml::from_value(merged) {
            Ok(c) => c,
            Err(e) => {
                eprintln!(
                    "[mur-compress] {} has invalid values, using defaults: {e}",
                    path.display()
                );
                Self::default()
            }
        }
    }

    /// This config with the per-agent store caps in place of the shared ones,
    /// for an engine rooted at an agent's store.
    pub fn for_agent_store(mut self) -> Self {
        self.store.max_entries = self.store.agent_max_entries;
        self.store.max_bytes = self.store.agent_max_bytes;
        self
    }

    /// TTL in seconds derived from `store.ttl_days`.
    pub fn ttl_secs(&self) -> u64 {
        self.store.ttl_days * 86_400
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let c = CompressConfig::default();
        assert_eq!(c.store.ttl_days, 7);
        assert_eq!(c.ttl_secs(), 7 * 86_400);
        assert_eq!(c.retrieve_top_k, 20);
        assert!(c.store.compress_at_rest);
    }

    #[test]
    fn agent_store_uses_its_own_caps() {
        let c = CompressConfig::default();
        let a = c.clone().for_agent_store();
        assert_eq!(a.store.max_entries, c.store.agent_max_entries);
        assert_eq!(a.store.max_bytes, c.store.agent_max_bytes);
        assert!(a.store.max_bytes < c.store.max_bytes);
    }

    #[test]
    fn missing_config_file_yields_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let c = CompressConfig::load(dir.path());
        assert_eq!(c.protect_head_lines, 20);
    }

    #[test]
    fn partial_config_merges_onto_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("compress.yaml"),
            "target_ratio: 0.5\nstore:\n  ttl_days: 30\n",
        )
        .unwrap();
        let c = CompressConfig::load(dir.path());
        // Overridden fields take the user value...
        assert_eq!(c.target_ratio, 0.5);
        assert_eq!(c.store.ttl_days, 30);
        // ...while omitted fields keep their defaults instead of reverting.
        assert_eq!(c.protect_head_lines, 20);
        assert_eq!(c.store.max_entries, 2000);
        assert!(c.enabled);
    }

    #[test]
    fn malformed_config_falls_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("compress.yaml"), "this: [is: not: valid").unwrap();
        let c = CompressConfig::load(dir.path());
        assert_eq!(c.protect_head_lines, 20);
    }

    #[test]
    fn new_sections_default() {
        let cfg = CompressConfig::default();
        assert_eq!(cfg.json.max_string_tokens, 200);
    }

    #[test]
    fn yaml_without_new_sections_still_loads() {
        // Simulates an existing user compress.yaml predating these fields.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("compress.yaml"), "enabled: true\n").unwrap();
        let cfg = CompressConfig::load(dir.path());
        assert_eq!(cfg.json.max_string_tokens, 200);
    }
}
