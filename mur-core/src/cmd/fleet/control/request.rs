//! The pause sentinel's request record: who asked to pause which run, and how.

use std::path::Path;

use super::paused_path;

/// The `mode:` value a `pause --now` sentinel carries.
pub(crate) const PAUSE_NOW_MODE: &str = "now";

/// One `pause` request as the sentinel records it. `request_id` is a fresh
/// nonce per `pause` call, so two requests for the same run are still told
/// apart; a sentinel written before it existed carries none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseRequest {
    pub run_id: String,
    pub request_id: Option<String>,
    /// `pause --now` (#2492): cancel the member turns in flight instead of
    /// waiting them out. A sentinel without the `mode:` line is graceful.
    pub now: bool,
}

/// The pause request the sentinel holds, if it exists and parses.
pub fn pause_request(mur_home: &Path, name: &str) -> Option<PauseRequest> {
    let text = std::fs::read_to_string(paused_path(mur_home, name)).ok()?;
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .map(|v| v.trim().to_string())
    };
    let run_id = field("run_id:")
        // The id becomes a path segment under the fleet's tree.
        .filter(|v| mur_common::paths::is_single_segment(v))?;
    Some(PauseRequest {
        run_id,
        request_id: field("request_id:"),
        now: field("mode:").as_deref() == Some(PAUSE_NOW_MODE),
    })
}

/// The `run_id` the pause sentinel targets, if the sentinel exists and parses.
pub fn paused_run_id(mur_home: &Path, name: &str) -> Option<String> {
    pause_request(mur_home, name).map(|r| r.run_id)
}
