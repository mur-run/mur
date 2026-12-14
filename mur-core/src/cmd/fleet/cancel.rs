//! Cancel text for a one-shot `mur fleet run` (running-job cancel design §6).

/// Who stopped a one-shot run: the cost cap (#2083) or the kill-switch.
pub(super) fn stop_text(budget: Option<&super::oneshot_budget::OneShotBudget>) -> String {
    match budget.filter(|b| b.tripped()) {
        Some(b) => b.stop_reason(),
        None => "stopped by `mur fleet stop`".to_string(),
    }
}
