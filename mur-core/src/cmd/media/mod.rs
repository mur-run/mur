//! Media companion: control VLC and explain the current frame with the local
//! multimodal model. VLC itself is driven by the `mur-vlc` crate.

pub mod analyze;
pub mod error;
pub mod resolve;
pub mod scene;
pub mod transcript;
pub mod vlc;
pub mod watch;

use anyhow::Context;
use std::sync::OnceLock;

/// Resolve the local OpenAI-compatible model base URL (e.g. http://127.0.0.1:PORT/v1).
pub(crate) fn local_base_url() -> anyhow::Result<String> {
    let home = crate::cmd::resolve_mur_home()?;
    mur_common::local_llm::read_base_url(&home)
        .context("local model endpoint not available (is MUR Hub running?)")
}

/// Reusable HTTP client with connection pooling for VLM endpoints.
pub fn shared_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .build()
            .expect("build reqwest Client")
    })
}
