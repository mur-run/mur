//! Whether this turn can open an offloaded output (#2951), for the model
//! gateway's `x-mur-retrievable` header.
//!
//! Asked per request, not per client: the bash route resolves `mur` against
//! the turn's cwd and the PATH bash's child really gets, and both change
//! between turns. Same inputs, same decision as `CompressHook`
//! ([`RetrieveRoutes::reachable_from`]).

use crate::hooks::builder::RetrieveRoutes;

use super::TaskRunner;

impl TaskRunner {
    /// Give the runner the agent's retrieval routes
    /// (`hooks::builder::retrieve_routes`), so each request can say whether
    /// its turn can open an offload.
    pub fn with_retrieve_routes(mut self, routes: RetrieveRoutes) -> Self {
        self.retrieve_routes = Some(routes);
        self
    }

    /// This turn's answer, or `None` when the runner was built without
    /// routes (stubs, tests): the client's build-time default then stands.
    pub(super) fn turn_retrievable(&self, task_id: &str) -> Option<bool> {
        let routes = self.retrieve_routes.as_ref()?;
        let cwd = self
            .session_cwd
            .as_ref()
            .map(|(cwd, _)| cwd.for_turn(task_id));
        let path = crate::tools::bash_env::child_path(self.secrets.as_deref());
        Some(routes.reachable_from(cwd.as_deref(), Some(&path)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routes(mcp: bool) -> RetrieveRoutes {
        RetrieveRoutes { mcp, bash: None }
    }

    #[test]
    fn no_routes_means_no_answer() {
        assert_eq!(TaskRunner::new_stub_echo().turn_retrievable("t"), None);
    }

    #[test]
    fn the_answer_follows_the_routes() {
        let yes = TaskRunner::new_stub_echo().with_retrieve_routes(routes(true));
        assert_eq!(yes.turn_retrievable("t"), Some(true));
        let no = TaskRunner::new_stub_echo().with_retrieve_routes(routes(false));
        assert_eq!(no.turn_retrievable("t"), Some(false));
    }
}
