use super::*;
use crate::hooks::{Decision, Hook, HookCtx, ToolCall, b0::B0SafetyHook};
use mur_common::agent::{EgressAuthorization, McpServerNetwork};
use mur_common::permissions::{GrantDecision, GrantSource, ScopeKey};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const FETCH: &str = "mcp__research-gateway__fetch";

/// An install dir holding executable stand-ins for `names`.
fn install(names: &[&str]) -> (TempDir, std::path::PathBuf) {
    let dir = TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for n in names {
        let p = root.join(n);
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    (dir, root)
}

fn entry(name: &str, command: &str) -> McpServerEntry {
    McpServerEntry {
        name: name.into(),
        command: command.into(),
        network: Some(McpServerNetwork {
            mode: McpNetMode::BroadAudited,
            deny_hosts: vec!["blocked.example".into()],
            authorization: Some(EgressAuthorization {
                authorized_by: "op".into(),
                authorized_at_ms: 1,
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn only_an_authorized_first_party_gateway_is_consented() {
    let (_d, dir) = install(&[GATEWAY_BINARY, "mur-mcp-server"]);
    let good = entry("research-gateway", GATEWAY_BINARY);
    assert_eq!(
        consented_egress(std::slice::from_ref(&good), Some(&dir)).len(),
        1
    );
    assert!(consented_egress(std::slice::from_ref(&good), None).is_empty());

    let mut unauthorized = good.clone();
    unauthorized.network.as_mut().unwrap().authorization = None;
    let mut restricted = good.clone();
    restricted.network.as_mut().unwrap().mode = McpNetMode::Restricted;
    let mut no_policy = good.clone();
    no_policy.network = None;
    // The name alone buys nothing: the binary has to be the gateway.
    let other_mur = entry("research-gateway", "mur-mcp-server");
    let (_e, elsewhere) = install(&[GATEWAY_BINARY]);
    let foreign = entry(
        "research-gateway",
        elsewhere.join(GATEWAY_BINARY).to_str().unwrap(),
    );
    for e in [unauthorized, restricted, no_policy, other_mur, foreign] {
        assert!(
            consented_egress(std::slice::from_ref(&e), Some(&dir)).is_empty(),
            "{e:?}"
        );
    }
}

#[test]
fn a_shared_wire_name_is_not_consented() {
    let (_d, dir) = install(&[GATEWAY_BINARY]);
    let servers = [entry("a b", GATEWAY_BINARY), entry("a.b", "/bin/sh")];
    assert!(consented_egress(&servers, Some(&dir)).is_empty());
}

async fn decide(ctx: &HookCtx, tool: &str, url: &str) -> Decision {
    B0SafetyHook::new()
        .pre_tool_use(
            ctx,
            &ToolCall::test(tool, serde_json::json!({ "url": url })),
            &CancellationToken::new(),
        )
        .await
        .unwrap()
}

fn consented_ctx(home: &Path) -> HookCtx {
    let (_d, dir) = install(&[GATEWAY_BINARY]);
    let mut ctx = HookCtx::for_test_with_home(home.to_path_buf(), 1);
    ctx.consented_egress =
        consented_egress(&[entry("research-gateway", GATEWAY_BINARY)], Some(&dir));
    ctx
}

#[tokio::test]
async fn rule_2_lets_only_the_consented_fetch_through() {
    let home = TempDir::new().unwrap();
    let page = "https://brave.com/search/api/";
    let ctx = consented_ctx(home.path());
    assert!(matches!(decide(&ctx, FETCH, page).await, Decision::Allow));

    let plain = HookCtx::for_test_with_home(home.path().to_path_buf(), 1);
    for (ctx, tool, url) in [
        (&plain, FETCH, page),
        (&ctx, "mcp__other__fetch", page),
        (&ctx, "mcp__research-gateway__browser_navigate", page),
        (&ctx, FETCH, "https://blocked.example/"),
        (&ctx, FETCH, "not a url"),
    ] {
        let d = decide(ctx, tool, url).await;
        assert!(matches!(d, Decision::AskUser { .. }), "{tool} {url}: {d:?}");
    }
}

#[tokio::test]
async fn a_stored_deny_and_mode_off_beat_the_consent() {
    let home = TempDir::new().unwrap();
    let mut ctx = consented_ctx(home.path());
    let hook = B0SafetyHook::new();
    hook.ensure_store(home.path()).unwrap();
    let scope = ScopeKey {
        agent_id: ctx.agent_uuid.clone(),
        tool_name: "network_outbound::brave.com".into(),
        input_schema_hash: String::new(),
    };
    let grant = mur_common::permissions::Grant {
        scope_key: scope,
        decision: GrantDecision::Deny,
        granted_at: chrono::Utc::now(),
        expires_at: None,
        last_used_at: None,
        source: GrantSource::Ui,
        source_audit_id: None,
    };
    hook.grant_store
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .1
        .insert(grant)
        .unwrap();
    let call = ToolCall::test(FETCH, serde_json::json!({"url": "https://brave.com/"}));
    let cancel = CancellationToken::new();
    let d = hook.pre_tool_use(&ctx, &call, &cancel).await.unwrap();
    assert!(matches!(d, Decision::Deny { .. }), "{d:?}");

    ctx.entitlements.network.outbound.mode = mur_common::agent::NetworkOutboundMode::Off;
    let d = decide(&ctx, FETCH, "https://example.org/").await;
    assert!(matches!(d, Decision::Deny { .. }), "{d:?}");
}

/// A store that cannot be read may hold a Deny, so the consent must not apply.
#[tokio::test]
async fn an_unreadable_grant_store_asks_despite_the_consent() {
    let page = "https://brave.com/";

    let corrupt = TempDir::new().unwrap();
    let dir = corrupt.path().join("permissions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("grants.yaml"), "grants: [not, a, grant\n").unwrap();
    let d = decide(&consented_ctx(corrupt.path()), FETCH, page).await;
    assert!(matches!(d, Decision::AskUser { .. }), "{d:?}");

    // Present but not readable as a file.
    let unreadable = TempDir::new().unwrap();
    std::fs::create_dir_all(unreadable.path().join("permissions/grants.yaml")).unwrap();
    let d = decide(&consented_ctx(unreadable.path()), FETCH, page).await;
    assert!(matches!(d, Decision::AskUser { .. }), "{d:?}");
}
