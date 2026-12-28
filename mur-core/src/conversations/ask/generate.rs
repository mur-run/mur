//! Streaming answer generation for ask. Thin adapter over the ChatBackend
//! trait — backend selection (Ollama vs Anthropic vs Mock) happens at the
//! call site via `factory::build`.

use anyhow::Result;
use futures::stream::StreamExt;
use std::future::ready;

use crate::conversations::backend::{ChatBackend, ChatRequest, ChatStream};

/// Stream the answer through `backend`. Yields only the chunks the caller has
/// to act on: those with text, and a final one marked as truncated. The usage is
/// not needed: tokens are estimated downstream from the forwarded text.
pub async fn stream_answer(
    backend: &dyn ChatBackend,
    model: &str,
    system: &str,
    user: &str,
    response_tokens: u32,
) -> Result<ChatStream> {
    let req = ChatRequest {
        model,
        user,
        system: Some(system),
        max_tokens: response_tokens,
        temperature: Some(0.1),
        stop: vec!["\n\nQ:".into(), "\n\nQuestion:".into()],
        cache_system: false,
        cache_user_prefix: None,
    };
    let chunk_stream = backend.generate_stream(req).await?;
    Ok(Box::pin(chunk_stream.filter(|chunk| {
        ready(!matches!(chunk, Ok(c) if c.delta.is_empty() && !c.truncated))
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversations::backend::mock::MockBackend;

    #[tokio::test]
    async fn mock_backend_stream_yields_tokens() {
        // MockBackend reuses ollama::mock_generate's pattern dispatcher;
        // a prompt containing "[cit:" trips the canned citation reply.
        let backend = MockBackend::new();
        let mut s = stream_answer(&backend, "qwen3:14b", "system", "ask about [cit:", 256)
            .await
            .unwrap();
        let mut combined = String::new();
        while let Some(chunk) = s.next().await {
            combined.push_str(&chunk.unwrap().delta);
        }
        assert!(combined.contains("[cit: 2026-04-19 claude-code/mock:L1]"));
    }
}
