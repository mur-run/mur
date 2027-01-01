//! The approval reviewer in the Permissions tab (reviewer spec §7): its mode,
//! what it released, and undo. Every rule lives in mur-core; these commands
//! forward and re-read.

use std::path::Path;

use mur_common::hitl::reviewer::ReviewerMode;
use mur_core::cmd::agent::{
    ReviewerOverview, reviewer_overview, set_reviewer_mode, undo_open_release,
};

/// Do `work`, then read the state again. On a blocking thread: a mode change
/// may wait for the profile lock, and an undo for the agent.
async fn then_overview(
    name: String,
    work: impl FnOnce(&Path, &str) -> anyhow::Result<()> + Send + 'static,
) -> Result<ReviewerOverview, String> {
    let home = crate::mur_home_path();
    tokio::task::spawn_blocking(move || {
        work(&home, &name).and_then(|()| reviewer_overview(&home, &name))
    })
    .await
    .map_err(|e| format!("reviewer task panicked: {e}"))?
    .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn agent_reviewer_overview(name: String) -> Result<ReviewerOverview, String> {
    then_overview(name, |_, _| Ok(())).await
}

#[tauri::command]
pub async fn agent_reviewer_set_mode(
    name: String,
    mode: ReviewerMode,
) -> Result<ReviewerOverview, String> {
    then_overview(name, move |home, name| set_reviewer_mode(home, name, mode)).await
}

#[tauri::command]
pub async fn agent_reviewer_undo(
    name: String,
    hitl_id: String,
) -> Result<ReviewerOverview, String> {
    then_overview(name, move |home, name| {
        undo_open_release(home, name, &hitl_id)
    })
    .await
}
