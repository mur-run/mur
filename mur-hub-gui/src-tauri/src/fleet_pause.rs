//! Fleet Pause / Resume for MUR Hub (pause/resume design §4): the same core
//! entry points `mur fleet pause` / `mur fleet resume --detach` use, so the
//! Hub adds no admission rules of its own.

use std::path::PathBuf;

use mur_core::cmd::fleet::loop_run::resume_detach;
use mur_core::cmd::fleet::pause::{self, PausePhase};

use crate::mur_home_path;

/// The pause phase as the UI reads it: `"none" | "pausing" | "paused"`.
pub(crate) fn phase_str(name: &str) -> &'static str {
    match pause::phase(&mur_home_path(), name) {
        PausePhase::None => "none",
        PausePhase::Pausing => "pausing",
        PausePhase::Paused => "paused",
    }
}

/// Whether Pause should be offered: `mur fleet pause`'s own verdict, so the
/// button tracks the run lock and shows for a goal-mode loop with no jobs.
pub(crate) fn pausable(name: &str) -> bool {
    pause::pausable(&mur_home_path(), name)
}

/// The `mur` a detached resume re-executes. The Hub's own executable is the
/// Hub, so `current_exe()` is wrong here. The bundled sibling comes first: it
/// is the same build as the core this Hub links, so it knows `fleet resume`;
/// a `mur` on PATH may be older.
pub(crate) fn mur_binary() -> Result<PathBuf, String> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| crate::cli_tools::bundled_mur_path(&exe))
        .filter(|p| p.is_file())
        .or_else(crate::cli_tools::resolve_mur)
        .ok_or_else(|| "cannot find the `mur` binary to resume with".to_string())
}

/// Pause the fleet's live run; returns the operator message. Waits for the
/// safe point like the CLI does (up to its own bound), so it runs off the
/// async workers. Uses the stdout-free core entry: the Hub owns no terminal.
#[tauri::command]
pub async fn fleet_pause(name: String, now: Option<bool>) -> Result<String, String> {
    let home = mur_home_path();
    let mode = if now.unwrap_or(false) {
        pause::PauseMode::Now
    } else {
        pause::PauseMode::Graceful
    };
    tokio::task::spawn_blocking(move || pause::pause_fleet(&home, &name, mode, &mut |_| {}))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

/// Resume the paused run in a detached child; returns the operator message.
/// Never a daemon path: stdin is null, so an unanswered HITL gate defers.
#[tauri::command]
pub async fn fleet_resume(name: String) -> Result<String, String> {
    let home = mur_home_path();
    let exe = mur_binary()?;
    tokio::task::spawn_blocking(move || resume_detach::resume_detached(&home, &name, &exe))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}
