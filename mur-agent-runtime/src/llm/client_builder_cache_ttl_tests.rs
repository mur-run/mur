//! A registry entry's `cache_ttl`, followed to the JSON on the wire.

use super::*;
use crate::llm::max_tokens::wire_tests::{WIRE_TEST_DEADLINE, capture_body};
use crate::llm::{LlmRequest, RichMessage, ToolDef};
use mur_common::agent::AgentProfile;
use mur_common::model::CacheTtl;
use mur_common::secret::{ENV_KEYCHAIN_DISABLED, SecretRef};
use mur_common::test_env::EnvGuard;
use serde_json::json;
use tokio::net::TcpListener;

const KEY_VAR: &str = "MUR_TEST_CACHE_TTL_KEY";
const FAKE_KEY: &str = "sk-ant-api03-TEST-NOT-A-REAL-KEY";

/// Every way an entry becomes an Anthropic client.
#[derive(Debug, Clone, Copy)]
enum Route {
    Claude,
    AnthropicSecret,
    AnthropicAgentCredentials,
}

fn entry(route: Route, origin: &str, cache_ttl: Option<CacheTtl>) -> ModelEntry {
    let (provider, base_url, secret) = match route {
        Route::Claude => ("claude", Some(format!("{origin}/v1")), None),
        Route::AnthropicSecret => (
            "anthropic",
            Some(origin.to_string()),
            Some(SecretRef::Env(KEY_VAR.into())),
        ),
        // Dials `ANTHROPIC_BASE_URL`, whatever the entry says.
        Route::AnthropicAgentCredentials => ("anthropic", None, None),
    };
    ModelEntry {
        provider: provider.into(),
        model: "claude-opus-5-6".into(),
        base_url,
        secret,
        cache_ttl,
        ..Default::default()
    }
}

/// The `cache_control` values of the tools, system and message breakpoints of
/// one request sent through the real builder.
async fn sent_markers(route: Route, cache_ttl: Option<CacheTtl>) -> [serde_json::Value; 3] {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let _env = EnvGuard::set([
        (KEY_VAR, FAKE_KEY),
        ("ANTHROPIC_API_KEY", FAKE_KEY),
        ("ANTHROPIC_BASE_URL", origin.as_str()),
        (ENV_KEYCHAIN_DISABLED, "1"),
    ]);
    let profile = Profile {
        inner: AgentProfile::default_for_tests(),
        agent_home: std::path::PathBuf::from("/tmp/does-not-need-to-exist"),
        digest: String::new(),
        raw_yaml: String::new(),
        system_prompt: None,
    };
    let client = build_client_from_entry(
        &entry(route, &origin, cache_ttl),
        &profile,
        Path::new("/tmp"),
    )
    .expect("the entry builds");
    let text = |role: &str, content: &str| RichMessage::Text {
        role: role.into(),
        content: content.into(),
    };
    let server = tokio::spawn(capture_body(listener));
    // The server answers 400 on purpose, so the result is not asserted.
    let _ = tokio::time::timeout(
        WIRE_TEST_DEADLINE,
        client.generate(LlmRequest {
            messages: vec![text("system", "be brief"), text("user", "hi")],
            tools: vec![ToolDef {
                name: "bash".into(),
                description: "bash tool".into(),
                input_schema: json!({"type": "object"}),
            }],
            ..Default::default()
        }),
    )
    .await;
    let body = tokio::time::timeout(WIRE_TEST_DEADLINE, server)
        .await
        .expect("the server saw a request")
        .unwrap();
    [
        &body["tools"][0],
        &body["system"][0],
        &body["messages"][0]["content"][0],
    ]
    .map(|block| block["cache_control"].clone())
}

/// Multi-thread because the agent-credentials path blocks in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_entrys_cache_ttl_reaches_the_wire_on_every_route() {
    let five = json!({"type": "ephemeral"});
    let hour = json!({"type": "ephemeral", "ttl": "1h"});
    for route in [
        Route::Claude,
        Route::AnthropicSecret,
        Route::AnthropicAgentCredentials,
    ] {
        for (ttl, want) in [
            (None, &five),
            (Some(CacheTtl::FiveMinutes), &five),
            (Some(CacheTtl::OneHour), &hour),
        ] {
            let sent = sent_markers(route, ttl).await;
            assert!(
                sent.iter().all(|marker| marker == want),
                "{route:?} {ttl:?}: {sent:?}"
            );
        }
    }
}
