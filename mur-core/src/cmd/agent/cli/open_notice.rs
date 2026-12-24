//! What a conversation says when it is opened while its last turn is not over.
//!
//! The transcript is a snapshot of the log, and a turn's reply is only written
//! when it ends. Without a word about it, a conversation whose turn still runs,
//! or waits for an approval, looks like one that lost its last message.

use std::path::{Path, PathBuf};

use mur_channel::turn_lease;
use tokio::sync::mpsc;

use super::app::App;
use super::bg_turn::{Parked, announce_parked, fetch_parked};
use super::stream::StreamMsg;

/// What the runtime is doing in a conversation at the moment it is opened.
#[derive(Debug, Default, Clone)]
pub(crate) struct OpenState {
    pub parked: Parked,
    pub running: bool,
}

/// The pane at the moment a lookup started. Any later switch or send changes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Asked {
    epoch: u64,
    turns_begun: u64,
}

impl Asked {
    fn now(app: &App) -> Self {
        Self {
            epoch: app.session_epoch,
            turns_begun: app.turns_begun,
        }
    }
}

/// Dials the agent and touches the disk: call off the UI thread.
fn read(home: &Path, agent: &str, channel_id: &str) -> OpenState {
    OpenState {
        parked: fetch_parked(home, agent),
        running: is_running(home, agent, channel_id),
    }
}

/// From the turn lease, so it also sees a turn another window started. An
/// unreadable lease says nothing rather than claim a turn.
pub(super) fn is_running(home: &Path, agent: &str, channel_id: &str) -> bool {
    let agent_home: PathBuf = home.join(mur_common::paths::AGENTS).join(agent);
    turn_lease::turn_running(&turn_lease::agent_history_dir(&agent_home), channel_id)
        .unwrap_or_else(|e| {
            tracing::debug!(channel_id, error = %format!("{e:#}"), "turn lease not read");
            false
        })
}

/// [`read`] for a caller that can wait for it.
pub(super) async fn state_now(app: &App, channel_id: &str) -> OpenState {
    let (h, a, id) = (app.home.clone(), app.agent.clone(), channel_id.to_string());
    tokio::task::spawn_blocking(move || read(&h, &a, &id))
        .await
        .unwrap_or_default()
}

/// A resumed session or a bare `@agent#N`: look, without holding up the paint.
/// A session that starts empty has no conversation yet and nothing to look up.
pub(super) fn check_opened(app: &App, tx: &mpsc::Sender<StreamMsg>) {
    let Some(channel_id) = app.channel.as_ref().map(|c| c.id.clone()) else {
        return;
    };
    let asked = Asked::now(app);
    let (home, agent, tx) = (app.home.clone(), app.agent.clone(), tx.clone());
    // Detached, like `spawn_stream`: a slow dial must not hold up quitting.
    std::thread::spawn(move || {
        let state = read(&home, &agent, &channel_id);
        let _ = tx.blocking_send(StreamMsg::OpenState {
            channel_id,
            asked,
            state,
        });
    });
}

/// The answer to [`check_opened`]. Dropped when the user has since switched
/// conversation (even back again: that switch looked for itself) or sent a
/// message, whether or not its turn is over: the running turn may be that one.
pub(super) fn on_state(app: &mut App, state: &OpenState, asked: Asked, channel_id: &str) {
    if asked != Asked::now(app) {
        return;
    }
    announce(app, state, channel_id);
}

/// Say what `channel_id`, now in front, is still doing. An approval is named
/// instead of the running turn that waits for it. A turn that ended since the
/// transcript was read gets a word too. Reloading here instead would not be
/// enough: a murmur in another window writes the reply after the lease is gone.
pub(super) fn announce(app: &mut App, state: &OpenState, channel_id: &str) {
    if state.parked.in_channel(channel_id).next().is_some() {
        announce_parked(app, &state.parked, channel_id);
    } else if state.running {
        // This murmur's own background turn reloads the pane when it ends.
        let next = if app.bg_turns.in_channel(channel_id) {
            "it shows here when the turn ends".to_string()
        } else {
            let handle = super::persist::handle_for(&app.home, channel_id);
            format!("/channels {handle} checks again")
        };
        // "normally": the runtime refuses a message once its queue is full.
        app.push_system(format!(
            "the last turn here is still running, so its reply is not shown yet — a new \
             message normally waits for it; {next}"
        ));
    } else if app.loaded_mid_turn {
        let handle = super::persist::handle_for(&app.home, channel_id);
        app.push_system(format!(
            "the last turn here just ended — if its reply is not shown, /channels {handle} \
             loads it"
        ));
    }
}

#[cfg(test)]
#[path = "open_notice_tests.rs"]
mod tests;
