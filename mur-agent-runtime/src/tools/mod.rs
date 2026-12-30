pub mod ask;
pub(crate) mod atomic_write;
pub mod bash;
#[cfg(test)]
mod bash_cache_env_tests;
pub mod bash_cargo_slot;
pub mod bash_control;
pub mod bash_env;
pub(crate) mod bash_guard;
pub mod bash_jobs;
pub mod bash_lane;
pub mod bash_spool_sweep;
pub mod bash_track;
pub mod bash_trash;
pub mod browser_request;
pub(crate) mod cargo_denial;
pub(crate) mod cwd_denial;
pub(crate) mod denial;
pub mod edit_file;
pub mod fleet_propose;
pub mod fleet_run;
pub(crate) mod fs_policy;
pub mod git_push;
pub mod guarded;
pub mod mcp;
pub mod naming;
pub mod open_item;
pub mod parallel_jobs;
pub(crate) mod propose;
pub mod read_file;
pub mod recall;
pub mod refresh;
pub mod registry;
pub mod remember;
pub mod remind;
pub mod retrieve;
#[cfg(test)]
mod retrieve_roundtrip_tests;
pub mod ssh_client_env;
#[cfg(all(test, unix))]
mod ssh_client_env_tests;
pub mod ssh_request;
pub(crate) mod suggest;
pub mod watch;
pub mod write_file;

use crate::llm::ToolDef;

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("tool execution failed: {0}")]
    Execution(String),
    #[error("unknown tool: {0}")]
    Unknown(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// An authorization gate said no — the fleet_run allowlist, a tool
    /// policy `Deny`, an MCP server's refusal. Terminal for the tool for the
    /// rest of the turn (spec §3.8): the model is told once, then the tool
    /// leaves its list. Never retried.
    #[error("{0}")]
    NotAuthorized(String),
}

/// Structural status of a tool execution.
///
/// This exists because the bash tool used to encode exit code and sandbox
/// denial as text markers (e.g. `"[exit code: N]"`, `"[sandbox] ..."`) glued
/// onto the end of its plain-`String` output. Downstream code then grepped
/// those markers back out of the string. That let file *content* forge
/// execution status: reading a file that merely happened to contain the
/// marker text made a successful read render as a sandbox denial. Status now
/// travels as data, structurally, alongside the text - never inside it.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ToolStatus {
    #[default]
    Ok,
    Failed {
        exit_code: i32,
    },
    Denied {
        detail: String,
        /// Whether the TOOL is gone or only THIS action was refused.
        /// `#[serde(default)]` so a record written before this field existed
        /// deserialises as `Action` — the fail-safe direction: at worst the
        /// model retries a genuinely unavailable tool and is refused again,
        /// whereas the other default would resurrect the bug below from old
        /// data.
        #[serde(default)]
        scope: DenialScope,
    },
    /// The call yielded (spec 2026-09-12 bash-yield D1/D5): the command is
    /// still running under `job_id` and this reply carried its output up to
    /// byte `bytes_seen`. Not an error — the work is in flight, not lost.
    Running {
        job_id: String,
        bytes_seen: u64,
    },
    /// The turn was cancelled while this call ran, and the cancel ended it
    /// (#2613). Neither a failure nor a result: nobody asked it to stop.
    Cancelled,
}

/// What a [`ToolStatus::Denied`] denies: the tool, or just this action.
///
/// The distinction is load-bearing. `task_runner`'s `withdraws()` drops a
/// tool from the request list for the rest of the turn after a refusal, and
/// it used to fire on ANY `Denied`. But the sandbox returns `Denied` too —
/// and what it denies is a path or a binary, not the tool. So one denied
/// `./cmdtest` exec took `bash` away entirely; every later call, including
/// ones that would have succeeded, came back refused, and the agent flailed
/// through `pwd` / `true` / `echo` until the doom-loop detector stopped it 54
/// iterations later with no work done (2026-09-13).
///
/// CLAUDE.md states the intended trigger precisely: "any authorization
/// refusal (`not authorized:`) withdraws that tool for the rest of the turn".
/// An EPERM on one path is not that.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenialScope {
    /// This action was refused; the tool still works for other arguments.
    /// Sandbox path and exec denials land here — they name a path or a
    /// binary, and `tools::denial` already returns a hint saying which.
    #[default]
    Action,
    /// The tool itself is unavailable for the rest of the turn (spec §3.8):
    /// a policy denial, or an authorization refusal the human just gave.
    /// Calling it again can only be refused again.
    Tool,
}

/// Result of a tool execution: the model-facing text plus the real,
/// structural execution status (see [`ToolStatus`]).
#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub text: String,
    pub status: ToolStatus,
    /// Images the tool produced, handed to the model as real vision input
    /// rather than described in prose.
    ///
    /// Before this existed a tool could only return text, so an agent that
    /// fetched a photo had no way to show it to its own model — the runtime
    /// was the missing link between MCP (whose results already carry image
    /// content) and the Messages API (whose `tool_result` already accepts
    /// image blocks). Adapters that cannot express images in a tool result
    /// drop these and keep `text`; see `llm::openai`.
    pub images: Vec<ToolImage>,
}

