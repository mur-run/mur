//! The worker's whole offload loop through production wiring. Lives under
//! `tools/` because it calls the registered executor directly.

use std::collections::HashMap;
use std::sync::Arc;

use mur_common::agent::{ToolPolicy, ToolRule};

use super::retrieve::RETRIEVE;
use crate::supervisor_runner::retrieve_reg::register;

/// The worker's whole loop through production wiring: the built hook
/// offloads, the tool registered from that hook gives the original back,
/// and its answer is not compressed again. A `compress.yaml` edit between
/// the two cannot separate them.
#[tokio::test]
async fn a_built_hook_and_its_registered_tool_round_trip() {
    use crate::hooks::{HookCtx, ToolCall, ToolResult};
    use mur_common::agent::AgentProfile;
    let mur = tempfile::tempdir().unwrap();
    let agent = mur.path().join("agents").join("alice");
    std::fs::create_dir_all(&agent).unwrap();
    let mut profile = AgentProfile::default_for_tests();
    profile.entitlements.tools = vec![ToolRule {
        pattern: "bash".into(),
        policy: ToolPolicy::Deny,
        risk: None,
        bypass_builtin_tier_floor: Default::default(),
    }];
    let live = Arc::new(profile.clone());
    let chain = crate::hooks::builder::build_chain(
        &profile,
        &agent,
        mur.path(),
        Arc::new(move || live.clone()),
    );
    std::fs::write(
        mur.path().join("compress.yaml"),
        "enabled: false
auto:
  enabled: false
",
    )
    .unwrap();
    let mut m = HashMap::new();
    register(&mut m, &profile.entitlements.tools, chain.retrieve_store());

    let body: String = (0..4_000)
        .map(|i| format!("result {i}: the quick brown fox jumps over the lazy dog\n"))
        .collect();
    let ctx = HookCtx::for_test_with_home(agent.clone(), 0);
    let cancel = tokio_util::sync::CancellationToken::new();
    let call = |name: &str| ToolCall {
        tool_name: name.into(),
        mcp_server: None,
        call_id: "c1".into(),
        input: serde_json::Value::Null,
    };
    let ok = |output| ToolResult {
        call_id: "c1".into(),
        ok: true,
        output,
        duration_ms: 0,
    };
    let offloaded = chain
        .post_tool_use(
            &ctx,
            &call("mcp__research__search"),
            &ok(serde_json::json!({ "content": body })),
            &cancel,
        )
        .await
        .replace_output
        .expect("offloaded");
    let text = offloaded["content"].as_str().expect("inline note");
    let hash = text
        .split("hash=\"")
        .nth(1)
        .and_then(|t| t.split('"').next())
        .expect("hash in note");
    let got = m[RETRIEVE]
        .execute(serde_json::json!({ "hash": hash }))
        .await
        .unwrap_or_else(|_| panic!("retrieve failed"));
    let got: serde_json::Value = serde_json::from_str(&got.text).unwrap();
    assert_eq!(got["original_content"], body);
    assert!(
        chain
            .post_tool_use(&ctx, &call(RETRIEVE), &ok(got), &cancel)
            .await
            .replace_output
            .is_none()
    );
}
