use super::*;
use mur_common::agent::AgentProfile;
use mur_compress::store_path::{AGENT_HEADER, RETRIEVABLE_HEADER, RETRIEVABLE_NO, RETRIEVABLE_YES};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn entry(base_url: Option<&str>) -> ModelEntry {
    ModelEntry {
        provider: "claude".into(),
        model: "claude-opus-5".into(),
        base_url: base_url.map(Into::into),
        ..Default::default()
    }
}

/// The gateway files this agent's offloads under its name.
#[test]
fn loopback_requests_name_the_agent() {
    let h = agent_attribution_headers(&entry(Some("http://127.0.0.1:8088/v1")), "bob", || true);
    assert_eq!(h.get(AGENT_HEADER).unwrap(), "bob");
}

/// A remote provider never learns the agent's name, and the retrieval
/// routes are not even worked out for it.
#[test]
fn remote_or_unset_endpoints_get_no_header() {
    for url in [Some("https://api.anthropic.com"), None] {
        let h = agent_attribution_headers(&entry(url), "bob", || panic!("asked for {url:?}"));
        assert!(h.is_empty(), "{url:?}");
    }
}

#[test]
fn an_invalid_name_is_not_sent() {
    let e = entry(Some("http://127.0.0.1:8088/v1"));
    let h = agent_attribution_headers(&e, "../x", || true);
    assert!(h.get(AGENT_HEADER).is_none());
}

/// A stand-in gateway: answers one request with an empty Anthropic message
/// and hands back the request head it received.
async fn gateway() -> (String, tokio::sync::oneshot::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let Ok((mut s, _)) = listener.accept().await else {
            return;
        };
        // Read until the end of the head, however the bytes arrive.
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            match s.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let head = String::from_utf8_lossy(&buf).to_ascii_lowercase();
        let body = br#"{"content":[],"stop_reason":"end_turn","usage":{"input_tokens":0,"output_tokens":0}}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = s.write_all(reply.as_bytes()).await;
        let _ = s.write_all(body).await;
        let _ = s.flush().await;
        let _ = s.shutdown().await;
        let _ = tx.send(head);
    });
    (format!("http://{addr}/v1"), rx)
}

fn mcp_server(name: &str, command: &str) -> mur_common::agent::McpServerEntry {
    serde_yaml_ng::from_str(&format!("name: {name}\ncommand: {command}\n")).unwrap()
}

/// What the gateway hears from `profile`'s real client, for one request
/// carrying `turn` as the runner's per-turn answer.
async fn header_sent(profile: AgentProfile, turn: Option<bool>) -> (String, Option<String>) {
    let (base, seen) = gateway().await;
    let profile = Profile {
        inner: profile,
        agent_home: std::path::PathBuf::from("/tmp/does-not-need-to-exist"),
        digest: String::new(),
        raw_yaml: String::new(),
        system_prompt: None,
    };
    let client = build_bare_client(&entry(Some(&base)), &profile, std::path::Path::new("/tmp"))
        .expect("loopback claude entry builds");
    let _ = client
        .generate(crate::llm::LlmRequest {
            messages: vec![crate::llm::RichMessage::Text {
                role: "user".into(),
                content: "hi".into(),
            }],
            retrievable: turn,
            ..Default::default()
        })
        .await;
    let head = tokio::time::timeout(std::time::Duration::from_secs(5), seen)
        .await
        .expect("the gateway was called")
        .unwrap();
    let value = |name: &str| {
        let mut v = head
            .lines()
            .filter_map(|l| l.strip_prefix(&format!("{name}: ")))
            .map(|v| v.trim().to_owned());
        let first = v.next();
        assert!(v.next().is_none(), "{name} sent twice:\n{head}");
        first
    };
    (
        value(AGENT_HEADER).unwrap_or_default(),
        value(RETRIEVABLE_HEADER),
    )
}

/// #2951 regression, end to end from the profile: an agent shaped like
/// `dataml` — a third-party MCP server, `bash` allowed, no `mur-mcp-server`
/// — tells the gateway `0`, so its tool output is never swapped for a hash.
/// Its bash route depends on the turn's cwd, which the client cannot know,
/// so the client's own default must not count it.
#[tokio::test]
async fn a_dataml_shaped_agent_tells_the_gateway_it_cannot_retrieve() {
    let mut p = AgentProfile::default_for_tests();
    p.name = "dataml".into();
    p.mcp_servers = vec![mcp_server("clickhouse", "/opt/mcp/clickhouse-smart-mcp")];
    p.entitlements.tools = vec![
        serde_yaml_ng::from_str("pattern: bash\npolicy: allow\n").unwrap(),
        serde_yaml_ng::from_str("pattern: \"mcp__clickhouse__*\"\npolicy: allow\n").unwrap(),
    ];
    assert_ne!(
        mur_common::agent::resolve_tool_policy_opt(&p.entitlements.tools, "bash"),
        Some(mur_common::agent::ToolPolicy::Deny),
        "the fixture must keep bash open, like dataml"
    );
    let (agent, flag) = header_sent(p, None).await;
    assert_eq!(agent, "dataml");
    assert_eq!(flag.as_deref(), Some(RETRIEVABLE_NO));
}

/// The positive control: the same agent with MUR's MCP server can retrieve
/// from anywhere, so its client says `1`.
#[tokio::test]
async fn an_agent_with_mur_mcp_server_tells_the_gateway_it_can() {
    let mut p = AgentProfile::default_for_tests();
    p.name = "dataml".into();
    p.mcp_servers = vec![
        mcp_server("clickhouse", "/opt/mcp/clickhouse-smart-mcp"),
        mcp_server("mur-tools", mur_common::exec::MCP_SERVER_BIN),
    ];
    let (agent, flag) = header_sent(p, None).await;
    assert_eq!(agent, "dataml");
    assert_eq!(flag.as_deref(), Some(RETRIEVABLE_YES));
}

/// The runner's per-turn answer replaces the client default on the wire —
/// one value, never both.
#[tokio::test]
async fn the_turns_answer_overrides_the_client_default() {
    for (turn, want) in [(Some(true), RETRIEVABLE_YES), (Some(false), RETRIEVABLE_NO)] {
        let mut p = AgentProfile::default_for_tests();
        p.name = "dataml".into();
        p.mcp_servers = vec![mcp_server("mur-tools", mur_common::exec::MCP_SERVER_BIN)];
        let (_, flag) = header_sent(p, turn).await;
        assert_eq!(flag.as_deref(), Some(want), "{turn:?}");
    }
}
