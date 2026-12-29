//! Reviewer spec §4.3 / §6 / §7: what stands between a reviewer's `allow` and
//! the call running. Right before execution the paths are resolved again, a
//! checkpoint is taken, and the signed release row is written. Any failure
//! voids the release and the call goes to the human as a new request.

use std::collections::HashMap;
use std::path::Path;

use mur_common::hitl::HitlResponse;
use mur_common::hitl::reviewer::{Eligibility, TrackRoot, classify_eligibility, operand_cwd};
use mur_common::hitl::surface::REVIEWER_SURFACE;
use mur_common::hitl::tool_tier::classify;
use mur_track::TurnTrack;
use serde_json::Value;

use super::GuardedToolCall;
use crate::hitl::batch::{BatchGate, pending};
use crate::hitl::release_map::ReleaseEntry;
use crate::hitl::{HitlDecision, ReviewerRelease};
use crate::llm::ToolCallResult;

/// Sent once a reviewer release is in force: the checkpoint exists and the
/// signed row is written, so `hitl undo <hitl_id>` works from here on. The
/// reviewer's answer being accepted is earlier and proves neither.
pub const REVIEWER_RELEASED_METHOD: &str = "tool/reviewer_released";

impl GuardedToolCall {
    /// `decision` unchanged unless it is a reviewer release. A release that
    /// passes comes back as an allow; one that does not is asked again.
    pub(super) async fn settle_release(
        &self,
        task_id: &str,
        call: &ToolCallResult,
        mut decision: HitlDecision,
    ) -> HitlDecision {
        let Some(release) = decision.release.take() else {
            return decision;
        };
        let hitl_id = release.hitl_id.clone();
        match self.honour(task_id, call, *release).await {
            Ok(()) => {
                self.announce_release(task_id, call, &hitl_id).await;
                decision
            }
            Err(why) => {
                tracing::warn!(task_id, %why, "reviewer release void; asking a human");
                self.ask_again(task_id, call).await
            }
        }
    }

    /// Where this turn's approval traffic goes; `None` = nobody to tell.
    async fn approval_sink(&self, task_id: &str) -> Option<tokio::sync::mpsc::Sender<Value>> {
        match self.approval_sinks.lock().await.get(task_id) {
            Some((tx, true)) => Some(tx.clone()),
            Some((_, false)) => None,
            None => self.notifier.clone(),
        }
    }

    async fn announce_release(&self, task_id: &str, call: &ToolCallResult, hitl_id: &str) {
        let Some(sink) = self.approval_sink(task_id).await else {
            return;
        };
        let label = mur_common::hitl::label::decision_label(&call.tool_name, &call.input);
        let _ = sink
            .send(serde_json::json!({
                "jsonrpc": "2.0",
                "method": REVIEWER_RELEASED_METHOD,
                "params": { "task_id": task_id, "hitl_id": hitl_id, "label": label },
            }))
            .await;
    }

