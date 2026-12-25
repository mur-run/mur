//! `hitl/undo` and `hitl/reviewer_trip` (reviewer spec §6, §8). Both need the
//! home's approval token, so nothing the agent spawns can call them.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use mur_common::hitl::reviewer::breaker::BreakerTrigger;
use serde::Deserialize;
use serde_json::{Value, json};

use super::hitl_shadow::check_token;
use crate::hitl::authority::ApprovalAuthority;
use crate::hitl::release_map::ReleaseMap;
use crate::hitl::store::ChannelDecisionStore;
use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};

pub struct HitlUndoHandler {
    pub store: Arc<ChannelDecisionStore>,
    pub releases: Arc<ReleaseMap>,
    pub authority: ApprovalAuthority,
}

#[derive(Deserialize)]
struct UndoParams {
    hitl_id: String,
}

#[async_trait]
impl MethodHandler for HitlUndoHandler {
    async fn handle(&self, p: Option<Value>, _c: &RequestContext) -> Result<Value, HandlerError> {
        let q: UndoParams = parse(check_token(&self.authority, p)?)?;
        let (store, open) = (self.store.clone(), self.releases.get(&q.hitl_id));
        blocking(move || {
            let release = store
                .release(&q.hitl_id)?
                .ok_or_else(|| anyhow::anyhow!("`{}` is not a reviewer release", q.hitl_id))?;
            // Asking for the undo is the evidence, whether or not the
            // checkpoint is still there to restore.
            store.trip_reviewer(
                &release.model_id,
                "",
                BreakerTrigger::UserUndo,
                Some(&q.hitl_id),
            )?;
            let Some(open) = open else {
                let turn = release.turn.as_deref().unwrap_or("<turn>");
                anyhow::bail!(
                    "that turn has ended, so its checkpoint is gone; undo the whole turn with \
                     `mur agent turn undo {} {turn}`",
                    store.agent()
                );
            };
            restore(&open.track_path, &open.snapshot_id)?;
            Ok(json!({ "restored": true }))
        })
        .await
    }
}

fn restore(track: &Path, id: &str) -> anyhow::Result<()> {
    crate::tools::guarded::open_track(track)
        .map_err(anyhow::Error::msg)?
        .restore(id)?;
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
    async fn handle(&self, p: Option<Value>, _c: &RequestContext) -> Result<Value, HandlerError> {
        let q: TripParams = parse(check_token(&self.authority, p)?)?;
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
