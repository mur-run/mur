//! Reviewer spec §4.3 / §6 / §7 at the execution point: a release runs only
//! after the recheck and the checkpoint, and a void one is asked again.

use super::reviewer_wire::{INSIDE, Wire, bash, wire};
use super::*;
use crate::hitl::reviewer_registry::ReviewerRegistry;
use crate::hitl::store::{ChannelDecisionStore, DecisionStore};
use crate::hitl::{HitlDecision, ReviewerRelease};
use crate::tools::guarded::release::REVIEWER_RELEASED_METHOD;
use mur_common::agent::ToolPolicy;
use mur_common::channel::{ChannelEvent, EventKind};
use mur_common::hitl::reviewer::{BlastRadius, Decision, ReviewerVerdict};
use mur_common::hitl::surface::{CLI_SURFACE, REVIEWER_SURFACE};

const CAP: u64 = 1 << 20;

struct Rig {
    w: Wire,
    home: tempfile::TempDir,
    store: Arc<ChannelDecisionStore>,
    registry: Arc<ReviewerRegistry>,
    cap: u64,
}

async fn rig(cap: u64) -> Rig {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(ChannelDecisionStore::new(
        home.path().to_path_buf(),
        "qa".into(),
        Arc::new(mur_common::identity::AgentIdentity::generate()),
        0,
    ));
    let registry = Arc::new(ReviewerRegistry::default());
    let w = wire(ToolPolicy::Allow, |r| {
        r.with_reviewer_registry(registry.clone())
            .with_decision_store(store.clone())
    });
    w.runner.set_release_store(store.clone());
    w.begin("t1", None, true).await;
    Rig {
        w,
        home,
        store,
        registry,
        cap,
    }
}

impl Rig {
    fn track(&self) -> std::path::PathBuf {
        self.w.runner.track_roots.lock().unwrap()["t1"].clone()
    }

    /// Gate `INSIDE`, the reviewer answering; returns the undecided release.
    async fn released(&mut self) -> (String, HitlDecision) {
        let (pa, registry, cap_bytes) = (self.w.pa.clone(), self.registry.clone(), self.cap);
        let reviewer = tokio::spawn(async move {
            loop {
                let id = pa.lock().await.keys().next().cloned();
                if let Some(id) = id
                    && let Some((action_hash, call)) = registry.take_eligible(&id)
                {
                    let tx = pa.lock().await.remove(&id).unwrap();
                    let _ = tx.send(HitlDecision {
                        allow: true,
                        reason: None,
                        surface: Some(REVIEWER_SURFACE.into()),
                        awaiting_human: false,
                        refusal_code: None,
                        release: Some(Box::new(ReviewerRelease {
                            hitl_id: id.clone(),
                            action_hash,
                            call,
                            cap_bytes,
                            verdict: ReviewerVerdict {
                                model_id: "m".into(),
                                decision: Decision::Allow,
                                reason: "asked".into(),
                                blast_radius: BlastRadius::TurnTrack,
                                snapshot_id: None,
                                track: None,
                                turn: None,
                                latency_ms: 1,
                            },
                        })),
                    });
                    return id;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        });
        let (mut out, _) = self
            .w
            .runner
            .gate_response("t1", &[bash("c1", INSIDE)])
            .await;
        let id = reviewer.await.unwrap();
        self.w.rx.try_recv().expect("the first prompt");
        (id, out.remove("c1").unwrap())
    }

    /// Run the call; a human denies anything asked again.
    async fn run(&self, d: HitlDecision) -> Result<crate::llm::ToolResultEntry, TaskError> {
        let pa = self.w.pa.clone();
        let human = tokio::spawn(async move {
            loop {
                let mut g = pa.lock().await;
                let ids: Vec<String> = g.keys().cloned().collect();
                for tx in ids.iter().filter_map(|k| g.remove(k)) {
                    let _ = tx.send(HitlDecision {
                        allow: false,
                        reason: None,
                        surface: Some(CLI_SURFACE.into()),
                        awaiting_human: false,
                        refusal_code: None,
                        release: None,
                    });
                }
                drop(g);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        });
        let r = self
            .w
            .runner
            .handle_tool_call("t1", &bash("c1", INSIDE), Some(d), None)
            .await;
        human.abort();
        r
    }

    fn rows(&self) -> Vec<ChannelEvent> {
        let marker = self
            .home
            .path()
            .join("agents/qa")
            .join(mur_common::agent::HITL_CHANNEL_FILE);
        let Ok(id) = std::fs::read_to_string(marker) else {
            return Vec::new();
        };
        let svc = mur_channel::ChannelService::open(self.home.path()).unwrap();
        svc.load_events(id.trim())
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == EventKind::HitlResponse)
            .collect()
    }
}

#[tokio::test]
async fn a_release_checkpoints_then_runs_and_writes_one_row() {
    let mut r = rig(CAP).await;
    let (id, d) = r.released().await;
    assert!(r.rows().is_empty(), "nothing is written before execution");
    assert!(r.w.rx.try_recv().is_err(), "nor announced");
    let hash = d.release.as_ref().unwrap().action_hash.clone();
    r.run(d).await.expect("the released call runs");
    let note = r.w.rx.try_recv().expect("announced once in force");
    assert_eq!(note["method"], REVIEWER_RELEASED_METHOD);
    assert_eq!(note["params"]["hitl_id"], serde_json::json!(id));
    assert_eq!(note["params"]["task_id"], "t1");

    let rows = r.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].idempotency_key, Some(format!("hitl-review:{id}")));
    assert_eq!(rows[0].payload["reviewer_verdict"]["snapshot_id"], id);
    let logged = r.store.release(&id).unwrap().unwrap();
    assert_eq!(logged.track_path(), Some(r.track()));
    assert_eq!(r.store.lookup(&hash).await, None, "never remembered");