/// One image carried out of a tool call.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolImage {
    /// e.g. "image/jpeg" — passed through to the provider unchanged.
    pub media_type: String,
    /// Base64-encoded bytes, with no `data:` prefix.
    pub data: String,
}

/// Media types a vision model will accept. A tool that produces anything
/// else keeps it as text: handing the provider an unsupported media type
/// fails the whole turn, which is worse than losing the picture.
pub const SUPPORTED_IMAGE_MEDIA_TYPES: [&str; 4] =
    ["image/jpeg", "image/png", "image/gif", "image/webp"];

/// Ceiling on a single decoded image, mirroring the provider's own limit.
/// Base64 inflates by 4/3, so this lands just under the 5 MB wire cap.
pub const MAX_IMAGE_BYTES: usize = 3_750_000;

impl ToolImage {
    /// True when this image is small enough and of a type the provider takes.
    pub fn is_supported(&self) -> bool {
        SUPPORTED_IMAGE_MEDIA_TYPES.contains(&self.media_type.as_str())
            && self.data.len() <= MAX_IMAGE_BYTES.div_ceil(3) * 4
    }
}

impl From<String> for ToolOutput {
    fn from(text: String) -> Self {
        ToolOutput {
            text,
            status: ToolStatus::Ok,
            images: Vec::new(),
        }
    }
}

#[async_trait::async_trait]
pub trait ToolExecutor: Send + Sync {
    fn name(&self) -> &str;
    fn def(&self) -> ToolDef;
    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fs_policy::SessionCwd;
    use mur_common::agent::FilesystemEntitlement;

    fn cwd() -> SessionCwd {
        SessionCwd::new(std::path::PathBuf::from("/tmp"))
    }

    fn ent() -> FilesystemEntitlement {
        FilesystemEntitlement {
            read: vec![],
            write: vec![],
            deny: vec![],
            no_delete: vec![],
        }
    }

    /// Every path-taking tool must advertise every form `fs_policy::resolve_path`
    /// actually accepts — including `~`.
    ///
    /// When the schema lists fewer forms than the resolver implements, the model
    /// expands `~` itself; and since nothing tells it what `~` is, it invents a
    /// username. Observed in the wild: agents wrote to `/Users/i/.mur/...` and
    /// `/Users/lidj/.mur/...` while the real home was `/Users/david`. The
    /// output-locations rule in the system prompt tells the model to write under
    /// `~/.mur/artifacts/`, so a schema that hides `~` puts two MUR-authored
    /// strings in direct contradiction.
    #[test]
    fn path_taking_tools_advertise_tilde() {
        let defs = [
            write_file::WriteFileTool::new_for_test(cwd(), ent()).def(),
            read_file::ReadFileTool::new_for_test(cwd(), ent()).def(),
            edit_file::EditFileTool::new_for_test(cwd(), ent()).def(),
        ];
        for d in defs {
            let desc = d.input_schema["properties"]["path"]["description"]
                .as_str()
                .unwrap_or_default();
            assert!(
                desc.contains('~'),
                "{}: path description hides `~` support, so the model will expand \
                 it itself and guess a home directory: {desc:?}",
                d.name
            );
        }
    }
}

/// #2147: the dead-rule lint (`mur_common::agent::BUILTIN_TOOL_NAMES`) must
/// know every builtin tool name, or a miscased rule for a missing one goes
/// unreported. Add new builtins here and there together.
#[cfg(test)]
#[test]
fn builtin_tool_names_cover_every_builtin() {
    let ours = [
        "bash",
        "read_file",
        "write_file",
        "edit_file",
        bash_control::BASH_WAIT,
        bash_control::BASH_KILL,
        suggest::SUGGEST_REPLIES,
        mur_common::proposal::PROPOSE_TOOL,
        recall::RECALL,
        remember::REMEMBER,
        remind::REMIND,
        open_item::OPEN_ITEM,
        ssh_request::SSH_REQUEST,
        browser_request::BROWSER_REQUEST,
        fleet_run::FLEET_RUN,
        fleet_propose::FLEET_PROPOSE,
        parallel_jobs::PARALLEL_JOBS,
        ask::ASK,
        git_push::GIT_PUSH_REQUEST,
        git_push::GIT_PUSH_STATUS,
        git_push::GIT_PUSH_CANCEL,
        watch::WATCH_START,
        watch::WATCH_STOP,
        watch::WATCH_MUTE,
        watch::WATCH_STATUS,
    ];
    let mut a: Vec<&str> = ours.to_vec();
    let mut b: Vec<&str> = mur_common::agent::BUILTIN_TOOL_NAMES.to_vec();
    a.sort_unstable();
    b.sort_unstable();
    assert_eq!(a, b);
}
