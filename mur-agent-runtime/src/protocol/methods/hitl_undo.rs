//! `hitl/undo` and `hitl/reviewer_trip` (reviewer spec §6, §8). Both need the
//! owner's proof, so nothing the agent spawns can call them.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use mur_common::hitl::reviewer::breaker::BreakerTrigger;
use mur_track::turn::checkpoint::CheckpointError;
use serde::Deserialize;
use serde_json::{Value, json};

use super::hitl_shadow::check_proof;
use crate::hitl::authority::ApprovalAuthority;
use crate::hitl::release_map::ReleaseMap;
use crate::hitl::store::ChannelDecisionStore;
use crate::hitl::undo_route::{UndoRoute, undo_route};
use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};

pub struct HitlUndoHandler {
    pub store: Arc<ChannelDecisionStore>,
    pub releases: Arc<ReleaseMap>,
    pub authority: ApprovalAuthority,
}

#[derive(Deserialize)]
struct UndoParams {
    hitl_id: String,
    /// Replace content written after the release.
    #[serde(default)]
    force: bool,
    /// Do nothing, and do not trip, unless the turn is still open. For a
    /// caller whose list may be out of date (the Hub).
    #[serde(default)]
    open_only: bool,
}

#[async_trait]
impl MethodHandler for HitlUndoHandler {
    async fn handle(&self, p: Option<Value>, c: &RequestContext) -> Result<Value, HandlerError> {
        let q: UndoParams = parse(check_proof(&self.authority, p, c)?)?;
        let (store, open) = (self.store.clone(), self.releases.get(&q.hitl_id));
        blocking(move || {
            let release = store
                .release(&q.hitl_id)?
                .ok_or_else(|| anyhow::anyhow!("`{}` is not a reviewer release", q.hitl_id))?;
            if q.open_only && open.is_none() {
                anyhow::bail!("{}", mur_common::hitl::UNDO_NOT_OPEN);
            }
            // Asking for the undo is the evidence, whether or not the
            // checkpoint is still there to restore.
            store.trip_reviewer(
                &release.model_id,
                "",
                BreakerTrigger::UserUndo,
                Some(&q.hitl_id),
            )?;
            let Some(open) = open else {
                match undo_route(&store.agent_home(), &q.hitl_id, &release) {
                    r @ UndoRoute::Turn(_) => anyhow::bail!(
                        "that turn has ended; undo the whole turn with `{}`",
                        r.command(store.agent(), &q.hitl_id).unwrap_or_default()
                    ),
                    r => anyhow::bail!(
                        "that turn has ended and cannot be undone: {}",
                        r.note()
                            .unwrap_or_else(|| "this runtime no longer has it open".into())
                    ),
                }
            };
            restore(&open.track_path, &open.snapshot_id, q.force).map_err(|e| match e
                .downcast_ref::<CheckpointError>(
            ) {
                Some(CheckpointError::Changed(_)) => anyhow::anyhow!(
                    "nothing was restored, because files were {e}. To replace them with the \
                         deleted ones, run `mur agent hitl {} undo {} --force`. The reviewer is \
                         now off either way",
                    store.agent(),
                    q.hitl_id
                ),
                _ => e,
            })?;
            Ok(json!({ "restored": true }))
        })
        .await
    }
}

fn restore(track: &Path, id: &str, force: bool) -> anyhow::Result<()> {
    crate::tools::guarded::open_track(track)
        .map_err(anyhow::Error::msg)?
        .restore(id, force)?;
    Ok(())
}

pub struct HitlReviewerTripHandler {
    pub store: Arc<ChannelDecisionStore>,
    pub authority: ApprovalAuthority,
}

#[derive(Deserialize)]
struct TripParams {
    model_id: String,
    #[serde(default)]
    session_id: String,
    trigger: BreakerTrigger,
    #[serde(default)]
    hitl_id: Option<String>,
}

#[async_trait]
impl MethodHandler for HitlReviewerTripHandler {
    async fn handle(&self, p: Option<Value>, c: &RequestContext) -> Result<Value, HandlerError> {
        let q: TripParams = parse(check_proof(&self.authority, p, c)?)?;
        let store = self.store.clone();
        blocking(move || {
            store.trip_reviewer(&q.model_id, &q.session_id, q.trigger, q.hitl_id.as_deref())?;
            Ok(json!({ "recorded": true }))
        })
        .await
    }
}

fn parse<T: serde::de::DeserializeOwned>(p: Value) -> Result<T, HandlerError> {
    serde_json::from_value(p).map_err(|e| HandlerError::InvalidParams(e.to_string()))
}

async fn blocking(
    f: impl FnOnce() -> anyhow::Result<Value> + Send + 'static,
) -> Result<Value, HandlerError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| HandlerError::Internal(e.to_string()))?
        .map_err(|e| HandlerError::Internal(format!("{e:#}")))
}