    let entry = r.w.runner.releases().get(&id).expect("undo can find it");
    let file = r.track().join("build/out/a.o");
    std::fs::remove_file(&file).unwrap();
    let project = r.track().parent().unwrap().parent().unwrap().to_path_buf();
    let name = r.track().file_name().unwrap().to_str().unwrap().to_string();
    mur_track::TurnTrack::open(&project, &name)
        .unwrap()
        .restore(&entry.snapshot_id, false)
        .unwrap();
    assert_eq!(std::fs::read_to_string(file).unwrap(), "obj");
}

/// An earlier call of the batch swaps the target for a symlink.
#[cfg(unix)]
#[tokio::test]
async fn a_path_that_became_a_symlink_goes_to_the_human() {
    let mut r = rig(CAP).await;
    let (id, d) = r.released().await;
    let out = r.track().join("build/out");
    std::fs::rename(&out, r.track().join("moved")).unwrap();
    std::os::unix::fs::symlink(r.track().join("moved"), &out).unwrap();
    r.run(d).await.expect_err("the human denied it");
    let again = r.w.rx.try_recv().expect("asked again");
    assert_eq!(
        again["method"], "tool/approval_needed",
        "a void release is never announced"
    );
    assert_ne!(
        again["params"]["calls"][0]["hitl_id"],
        serde_json::json!(id)
    );
    assert!(
        again["params"]["calls"][0]
            .get("reviewer_eligible")
            .is_none()
    );
    assert!(r.w.runner.releases().get(&id).is_none());
    assert!(r.rows().iter().all(|e| e.payload["surface"] == CLI_SURFACE));
}

#[tokio::test]
async fn over_the_cap_goes_to_the_human() {
    let mut r = rig(1).await;
    let (id, d) = r.released().await;
    r.run(d).await.expect_err("the human denied it");
    assert!(r.w.rx.try_recv().is_ok(), "asked again");
    assert!(r.w.runner.releases().get(&id).is_none());
    let open = r.w.runner.denial_ledger.open("t1");
    assert!(open.iter().any(|r| r.lifts_others), "that no counts");
    assert!(r.w.runner.denial_ledger.reviewer_held("t1"));
}

/// A no to another call of the response came after the reviewer's yes.
#[tokio::test]
async fn a_no_to_another_call_goes_to_the_human() {
    let mut r = rig(CAP).await;
    let (id, d) = r.released().await;
    r.w.runner.denial_ledger.hold_reviewer("t1");
    r.run(d).await.expect_err("the human denied it");
    assert!(r.w.rx.try_recv().is_ok(), "asked again");
    assert!(r.w.runner.releases().get(&id).is_none());
}

/// Stopping the turn while it asks again is a no as well.
#[tokio::test]
async fn stopping_a_turn_that_asks_again_counts_as_a_no() {
    let mut r = rig(1).await;
    let (_, d) = r.released().await;
    let call = bash("c1", INSIDE);
    let asking = r.w.runner.handle_tool_call("t1", &call, Some(d), None);
    tokio::select! {
        out = asking => panic!("nobody answered: {out:?}"),
        asked = r.w.rx.recv() => assert!(asked.is_some()),
    }
    assert_eq!(r.w.runner.denial_ledger.open("t1").len(), 1);
    assert!(r.w.runner.denial_ledger.reviewer_held("t1"));
}

