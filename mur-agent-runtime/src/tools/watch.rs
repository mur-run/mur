//! Built-in co-watching tools (#3103); the loop they control is [`crate::watch`].
//!
//! Built in rather than MCP because a comment must reach the conversation that
//! asked for it, and only the runtime knows which one that is.

use std::sync::Arc;
use std::time::Duration;

use super::{ToolError, ToolExecutor, ToolOutput};
use crate::llm::ToolDef;
use crate::watch::{CoWatch, DEFAULT_INTERVAL, MAX_INTERVAL, MIN_INTERVAL, is_language_tag};

pub const WATCH_START: &str = "watch_start";
pub const WATCH_STOP: &str = "watch_stop";
pub const WATCH_MUTE: &str = "watch_mute";
pub const WATCH_STATUS: &str = "watch_status";

/// Quieting or reading a session must never wait for an approval. Starting one
/// keeps the default: it begins capturing frames.
pub fn needs_no_approval(name: &str) -> bool {
    matches!(name, WATCH_STOP | WATCH_MUTE | WATCH_STATUS)
}

/// The tools an agent gets. Without the VLC grant there is only
/// `watch_start`, which says how to get it.
pub fn tools(watch: &Arc<CoWatch>, vlc_granted: bool) -> Vec<Arc<dyn ToolExecutor>> {
    let mut out: Vec<Arc<dyn ToolExecutor>> = vec![Arc::new(WatchStart(watch.clone()))];
    if vlc_granted {
        out.push(Arc::new(WatchStop(watch.clone())));
        out.push(Arc::new(WatchMute(watch.clone())));
        out.push(Arc::new(WatchStatus(watch.clone())));
    }
    out
}

fn def(name: &str, description: &str, properties: serde_json::Value) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: description.into(),
        input_schema: serde_json::json!({ "type": "object", "properties": properties }),
    }
}

struct WatchStart(Arc<CoWatch>);
struct WatchStop(Arc<CoWatch>);
struct WatchMute(Arc<CoWatch>);
struct WatchStatus(Arc<CoWatch>);

#[async_trait::async_trait]
impl ToolExecutor for WatchStart {
    fn name(&self) -> &str {
        WATCH_START
    }

    fn def(&self) -> ToolDef {
        def(
            WATCH_START,
            "Watch the video open in VLC together with the user: when the scene changes, a \
             short comment from the local model appears in this conversation. Call only when \
             the user asks to watch together. Call again to unmute or change the interval.",
            serde_json::json!({
                "interval_secs": {
                    "type": "integer",
                    "minimum": MIN_INTERVAL.as_secs(),
                    "maximum": MAX_INTERVAL.as_secs(),
                    "description": format!(
                        "Shortest time between two comments (default {})",
                        DEFAULT_INTERVAL.as_secs()
                    )
                },
                "language": {
                    "type": "string",
                    "description": "BCP-47 tag of the language the user is chatting in, \
                                    e.g. en, ja or zh-TW; comments are written in it"
                }
            }),
        )
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let channel = crate::task_runner::origin_channel::current().ok_or_else(|| {
            ToolError::Execution(
                "co-watching needs a chat conversation to comment in, and this turn has none \
                 (one-off sends and agents that run on an external CLI are not supported)"
                    .into(),
            )
        })?;
        let interval = match input.get("interval_secs") {
            None | Some(serde_json::Value::Null) => DEFAULT_INTERVAL,
            Some(v) => Duration::from_secs(v.as_u64().ok_or_else(|| {
                ToolError::InvalidInput("`interval_secs` must be a whole number".into())
            })?),
        };
        let language = match input.get("language") {
            None | Some(serde_json::Value::Null) => self
                .0
                .state
                .language_in(&channel)
                .unwrap_or_else(|| self.0.default_language()),
            // It goes into the model's prompt, so only a tag is accepted.
            Some(v) => v
                .as_str()
                .map(str::trim)
                .filter(|t| is_language_tag(t))
                .ok_or_else(|| {
                    ToolError::InvalidInput(
                        "`language` must be a BCP-47 tag such as `en` or `zh-TW`".into(),
                    )
                })?
                .to_owned(),
        };
        self.0.world.check().await.map_err(ToolError::Execution)?;
        self.0.state.start(channel, interval, language);
        let secs = self.0.state.status().interval_secs.unwrap_or_default();
        Ok(format!(
            "Watching. Comments appear in this conversation when the scene changes, at least \
             {secs} seconds apart. The local model is loading, so the first one can take a \
             minute or more. Tell the user both things in their language, and that asking you \
             to be quiet mutes the comments."
        )
        .into())
    }
}

#[async_trait::async_trait]
impl ToolExecutor for WatchStop {
    fn name(&self) -> &str {
        WATCH_STOP
    }

    fn def(&self) -> ToolDef {
        def(
            WATCH_STOP,
            "End the co-watching session.",
            serde_json::json!({}),
        )
    }

    async fn execute(&self, _: serde_json::Value) -> Result<ToolOutput, ToolError> {
        self.0.state.stop();
        Ok("Co-watching has ended.".to_string().into())
    }
}

#[async_trait::async_trait]
impl ToolExecutor for WatchMute {
    fn name(&self) -> &str {
        WATCH_MUTE
    }

    fn def(&self) -> ToolDef {
        def(
            WATCH_MUTE,
            "Silence co-watching comments at once, when the user asks for quiet in any \
             language, e.g. 「噓」 or \"shh\".",
            serde_json::json!({}),
        )
    }

    async fn execute(&self, _: serde_json::Value) -> Result<ToolOutput, ToolError> {
        self.0.state.mute();
        Ok("Muted. `watch_start` turns comments back on."
            .to_string()
            .into())
    }
}

#[async_trait::async_trait]
impl ToolExecutor for WatchStatus {
    fn name(&self) -> &str {
        WATCH_STATUS
    }

    fn def(&self) -> ToolDef {
        def(
            WATCH_STATUS,
            "Whether co-watching is on, muted, and how far apart comments are.",
            serde_json::json!({}),
        )
    }

    async fn execute(&self, _: serde_json::Value) -> Result<ToolOutput, ToolError> {
        serde_json::to_string(&self.0.state.status())
            .map(Into::into)
            .map_err(|e| ToolError::Execution(e.to_string()))
    }
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
