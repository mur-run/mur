//! The member profile the #2555 regression tests boot a real runtime with.
//! Shared so a profile schema change is made once: `mur-core`'s
//! `fleet_vs_send_throwaway_home.rs` includes this file by `#[path]`.
#![allow(dead_code)]

use std::path::Path;

/// What differs between the #2555 members; everything else is fixed.
pub struct MemberProfile<'a> {
    pub name: &'a str,
    pub id: &'a str,
    pub description: &'a str,
    /// `local` when a mock model must answer; `ollama` when none is called.
    pub provider: &'a str,
    /// The unix socket the member binds.
    pub sock: &'a Path,
    pub accepts_from: &'a [&'a str],
    pub write: &'a [&'a Path],
    /// Tools allowed without approval.
    pub allow_tools: &'a [&'a str],
}

fn yaml_list<T: AsRef<str>>(items: impl IntoIterator<Item = T>) -> String {
    items
        .into_iter()
        .map(|s| format!("{:?}", s.as_ref()))
        .collect::<Vec<_>>()
        .join(", ")
}

impl MemberProfile<'_> {
    pub fn to_yaml(&self) -> String {
        let accepts = yaml_list(self.accepts_from);
        let write = yaml_list(self.write.iter().map(|p| p.display().to_string()));
        let tools: String = self
            .allow_tools
            .iter()
            .map(|t| format!("\n  - pattern: {t}\n    policy: allow"))
            .collect();
        let tools = if tools.is_empty() {
            "  tools: []".to_string()
        } else {
            format!("  tools:{tools}")
        };
        format!(
            r##"schema: 1
id: {id}
name: {name}
display_name: "Member T"
version: "0.1.0"
persona:
  category: research
  description: "{description}"
  traits: {{ tone: concise, risk: cautious, verbosity: low }}
sys_prompt_file: "sys_prompt.md"
model: {{ provider: {provider}, name: "m", params: {{}} }}
mcp_servers: []
skills: []
transport: {{ stdio: true, socket: {{ enabled: true, bind: "unix://{sock}" }} }}
communication: {{ accepts_from: [{accepts}], sends_to: [] }}
capabilities: ["a2a.message.send","a2a.tasks"]
entitlements:
  network:
    inbound: {{ ports: [] }}
    outbound: {{ mode: restricted, allow_hosts: [], protocols: ["tcp"], resolve_dns: {{ mode: system }} }}
  filesystem: {{ read: [], write: [{write}], deny: [] }}
  processes: {{ spawn: {{ mode: allowlist, allowed: [] }} }}
  syscalls: {{ mode: default }}
  fail_closed_on_sandbox_error: false
  limits: {{ memory_mb: 512, file_descriptors: 1024, processes: 32 }}
{tools}
hitl: {{ timeout_secs: 5 }}
notifications: {{ on_task_complete: [], on_error: [], on_shutdown: [] }}
retry:
  llm: {{ max_retries: 0, backoff: fixed, initial_delay_ms: 1000 }}
  tool: {{ max_retries: 0, backoff: fixed, initial_delay_ms: 500 }}
lifecycle: {{ restart: never, max_restarts: 0, restart_window_secs: 600, stop_timeout_secs: 5, mcp_required: false }}
created_at: "2026-12-01T00:00:00+00:00"
updated_at: "2026-12-01T00:00:00+00:00"
"##,
            id = self.id,
            name = self.name,
            description = self.description,
            provider = self.provider,
            sock = self.sock.display(),
        )
    }
}
