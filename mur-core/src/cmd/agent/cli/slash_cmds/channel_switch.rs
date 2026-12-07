//! `/channels <target>` once the target resolved: move the running turn
//! away and put the target in front.

use super::*;

/// Switch the pane to `id`. #2712: the running turn keeps going in the
/// background; only a turn with nowhere to finish is cancelled. #2748: the
/// target is opened and loaded first, so a switch that cannot happen changes
/// nothing — the turn stays in front, not moved or cancelled for nothing.
pub(in crate::cmd::agent::cli) async fn switch(
    app: &mut App,
    tx: &mpsc::Sender<StreamMsg>,
    id: &str,
    handle: &str,
) {
    let prepared = match app.prepare_channel(id) {
        Ok(p) => p,
        Err(e) => {
            app.push_system(format!("could not switch channel: {e}"));
            return;
        }
    };
    if app.streaming {
        if bg_turn::refuse_when_full(app) {
            return;
        }
        let moved = bg_turn::can_background(app) && bg_turn::detach_turn(app, tx).is_ok();
        if !moved {
            if let Some(tid) = app.current_task_id.clone() {
                let _ = cancel_task(app.home.clone(), app.agent.clone(), tid).await;
            }
            app.finish_partial();
        }
    }
    stop_shell(app, false);
    app.apply_channel(prepared);
    app.push_system(format!(
        "switched to channel {} ({} turns)",
        handle,
        app.messages
            .iter()
            .filter(|m| matches!(m.role, Role::User | Role::Agent))
            .count()
    ));
    let parked = parked_now(app).await;
    bg_turn::announce_parked(app, &parked, id);
    // Read up to here: what was waiting is on screen now.
    mark_channel_read(app, id);
    app.bg_turns.forget_ended(id);
}
