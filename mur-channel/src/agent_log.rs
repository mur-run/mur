//! Which channels are an agent's own logs rather than conversations (#3168).
//!
//! An agent records its approvals and its start-time notices in channels it
//! creates for itself. Their manifests say `conversation`, so nothing in the
//! channel tells them apart. What does is the agent's home: a marker file
//! names the current log, and an approval log also has a signed head there,
//! which outlives the marker when a damaged log is replaced.

use std::collections::HashMap;
use std::path::Path;

use mur_common::agent::{HITL_CHANNEL_FILE, HITL_HEAD_DIR, START_CHANNEL_FILE};

use crate::head_io::HEAD_EXT;

/// What an agent keeps in one of its own channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentLog {
    Approvals,
    StartNotices,
}

impl AgentLog {
    /// How to name it to a person, without an article.
    pub fn label(self) -> &'static str {
        match self {
            Self::Approvals => "approval log",
            Self::StartNotices => "start-notice log",
        }
    }
}

/// Every agent log on this machine, by channel id.
#[derive(Debug, Default, Clone)]
pub struct AgentLogs(HashMap<String, AgentLog>);

impl AgentLogs {
    /// Read them from the agents' homes. A home that cannot be read (a
    /// sandboxed agent sees only its own) contributes nothing.
    pub fn read(mur_home: &Path) -> Self {
        let mut logs = HashMap::new();
        let homes = std::fs::read_dir(mur_home.join("agents"));
        for home in homes.into_iter().flatten().flatten() {
            let home = home.path();
            for head in std::fs::read_dir(home.join(HITL_HEAD_DIR))
                .into_iter()
                .flatten()
                .flatten()
            {
                let head = head.path();
                if head.extension().is_some_and(|e| e == HEAD_EXT)
                    && let Some(id) = head.file_stem().and_then(|s| s.to_str())
                {
                    logs.insert(id.to_string(), AgentLog::Approvals);
                }
            }
            for (marker, kind) in [
                (HITL_CHANNEL_FILE, AgentLog::Approvals),
                (START_CHANNEL_FILE, AgentLog::StartNotices),
            ] {
                if let Ok(id) = std::fs::read_to_string(home.join(marker)) {
                    logs.insert(id.trim().to_string(), kind);
                }
            }
        }
        Self(logs)
    }

    /// What `channel_id` logs, or `None` when it is not an agent's log.
    pub fn get(&self, channel_id: &str) -> Option<AgentLog> {
        self.0.get(channel_id).copied()
    }

    /// Refuse `channel_id` as the target of a chat turn when it is an agent's
    /// log (#3196). For every caller that is handed an id rather than picking
    /// one from a listing, and writes to it without asking the runtime.
    pub fn refuse_chat(&self, channel_id: &str) -> anyhow::Result<()> {
        match self.get(channel_id) {
            Some(log) => anyhow::bail!(
                "channel {channel_id} is an agent's {}, not a conversation",
                log.label()
            ),
            None => Ok(()),
        }
    }
}
