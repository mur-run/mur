//! Registration of the built-in `mur_retrieve`, tied to the compress hook.
//!
//! One rule, decided in one place so the hook and the registry cannot
//! disagree: the tool exists iff the hook is active AND policy does not deny
//! it. The hook asks [`retrieve_available`] the same question and refuses to
//! emit a hash when the answer is no — a hash with no way to redeem it is
//! worse than an uncompressed output.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mur_common::agent::{AgentProfile, ToolPolicy, ToolRule, resolve_tool_policy};
use mur_compress::CompressConfig;

use crate::tools::ToolExecutor;
use crate::tools::retrieve::{RETRIEVE, RetrieveTool};

/// The agent's store and per-agent config when the compress hook is active
/// (`compress.yaml` `auto.enabled` + `auto.agent_runtime`, valid agent home).
pub(crate) fn compress_store(
    agent_home: &Path,
    mur_home: &Path,
) -> Option<(PathBuf, CompressConfig)> {
    let cfg = CompressConfig::load(mur_home);
    if !(cfg.auto.enabled && cfg.auto.agent_runtime) {
        return None;
    }
    let dir = mur_compress::store_path::store_dir_for_home(agent_home)?;
    Some((dir, cfg.for_agent_store()))
}

/// True when policy lets this agent have the native `mur_retrieve`.
pub(crate) fn retrieve_allowed(rules: &[ToolRule]) -> bool {
    resolve_tool_policy(rules, RETRIEVE) != ToolPolicy::Deny
}

/// What the hook needs to know: will a hash it emits be redeemable?
pub fn retrieve_available(profile: &AgentProfile) -> bool {
    retrieve_allowed(&profile.entitlements.tools)
}

/// Insert `mur_retrieve` into `tool_map` when the hook is active and policy
/// allows it. Never overrides an existing entry of the same name.
pub(crate) fn register(
    tool_map: &mut HashMap<String, Arc<dyn ToolExecutor>>,
    rules: &[ToolRule],
    agent_home: &Path,
    mur_home: &Path,
) {
    if !retrieve_allowed(rules) || tool_map.contains_key(RETRIEVE) {
        return;
    }
    if let Some((dir, cfg)) = compress_store(agent_home, mur_home) {
        tool_map.insert(RETRIEVE.to_string(), Arc::new(RetrieveTool { dir, cfg }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn homes() -> (tempfile::TempDir, PathBuf) {
        let mur = tempfile::tempdir().unwrap();
        let agent = mur.path().join("agents").join("alice");
        std::fs::create_dir_all(&agent).unwrap();
        (mur, agent)
    }

    #[test]
    fn registered_by_default() {
        let (mur, agent) = homes();
        let mut m = HashMap::new();
        register(&mut m, &[], &agent, mur.path());
        assert!(m.contains_key(RETRIEVE));
    }

    #[test]
    fn not_registered_when_denied() {
        let (mur, agent) = homes();
        let rules = vec![ToolRule {
            pattern: RETRIEVE.into(),
            policy: ToolPolicy::Deny,
            risk: None,
            bypass_builtin_tier_floor: Default::default(),
        }];
        let mut m = HashMap::new();
        register(&mut m, &rules, &agent, mur.path());
        assert!(!m.contains_key(RETRIEVE));
        assert!(!retrieve_allowed(&rules));
    }

    #[test]
    fn not_registered_when_hook_off() {
        let (mur, agent) = homes();
        std::fs::write(
            mur.path().join("compress.yaml"),
            "auto:\n  agent_runtime: false\n",
        )
        .unwrap();
        let mut m = HashMap::new();
        register(&mut m, &[], &agent, mur.path());
        assert!(m.is_empty());
    }
}
