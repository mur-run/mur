//! murmur agent runtime — BusyBox-style multi-call binary.
//!
//! Each symlink named `mur_agent_<name>` dispatches to a profile at
//! `~/.mur/agents/<name>/` and runs an A2A v0.3 agent.

#![allow(dead_code)]
// This crate is not published (`publish = false`); its docs are read with
// `--document-private-items`, where links to private items resolve and are
// the useful cross-references. Broken links stay denied.
#![allow(rustdoc::private_intra_doc_links)]

/// Per-agent scratch dir (`<mur_home>/tmp/<agent>`), shared by grants,
/// child env and prompt.
pub mod agent_paths;
pub mod bounds;
pub mod bridge;
pub mod cli_spawn;
pub mod communication_policy;
pub mod companion;
pub mod concierge_spawn_migrate;
/// B0 M10 — redacted crashlog writer (panic hook + secret/home-path
/// redaction). Closes the gap acknowledged in
/// `docs/release/privacy-statement.md` §4.
pub mod crashlog;
pub mod durable;
pub mod entitlements;
pub mod ephemeral_path;
mod exec_dirs;
pub mod export;
pub mod expression;
pub mod external_state;
pub mod fd_limit;
pub mod federation;
pub mod hitl;
pub mod hooks;
pub mod idle_scheduler;
pub mod import;
pub mod live_profile;
pub mod llm;
pub mod lock_file;
pub mod mcp;
pub mod mcp_repin;
/// Unix-only: the shim dials the agent's unix socket, which Windows has no
/// equivalent of in `tokio::net`. The subcommand is absent there rather than
/// present and broken.
#[cfg(unix)]
pub mod mcp_shim;
pub mod mcp_spawn_migrate;
pub mod multi_call;
pub mod multimodal;
pub mod oauth;
pub mod profile;
pub mod project_instructions;
pub mod prompt_rules;
pub mod protocol;
pub mod retry;
pub mod sandbox;
pub mod scheduler;
pub mod secrets;
pub mod skills;
pub mod socket_path;
pub mod ssh_proxy;
pub mod subcommand;
pub mod supervisor;
pub mod supervisor_runner;
pub mod task_runner;
pub mod telemetry_writer;
pub mod tools;
pub mod transport;
pub mod turn_ledger;
pub mod turn_memory;
pub mod voice;
pub mod watch_scheduler;
