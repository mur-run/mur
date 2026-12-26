//! `tasks/list` — A2A v1 `ListTasks` over the in-memory task registry.
//!
//! Legacy callers keep the bare `[]` they always got: changing it would tell
//! every caller that reads an empty list as "nothing running" something new.
//! A v1 caller gets the real list in the v1 `ListTasksResponse` shape.
//!
//! The registry is in memory, holds at most `MAX_REGISTRY_ENTRIES` tasks and
//! is lost on restart, so `totalSize` counts only what this process still
//! holds. Each task is the full v1 `Task`: `historyLength` trims its
//! history and `includeArtifacts` (default off, as in v1) adds its artifacts.

use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::protocol::methods::tasks::v1_task_json;
use crate::protocol::v1_task::{V1TaskView, v1_state_name};
use crate::task_runner::{ListedTask, TaskRecord, TaskRunner};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use mur_common::WireVersion;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// v1 default page size when the caller sends none.
pub(crate) const DEFAULT_PAGE_SIZE: usize = 50;
/// v1 allows 1 to 100 tasks per page.
pub(crate) const MAX_PAGE_SIZE: usize = 100;

pub struct TasksListHandler {
    runner: Arc<TaskRunner>,
}

impl TasksListHandler {
    pub fn new(r: Arc<TaskRunner>) -> Self {
        Self { runner: r }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListParams {
    context_id: Option<String>,
    /// A v1 `TASK_STATE_*` name.
    status: Option<String>,
    page_size: Option<i64>,
    page_token: Option<String>,
    status_timestamp_after: Option<DateTime<Utc>>,
    /// v1 `historyLength`: absent is every message.
    history_length: Option<u64>,
    #[serde(default)]
    include_artifacts: bool,
}

#[async_trait]
impl MethodHandler for TasksListHandler {
    async fn handle(
        &self,
        params: Option<Value>,
        ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        if ctx.wire != WireVersion::V1 {
            return Ok(json!([]));
        }
        let p: ListParams = match params {
            Some(v) if !v.is_null() => {
                serde_json::from_value(v).map_err(|e| HandlerError::InvalidParams(e.to_string()))?
            }
            _ => ListParams::default(),
        };
        let page_size = page_size(p.page_size)?;
        // The cursor is found in the unfiltered list, so a task that has
        // since changed state (and left a `status` filter) still anchors it.
        let all = self.runner.list_records();
        let total_size = all.iter().filter(|t| matches(&p, &t.record)).count();
        let start = match p.page_token.as_deref().filter(|t| !t.is_empty()) {
            None => 0,
            Some(tok) => resume_after(&all, tok)?,
        };
        let mut rest = all[start..].iter().filter(|t| matches(&p, &t.record));
        let page: Vec<&ListedTask> = rest.by_ref().take(page_size).collect();
        let next_page_token = match page.last() {
            Some(t) if rest.next().is_some() => encode_token(&t.id),
            _ => String::new(),
        };
        let view = V1TaskView {
            history_length: p.history_length.map(|n| n as usize),
            artifacts: p.include_artifacts,
        };
        let tasks: Vec<Value> = page
            .iter()
            .map(|t| v1_task_json(&self.runner, &t.id, &t.record, t.usage.clone(), view))
            .collect();
        Ok(json!({
            "tasks": tasks,
            "nextPageToken": next_page_token,
            "pageSize": page_size,
            "totalSize": total_size,
        }))
    }
}

fn page_size(asked: Option<i64>) -> Result<usize, HandlerError> {
    match asked {
        None => Ok(DEFAULT_PAGE_SIZE),
        Some(n) if (1..=MAX_PAGE_SIZE as i64).contains(&n) => Ok(n as usize),
        Some(n) => Err(HandlerError::InvalidParams(format!(
            "pageSize {n} is outside 1..={MAX_PAGE_SIZE}"
        ))),
    }
}

fn matches(p: &ListParams, r: &TaskRecord) -> bool {
    p.context_id.as_deref().is_none_or(|c| c == r.context_id)
        && p.status
            .as_deref()
            .is_none_or(|s| s == v1_state_name(&r.state))
        && p.status_timestamp_after.is_none_or(|t| r.updated_at > t)
}

/// The token names the last task of the previous page, not an offset: an
/// offset would shift when the registry evicts its oldest entries.
fn encode_token(id: &str) -> String {
    URL_SAFE_NO_PAD.encode(id.as_bytes())
}

fn resume_after(list: &[ListedTask], token: &str) -> Result<usize, HandlerError> {
    let bad = || HandlerError::InvalidParams("invalid or expired pageToken".into());
    let id = URL_SAFE_NO_PAD
        .decode(token)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(bad)?;
    list.iter()
        .position(|t| t.id == id)
        .map(|pos| pos + 1)
        .ok_or_else(bad)
}

#[cfg(test)]
#[path = "tasks_list_tests.rs"]
mod tests;
