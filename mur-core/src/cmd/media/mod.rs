//! Media companion: control VLC and explain the current frame with the user's
//! local multimodal model (`roles.media`). VLC itself is driven by the
//! `mur-vlc` crate, the model by `mur_agent_runtime::llm::local_media`.

pub mod analyze;
pub mod error;
pub mod resolve;
pub mod scene;
pub mod transcript;
pub mod vlc;

use mur_agent_runtime::llm::local_media::{LocalMediaError, LocalMediaModel};
use std::path::Path;
use std::time::Duration;

/// Time allowed for one request. Below the limit on the whole tool call
/// (`DEFAULT_MCP_TOOL_TIMEOUT_SECS`), which would otherwise hide the reason.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

/// The user's media model, checked and ready to be asked.
async fn local_model(mur_home: &Path) -> Result<LocalMediaModel, LocalMediaError> {
    let model = LocalMediaModel::from_home(mur_home)?;
    model.check().await?;
    Ok(model)
}
