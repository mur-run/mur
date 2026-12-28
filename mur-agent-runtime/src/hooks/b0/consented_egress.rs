//! Rule 2 waiver for the deep-research gateway's `fetch`.
//!
//! `mur deep-research setup --grant-egress` records the operator's consent to
//! `broad_audited` egress on the worker's gateway entry. Rule 2 only read the
//! agent-wide `allow_hosts`, so once it matched MCP `fetch` (#2186) every page
//! needed an approval that a delegated turn has nobody to give.
//!
//! The waiver is deliberately narrow: MUR's own gateway binary, a recorded
//! authorization, the `fetch` leaf only. The egress proxy still audits every
//! connection and enforces `deny_hosts`.

use mur_common::agent::{McpNetMode, McpServerEntry};
use mur_common::mcp_first_party::first_party_target;
use mur_common::mcp_naming::{sanitize_server, wire_name};
use std::path::Path;

/// File stem of the only binary the waiver covers.
const GATEWAY_BINARY: &str = "mur-research-gateway";
/// The gateway tool whose `url` Rule 2 gates.
const FETCH_LEAF: &str = "fetch";

/// One MCP tool the operator consented to broad egress for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsentedEgress {
    /// Full wire name, `mcp__<server>__fetch`.
    tool: String,
    deny_hosts: Vec<String>,
}

/// The consented tools among `servers` (the ENABLED entries). `install_dir`
/// is the runtime's own directory; without it nothing can be proven to be
/// MUR's gateway, so nothing is waived.
pub fn consented_egress(
    servers: &[McpServerEntry],
    install_dir: Option<&Path>,
) -> Vec<ConsentedEgress> {
    let Some(install_dir) = install_dir else {
        return Vec::new();
    };
    servers
        .iter()
        .filter_map(|entry| {
            let net = entry.network.as_ref()?;
            if net.mode != McpNetMode::BroadAudited || net.authorization.is_none() {
                return None;
            }
            let target = first_party_target(&entry.command, None, install_dir)?;
            if target.file_stem()?.to_str()? != GATEWAY_BINARY {
                return None;
            }
            // Two names can sanitise to one wire name; a call then cannot be
            // tied to the consented server.
            let server = sanitize_server(&entry.name);
            let sharing = servers
                .iter()
                .filter(|other| sanitize_server(&other.name) == server)
                .count();
            (sharing == 1).then(|| ConsentedEgress {
                tool: wire_name(&server, FETCH_LEAF),
                deny_hosts: net.deny_hosts.clone(),
            })
        })
        .collect()
}

/// Whether `tool` may reach `host` without a per-host approval. An unparseable
/// URL has no host and is never covered.
pub(super) fn covers(consented: &[ConsentedEgress], tool: &str, host: &str) -> bool {
    !host.is_empty()
        && consented.iter().any(|c| {
            c.tool == tool && !crate::hooks::b0_helpers::host_is_allowlisted(host, &c.deny_hosts)
        })
}

#[cfg(test)]
#[path = "consented_egress_tests.rs"]
mod tests;
