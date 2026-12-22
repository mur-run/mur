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

    /// This request's answer, or `None` when the runner was built without
    /// routes (stubs, tests): the client's build-time default then stands.
    ///
    /// A route only counts when `tools` — the tool list THIS request offers
    /// the model — carries it: `bash` for the bash route, the eligible
    /// server's own `mcp__<server>__mur_retrieve` for the MCP one
    /// ([`RetrieveRoutes::offered`]). A request with no tools
    /// (the graceful-exit summary, a plain reply) can open nothing, so it
    /// always says no.
    pub(super) fn turn_retrievable(
        &self,
        task_id: &str,
        tools: &[crate::llm::ToolDef],
    ) -> Option<bool> {
        let routes = self.retrieve_routes.as_ref()?;
        let offered = routes.offered(tools.iter().map(|t| t.name.as_str()));
        if !offered.mcp && offered.bash.is_none() {
            return Some(false);
        }
        let cwd = self
            .session_cwd
            .as_ref()
            .map(|(cwd, _)| cwd.for_turn(task_id));
        let path = crate::tools::bash_env::child_path(self.secrets.as_deref());
        Some(offered.reachable_from(cwd.as_deref(), Some(&path)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolDef;

    const MUR_TOOLS: &str = "mcp__mur-tools__mur_retrieve";

    /// An eligible `mur-mcp-server` registered as `mur-tools`, no bash.
    fn routes(mcp: bool) -> RetrieveRoutes {
        RetrieveRoutes {
            mcp,
            mcp_tools: if mcp { vec![MUR_TOOLS.into()] } else { vec![] },
            bash: None,
        }
    }

    fn def(name: &str) -> ToolDef {
        ToolDef {
            name: name.into(),
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }

    #[test]
    fn no_routes_means_no_answer() {
        assert_eq!(
            TaskRunner::new_stub_echo().turn_retrievable("t", &[def(MUR_TOOLS)]),
            None
        );
    }

    #[test]
    fn the_mcp_route_counts_only_when_its_own_tool_is_offered() {
        let r = TaskRunner::new_stub_echo().with_retrieve_routes(routes(true));
        assert_eq!(r.turn_retrievable("t", &[def(MUR_TOOLS)]), Some(true));
        // Review round 2 (A): the graceful-exit summary sends no tools.
        assert_eq!(r.turn_retrievable("t", &[]), Some(false));
        // Review round 3 (I1): the eligible server is filtered out and a
        // different server offers a same-named tool.
        assert_eq!(
            r.turn_retrievable("t", &[def("mcp__other__mur_retrieve")]),
            Some(false)
        );
        assert_eq!(
            r.turn_retrievable("t", &[def("mcp__other__nested__mur_retrieve")]),
            Some(false)
        );
        assert_eq!(r.turn_retrievable("t", &[def("bash")]), Some(false));
        let none = TaskRunner::new_stub_echo().with_retrieve_routes(routes(false));
        assert_eq!(none.turn_retrievable("t", &[def(MUR_TOOLS)]), Some(false));
    }
}
