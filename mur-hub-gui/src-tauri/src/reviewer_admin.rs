//! The approval reviewer in the Permissions tab (reviewer spec §7): its mode,
//! what it released, and undo. Every rule lives in mur-core; these commands
//! forward and re-read.

use mur_common::hitl::reviewer::ReviewerMode;
use mur_core::cmd::agent::{ReviewerOverview, reviewer_overview, set_reviewer_mode, undo_release};

fn overview(name: &str) -> Result<ReviewerOverview, String> {
    reviewer_overview(&crate::mur_home_path(), name).map_err(|e| format!("{e:#}"))
}

#[tauri::command(async)]
pub fn agent_reviewer_overview(name: String) -> Result<ReviewerOverview, String> {
    overview(&name)
}

#[tauri::command(async)]
pub fn agent_reviewer_set_mode(
    name: String,
    mode: ReviewerMode,
) -> Result<ReviewerOverview, String> {
    set_reviewer_mode(&crate::mur_home_path(), &name, mode).map_err(|e| format!("{e:#}"))?;
    overview(&name)
}

#[tauri::command(async)]
pub fn agent_reviewer_undo(name: String, hitl_id: String) -> Result<ReviewerOverview, String> {
    undo_release(&crate::mur_home_path(), &name, &hitl_id, false).map_err(|e| format!("{e:#}"))?;
    overview(&name)
}
