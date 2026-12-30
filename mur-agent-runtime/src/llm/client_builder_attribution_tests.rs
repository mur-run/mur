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

/// The gateway files this agent's offloads under its name; a remote provider
/// never learns it. One client, two URLs: what counts is the URL being
/// posted to, because `AnthropicClient` can dial `ANTHROPIC_BASE_URL` while
/// its entry names the loopback gateway.
#[test]
fn only_a_request_that_dials_loopback_names_the_agent() {
    let http = crate::sandbox::reqwest_guard::GuardedHttpClient::unrestricted(
        crate::llm::llm_client_builder(),
    )
    .unwrap()
    .with_loopback_headers(agent_attribution_headers("bob"));
    let sent = |url: &str| {
        let req = http.post(url).unwrap().build().unwrap();
        req.headers()
            .get(AGENT_HEADER)
            .map(|v| v.to_str().unwrap().to_owned())
    };
    assert_eq!(
        sent("http://127.0.0.1:8088/v1/messages").as_deref(),
        Some("bob")
    );
    assert_eq!(sent("https://api.anthropic.com/v1/messages"), None);
}

#[test]
fn an_invalid_name_is_not_sent() {
    assert!(agent_attribution_headers("../x").is_empty());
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
    sent_by(&entry(Some(&base)), seen, profile, turn, false).await
}

/// Like [`header_sent`], for any `entry` whose requests end up at the
/// gateway behind `seen`, streamed or not.
async fn sent_by(
    entry: &ModelEntry,
    seen: tokio::sync::oneshot::Receiver<String>,
    profile: AgentProfile,
    turn: Option<bool>,
    stream: bool,
) -> (String, Option<String>) {
    let profile = Profile {
        inner: profile,
        agent_home: std::path::PathBuf::from("/tmp/does-not-need-to-exist"),
        digest: String::new(),
        raw_yaml: String::new(),
        system_prompt: None,
    };
    let client = build_bare_client(entry, &profile, std::path::Path::new("/tmp"))
        .await
        .expect("the entry builds");
    let req = crate::llm::LlmRequest {
        messages: vec![crate::llm::RichMessage::Text {
            role: "user".into(),
            content: "hi".into(),
        }],
        retrievable: turn,
        ..Default::default()
    };
    if stream {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let _ = client.generate_stream(req, tx).await;
    } else {
        let _ = client.generate(req).await;
    }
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

/// A request that carries no per-turn answer says `0`, even for an agent
/// whose profile has a retrieval route: nothing shows that this request
/// offers it, and a wrong `1` strands output behind a hash.
#[tokio::test]
async fn a_request_without_an_answer_says_it_cannot_retrieve() {
    let mut p = AgentProfile::default_for_tests();
    p.name = "dataml".into();
    p.mcp_servers = vec![mcp_server("mur-tools", mur_common::exec::MCP_SERVER_BIN)];
    let (agent, flag) = header_sent(p, None).await;
    assert_eq!(agent, "dataml");
    assert_eq!(flag.as_deref(), Some(RETRIEVABLE_NO));
}

/// The Ollama client sends no `tools`, so the model can never open a hash,
/// whatever the turn answered. The entry names no URL here: the headers must
/// follow the endpoint really dialled, not the one the entry spells.
#[tokio::test]
async fn ollama_always_says_no_and_is_judged_by_the_url_it_dials() {
    for stream in [false, true] {
        let (base, seen) = gateway().await;
        let _env = mur_common::test_env::EnvGuard::set([("OLLAMA_BASE_URL", base)]);
        let e = ModelEntry {
            provider: "ollama".into(),
            model: "llama3.2:3b".into(),
            ..Default::default()
        };
        let mut p = AgentProfile::default_for_tests();
        p.name = "dataml".into();
        let (agent, flag) = sent_by(&e, seen, p, Some(true), stream).await;
        assert_eq!(agent, "dataml", "stream={stream}");
        assert_eq!(flag.as_deref(), Some(RETRIEVABLE_NO), "stream={stream}");
    }
}

/// The runner's per-turn answer reaches the wire, as one value.
#[tokio::test]
async fn the_turns_answer_reaches_the_gateway() {
    for (turn, want) in [(Some(true), RETRIEVABLE_YES), (Some(false), RETRIEVABLE_NO)] {
        let mut p = AgentProfile::default_for_tests();
        p.name = "dataml".into();
        p.mcp_servers = vec![mcp_server("mur-tools", mur_common::exec::MCP_SERVER_BIN)];
        let (_, flag) = header_sent(p, turn).await;
        assert_eq!(flag.as_deref(), Some(want), "{turn:?}");
    }
}
