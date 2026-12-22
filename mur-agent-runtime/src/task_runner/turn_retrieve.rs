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
    /// the model — carries it: `bash` for the bash route, an
    /// `mcp__<server>__mur_retrieve` for the MCP one. A request with no tools
    /// (the graceful-exit summary, a plain reply) can open nothing, so it
    /// always says no.
    pub(super) fn turn_retrievable(
        &self,
        task_id: &str,
        tools: &[crate::llm::ToolDef],
    ) -> Option<bool> {
        let routes = self.retrieve_routes.as_ref()?;
        let offered = RetrieveRoutes {
            mcp: routes.mcp && tools.iter().any(|t| is_mcp_retrieve(&t.name)),
            bash: routes
                .bash
                .clone()
                .filter(|_| tools.iter().any(|t| t.name == crate::tools::bash::BASH)),
        };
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

/// `mcp__<server>__mur_retrieve`, the wire name an MCP server's
/// `mur_retrieve` reaches the model under.
fn is_mcp_retrieve(wire: &str) -> bool {
    wire.strip_prefix("mcp__")
        .and_then(|rest| rest.strip_suffix(&format!("__{}", crate::hooks::builder::RETRIEVE_TOOL)))
        .is_some_and(|server| !server.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolDef;

    fn routes(mcp: bool) -> RetrieveRoutes {
        RetrieveRoutes { mcp, bash: None }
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
        let tools = [def("mcp__mur-tools__mur_retrieve")];
        assert_eq!(
            TaskRunner::new_stub_echo().turn_retrievable("t", &tools),
            None
        );
    }

    #[test]
    fn the_mcp_route_counts_only_when_the_request_offers_it() {
        let r = TaskRunner::new_stub_echo().with_retrieve_routes(routes(true));
        assert_eq!(
            r.turn_retrievable("t", &[def("mcp__mur-tools__mur_retrieve")]),
            Some(true)
        );
        // Review round 2 (A): the graceful-exit summary sends no tools.
        assert_eq!(r.turn_retrievable("t", &[]), Some(false));
        assert_eq!(r.turn_retrievable("t", &[def("bash")]), Some(false));
        let none = TaskRunner::new_stub_echo().with_retrieve_routes(routes(false));
        assert_eq!(
            none.turn_retrievable("t", &[def("mcp__mur-tools__mur_retrieve")]),
            Some(false)
        );
    }

    #[test]
    fn only_an_mcp_wire_name_is_the_mcp_route() {
        assert!(is_mcp_retrieve("mcp__mur-tools__mur_retrieve"));
        assert!(!is_mcp_retrieve("mur_retrieve"));
        assert!(!is_mcp_retrieve("mcp____mur_retrieve"));
        assert!(!is_mcp_retrieve("mcp__mur-tools__mur_retrieve_x"));
    }
}
