//! `turn/queued`: a channel turn waits for an earlier one in its conversation.
//!
//! Heartbeats already flow during that wait, so without this a client cannot
//! tell a turn that has not started from one whose model is thinking. Sent
//! only to the connection watching the turn, and only when it really waits:
//! `queued: true` when the wait begins, `queued: false` when it is over.
//! A client that does not know the method ignores it.

use serde_json::{Value, json};

pub const TURN_QUEUED_METHOD: &str = "turn/queued";

pub(crate) fn frame(task_id: &str, queued: bool) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": TURN_QUEUED_METHOD,
        "params": { "task_id": task_id, "queued": queued },
    })
}
