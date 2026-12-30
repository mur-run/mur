//! scene-explain: capture the current VLC frame and explain it with the user's
//! local multimodal model.

use anyhow::Result;
use mur_agent_runtime::llm::local_media::Ask;

/// Default instruction when the caller gives no prompt.
pub const DEFAULT_EXPLAIN_PROMPT: &str =
    "用繁體中文、溫暖簡潔地說明這個畫面正在發生什麼；若有人物或字幕，也一併解讀。";
const MAX_TOKENS: u32 = 512;

/// Capture the current VLC frame and explain it with the local multimodal model.
#[allow(dead_code)]
pub async fn explain(prompt: Option<&str>) -> Result<String> {
    let model = super::local_model(&crate::cmd::resolve_mur_home()?).await?;
    let png = super::vlc::snapshot().await?;
    let answer = model
        .ask(Ask {
            system: None,
            text: prompt.unwrap_or(DEFAULT_EXPLAIN_PROMPT),
            png: Some(&png),
            max_tokens: MAX_TOKENS,
            temperature: None,
            timeout: super::REQUEST_TIMEOUT,
        })
        .await?;
    Ok(answer)
}