    async fn honour(
        &self,
        task_id: &str,
        call: &ToolCallResult,
        r: ReviewerRelease,
    ) -> Result<(), String> {
        // Another call of this response may have been refused since.
        if self.denial_ledger.reviewer_held(task_id) {
            return Err("a person refused a call in this conversation".into());
        }
        let root = self
            .track_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task_id)
            .cloned()
            .ok_or("the turn's track is closed")?;
        if root != r.call.track_root {
            return Err("the turn's track changed".into());
        }
        let turn_cwd = self
            .session_cwd
            .as_ref()
            .map(|c| c.for_turn(task_id))
            .unwrap_or_else(|| root.clone());
        if operand_cwd(&call.input, &turn_cwd) != r.call.cwd {
            return Err("the working directory changed".into());
        }
        let store = self.release_store.clone().ok_or("no release log")?;
        let (call, turn) = (call.clone(), task_id.to_string());
        let (hitl_id, entry) = tokio::task::spawn_blocking(move || {
            // Unverifiable reads as tripped: a trip must not be lost with the log.
            if store.reviewer_tripped(&r.verdict.model_id).unwrap_or(true) {
                return Err("the reviewer's circuit breaker has tripped".to_string());
            }
            let paths = recheck(&call, &root, &turn_cwd)?;
            if paths != r.call.paths {
                return Err("the paths resolve differently now".to_string());
            }
            let snapshot_id = open_track(&root)?
                .checkpoint(&r.hitl_id, &paths, r.cap_bytes)
                .map_err(|e| e.to_string())?;
            let mut verdict = r.verdict;
            verdict.snapshot_id = Some(snapshot_id.clone());
            verdict.turn = Some(turn.clone());
            verdict.set_track(&root);
            store
                .record_review_checked(&HitlResponse {
                    hitl_id: r.hitl_id.clone(),
                    action_hash: r.action_hash,
                    allow: true,
                    reason: verdict.reason.clone(),
                    surface: REVIEWER_SURFACE.into(),
                    issued_at: Some(chrono::Utc::now()),
                    label: Some(mur_common::hitl::label::decision_label(
                        &call.tool_name,
                        &call.input,
                    )),
                    reviewer_verdict: Some(verdict),
                })
                .map_err(|e| format!("release not recorded: {e:#}"))?;
            Ok((
                r.hitl_id,
                ReleaseEntry {
                    turn,
                    track_path: root,
                    snapshot_id,
                },
            ))
        })
        .await
        .map_err(|e| e.to_string())??;
        self.releases.record(&hitl_id, entry);
        Ok(())
    }

    /// A new request for one call, off the reviewer's path. A no to it counts
    /// like any other, and so does stopping the turn while it waits.
    async fn ask_again(&self, task_id: &str, call: &ToolCallResult) -> HitlDecision {
        // The reviewer never gets a raised call, so there is no tier to carry.
        let (calls, tiers) = (std::slice::from_ref(call), HashMap::new());
        let ask = self.ask_person(task_id, call);
        let out = self.or_record(task_id, calls, &tiers, &tiers, ask).await;
        self.arm_denial_escalation(task_id, calls, &tiers, &tiers, &out);
        self.arm_reviewer_hold(task_id, &out);
        out.into_values()
            .next()
            .unwrap_or_else(|| refused("no approval decision for this call"))
    }

    /// Nothing remembered answers it: the void release was not a decision.
    async fn ask_person(
        &self,
        task_id: &str,
        call: &ToolCallResult,
    ) -> HashMap<String, HitlDecision> {
        let sink = self.approval_sink(task_id).await;
        let (Some(approvals), Some(notifier)) = (&self.pending_approvals, &sink) else {
            let d = refused("no approval channel available");
            return HashMap::from([(call.call_id.clone(), d)]);
        };
        let p = pending(
            &self.agent_name,
            uuid::Uuid::now_v7().to_string(),
            call,
            crate::task_runner::approval_risk(
                &self.tools_policy,
                &call.tool_name,
                Some(&call.input),
            ),
            Default::default(),
        );
        let gate = BatchGate {
            task_id,
            timeout: std::time::Duration::from_secs(self.hitl_timeout_secs as u64),
            approvals,
            notifier,
            store: self.decision_store.as_ref(),
            shim_trust: self.shim_trust.as_ref(),
            remember: !self.one_shot_approvals.lock().await.contains(task_id),
            parking: None,
            background_watch: Some(&self.parking),
            reviewer_registry: None,
        };
        self.ask_parked(task_id, &gate, vec![p]).await
    }
}

fn refused(why: &str) -> HitlDecision {
    HitlDecision {
        allow: false,
        reason: Some(why.into()),
        surface: None,
        awaiting_human: false,
        refusal_code: None,
        release: None,
    }
}

/// The same check the gate made, against the disk as it is now.
fn recheck(
    call: &ToolCallResult,
    root: &Path,
    cwd: &Path,
) -> Result<Vec<std::path::PathBuf>, String> {
    let tier = classify(&call.tool_name, Some(&call.input));
    let track = TrackRoot {
        root,
        cwd,
        skip_dirs: mur_track::turn::SKIP_DIRS,
        is_cache_dir: mur_track::turn::is_cache_dir,
    };
    match classify_eligibility(&call.tool_name, &call.input, tier, tier, Some(&track)) {
        Eligibility::Eligible(p) => Ok(p),
        Eligibility::NotEligible(r) => Err(format!("no longer eligible: {}", r.code())),
        Eligibility::OutOfScope => Err("no longer eligible".into()),
    }
}

/// The track at `<project>/.worktrees/<name>`.
pub(crate) fn open_track(root: &Path) -> Result<TurnTrack, String> {
    let name = root.file_name().and_then(|n| n.to_str());
    let project = root.parent().and_then(Path::parent);
    let (Some(name), Some(project)) = (name, project) else {
        return Err("not a turn track path".into());
    };
    TurnTrack::open(project, name).map_err(|e| format!("{e:#}"))
}
