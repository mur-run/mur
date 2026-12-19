//! An attended turn whose client disconnects is moved to the background.
//!
//! A transport serves one request at a time per connection, so while a turn
//! waits on an approval nothing reads that connection: a client that quits or
//! drops the socket without `tasks/cancel` or `turn/background` was noticed
//! by nobody, and a call parked at the ordinary timeout (#2770) stayed in
//! `hitl/pending` for the full [`super::parked::BACKGROUND_PARK_MAX`].
//!
//! The connection's frame queue closes once the peer is gone: the unix
//! socket closes it as soon as the peer fully hangs up
//! ([`crate::transport::hangup`]), even for an A2A v1 stream that writes
//! nothing while it waits; elsewhere a failed write does (the legacy
//! heartbeat bounds that to one interval). That is the signal watched here.
//! The turn then becomes a background turn, so its approval can still be
//! answered from `mur agent hitl approve` or the inbox, but only for
//! [`super::parked::DISCONNECTED_PARK_MAX`].

use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

use super::parked::Parking;

/// Watch `conn` for the turn `task_id`; dropping the handle stops watching.
/// Hold it for exactly the turn's lifetime.
pub fn watch(
    parking: Parking,
    conn: mpsc::Sender<Value>,
    task_id: String,
) -> AbortOnDropHandle<()> {
    AbortOnDropHandle::new(tokio::spawn(async move {
        conn.closed().await;
        if parking.client_gone(&task_id) {
            tracing::info!(
                task_id,
                "client disconnected mid-turn: moved the turn to the background"
            );
        }
    }))
}
