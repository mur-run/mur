//! The network may split a streamed reply at any byte, also inside a
//! character or a line ending (#3227).

use std::time::Duration;

use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::backend::anthropic::AnthropicBackend;
use super::backend::ollama::OllamaBackend;
use super::backend::{ChatBackend, ChatRequest};

/// Long enough for the client to read one part before the next is sent.
const PART_GAP: Duration = Duration::from_millis(50);
const TIMEOUT: Duration = Duration::from_secs(5);

/// Answers one request with `parts`, each sent on its own. Returns the URL.
async fn serve(parts: Vec<Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        socket.set_nodelay(true).unwrap();
        let mut request = Vec::new();
        while !request_is_complete(&request) {
            let mut buf = [0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            assert!(n > 0, "the client closed before its request was complete");
            request.extend_from_slice(&buf[..n]);
        }
        let length: usize = parts.iter().map(Vec::len).sum();
        let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n");
        socket.write_all(head.as_bytes()).await.unwrap();
        for part in parts {
            // The client may hang up early when it reports an error.
            if socket.write_all(&part).await.is_err() {
                return;
            }
            tokio::time::sleep(PART_GAP).await;
        }
    });
    url
}

fn request_is_complete(request: &[u8]) -> bool {
    let text = String::from_utf8_lossy(request).to_ascii_lowercase();
    let Some((head, _)) = text.split_once("\r\n\r\n") else {
        return false;
    };
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map_or(0, |v| v.trim().parse().unwrap());
    request.len() >= head.len() + 4 + length
}

/// `body` in two parts, split `offset` bytes into the first `at`.
fn split(body: &str, at: &str, offset: usize) -> Vec<Vec<u8>> {
    let (a, b) = body.as_bytes().split_at(body.find(at).unwrap() + offset);
    vec![a.to_vec(), b.to_vec()]
}

async fn answer(backend: &dyn ChatBackend) -> anyhow::Result<(String, u64)> {
    let mut stream = backend
        .generate_stream(ChatRequest {
            model: "m",
            system: None,
            user: "hi",
            max_tokens: 16,
            temperature: None,
            stop: vec![],
            cache_system: false,
            cache_user_prefix: None,
        })
        .await?;
    let (mut text, mut output_tokens) = (String::new(), 0);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        text.push_str(&chunk.delta);
        output_tokens += chunk.usage.map_or(0, |u| u.output_tokens);
    }
    Ok((text, output_tokens))
}

async fn anthropic(parts: Vec<Vec<u8>>) -> anyhow::Result<(String, u64)> {
    let url = serve(parts).await;
    answer(&AnthropicBackend::new(&url, "sk-test-0123456789", TIMEOUT)).await
}

#[allow(clippy::await_holding_lock)]
async fn ollama(parts: Vec<Vec<u8>>) -> anyhow::Result<(String, u64)> {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_OLLAMA_MOCK");
    envg.unset_var("MUR_LLM_MOCK");
    let url = serve(parts).await;
    answer(&OllamaBackend::new(&url, TIMEOUT)).await
}

fn anthropic_body(newline: &str) -> String {
    [
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"中文🐦"}}"#,
        "",
        r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":7,"output_tokens":2}}"#,
        "",
        r#"data: {"type":"message_stop"}"#,
        "",
        "",
    ]
    .join(newline)
}

const OLLAMA_BODY: &str = concat!(
    r#"{"model":"m","response":"中文🐦","done":false}"#,
    "\n",
    r#"{"model":"m","response":"","done":true,"prompt_eval_count":7,"eval_count":2}"#,
    "\n",
);

#[tokio::test]
async fn anthropic_joins_a_character_split_across_chunks() {
    let body = anthropic_body("\n");
    for (at, offset) in [("中", 1), ("中", 2), ("🐦", 3)] {
        let got = anthropic(split(&body, at, offset)).await.unwrap();
        assert_eq!(got, ("中文🐦".into(), 2), "{at} at {offset}");
    }
}

#[tokio::test]
async fn anthropic_joins_a_line_ending_split_across_chunks() {
    let body = anthropic_body("\r\n");
    for offset in 1..4 {
        let got = anthropic(split(&body, "\r\n\r\n", offset)).await.unwrap();
        assert_eq!(got, ("中文🐦".into(), 2), "split at {offset}");
    }
}

#[tokio::test]
async fn ollama_joins_a_record_split_across_chunks() {
    for (at, offset) in [("response", 3), ("中", 1), ("中", 2), ("🐦", 3), ("\n", 0)] {
        let got = ollama(split(OLLAMA_BODY, at, offset)).await.unwrap();
        assert_eq!(got, ("中文🐦".into(), 2), "{at} at {offset}");
    }
}

/// `body` with the first byte of `中` replaced by one that UTF-8 never uses.
fn corrupt(body: &str) -> Vec<Vec<u8>> {
    let mut bytes = body.as_bytes().to_vec();
    bytes[body.find('中').unwrap()] = 0xff;
    vec![bytes]
}

#[tokio::test]
async fn bytes_that_are_not_utf8_are_still_an_error() {
    let e = anthropic(corrupt(&anthropic_body("\n"))).await.unwrap_err();
    assert!(format!("{e:#}").contains("non-utf8"), "{e:#}");
    let e = ollama(corrupt(OLLAMA_BODY)).await.unwrap_err();
    assert!(format!("{e:#}").contains("utf-8"), "{e:#}");
}

/// The answer is incomplete, so that is the error to report.
#[tokio::test]
async fn a_stream_that_ends_inside_a_character_is_cut_off() {
    let mut parts = split(&anthropic_body("\n"), "中", 1);
    parts.truncate(1);
    let e = anthropic(parts).await.unwrap_err();
    assert!(format!("{e:#}").contains("connection closed"), "{e:#}");
    let mut parts = split(OLLAMA_BODY, "中", 1);
    parts.truncate(1);
    assert!(ollama(parts).await.is_err());
}