/// Once the turn is over only the turn undo is left, and it skips this file.
#[tokio::test]
async fn a_file_the_turn_undo_would_skip_goes_to_the_human() {
    let mut r = rig(CAP).await;
    let project = r.track().parent().unwrap().parent().unwrap().to_path_buf();
    let key = "-----BEGIN RSA PRIVATE KEY-----\nabc\n";
    for root in [project, r.track()] {
        std::fs::write(root.join("build/out/a.o"), key).unwrap();
    }
    let (id, d) = r.released().await;
    r.run(d).await.expect_err("the human denied it");
    let again = r.w.rx.try_recv().expect("asked again");
    assert_eq!(again["method"], "tool/approval_needed");
    assert!(r.w.runner.releases().get(&id).is_none());
    assert!(r.rows().iter().all(|e| e.payload["surface"] == CLI_SURFACE));
}

#[tokio::test]
async fn a_closed_track_voids_the_release() {
    let mut r = rig(CAP).await;
    let (_, d) = r.released().await;
    r.w.runner.track_roots.lock().unwrap().clear();
    r.run(d).await.expect_err("the human denied it");
    assert!(r.w.rx.try_recv().is_ok(), "asked again");
}

/// `hitl/undo` through the real handler: it restores while the turn is open,
/// trips the breaker, and points at the turn undo once the track is gone.
#[tokio::test]
async fn undo_restores_trips_and_then_names_the_turn_undo() {
    use crate::hitl::authority::{AnswerProof, ApprovalAuthority};
    use crate::protocol::a2a_server::{MethodHandler, RequestContext};
    use crate::protocol::methods::hitl_undo::HitlUndoHandler;
    let mut r = rig(CAP).await;
    let (id, d) = r.released().await;
    r.run(d).await.expect("the released call runs");
    let file = r.track().join("build/out/a.o");
    std::fs::remove_file(&file).unwrap();
    let h = HitlUndoHandler {
        store: r.store.clone(),
        releases: r.w.runner.releases(),
        authority: ApprovalAuthority::new(Some("tok".into()), true),
    };
    let undo = |id: &str, answer_proof: AnswerProof| {
        let p = serde_json::json!({ "hitl_id": id });
        let ctx = RequestContext {
            answer_proof,
            ..RequestContext::none()
        };
        let h = &h;
        async move { h.handle(Some(p), &ctx).await }
    };
    let (missing, valid) = (AnswerProof::Missing, AnswerProof::Valid);
    let open_only = |id: &str| {
        let p = serde_json::json!({ "hitl_id": id, "open_only": true });
        let ctx = RequestContext {
            answer_proof: AnswerProof::Valid,
            ..RequestContext::none()
        };
        let h = &h;
        async move { h.handle(Some(p), &ctx).await }
    };
    // The turn ended after the Hub looked: nothing happens, no trip either.
    let entry = h.releases.get(&id).unwrap();
    h.releases.drop_turn("t1");
    let e = format!("{:?}", open_only(&id).await.unwrap_err());
    assert!(e.contains(mur_common::hitl::UNDO_NOT_OPEN), "{e}");
    assert!(!r.store.reviewer_tripped("m").unwrap());
    h.releases.record(&id, entry);
    assert!(undo(&id, missing).await.is_err(), "needs the owner's proof");
    assert!(undo("nope", valid).await.is_err(), "unknown id is an error");
    assert!(!r.store.reviewer_tripped("m").unwrap());
    undo(&id, valid).await.expect("restored");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "obj");
    assert!(r.store.reviewer_tripped("m").unwrap());

    // Written since: kept, and named, until the owner says to replace it.
    std::fs::write(&file, "newer").unwrap();
    let e = format!("{:?}", undo(&id, valid).await.unwrap_err());
    assert!(e.contains("a.o") && e.contains("--force"), "{e}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "newer");
    let forced = serde_json::json!({ "hitl_id": id, "force": true });
    let ctx = RequestContext {
        answer_proof: valid,
        ..RequestContext::none()
    };
    h.handle(Some(forced), &ctx).await.expect("forced");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "obj");

    // The turn is over and its undo could not be saved: no undo is named.
    r.w.runner.releases().drop_turn("t1");
    let track = crate::tools::guarded::open_track(&r.track()).unwrap();
    track.release().unwrap();
    let e = format!("{:?}", undo(&id, valid).await.unwrap_err());
    assert!(e.contains("not applied to the project"), "{e}");
    assert!(!e.contains("mur agent turn undo"), "{e}");

    mur_track::UndoStore::new(&r.home.path().join("agents/qa"))
        .snapshot("t1", track.project(), track.path(), &[])
        .unwrap();
    let e = format!("{:?}", undo(&id, valid).await.unwrap_err());
    assert!(e.contains("mur agent turn undo qa t1"), "{e}");

    // Tripped: the next release is void and asked again.
    let (_, d) = r.released().await;
    r.run(d).await.expect_err("the human denied it");
    assert!(r.w.rx.try_recv().is_ok(), "asked again");
}
