//! #2612: an iteration that stops on a deferred approval still charges what it
//! cost. The approval break used to sit above the accounting, so a blocked
//! iteration's spend never reached the returned total or `progress.spend_usd`.

use super::*;
use crate::cmd::fleet::control;
use crate::cmd::fleet::loop_run::checkpoint::{CHECKPOINT_SCHEMA, Checkpoint};
use mur_common::fleet::Fleet;
use mur_common::skill::manifest::ProcedureStep;

const RUN: &str = "blocked-run";
const FROZEN_SPEND: f64 = 0.25;

fn fleet() -> Fleet {
    Fleet {
        name: "dev".into(),
        display_name: String::new(),
        goal: "g".into(),
        router: None,
        members: vec!["pm".into()],
        team_id: None,
        channel_id: "fleet-dev".into(),
        procedure: vec![],
        rules: vec![],
        skills: vec![],
        loop_cfg: None,
        parallel: None,
        hitl: None,
        requires_programs: vec![],
        limits: None,
        needs: vec![],
    }
}

/// A paused run whose stored plan is one local step that needs a human. On
/// resume the gate parks it (`defer`), so the iteration ends blocked.
fn blocked_home() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    // The router signs the HITL request the gate writes; under
    // MUR_CHANNEL_REQUIRE_SIG an unsigned one is refused (#2145).
    let router_home = home.join("agents").join("mur");
    std::fs::create_dir_all(&router_home).unwrap();
    mur_common::identity::AgentIdentity::generate()
        .save(&router_home)
        .unwrap();
    store::save_fleet(home, &fleet()).unwrap();
    mur_channel::ChannelService::open(home)
        .unwrap()
        .create_for_fleet(
            "dev",
            "mur",
            &["pm".into()],
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();
    std::fs::write(
        control::paused_path(home, "dev"),
        format!("run_id: {RUN}\nrequested_at: t\n"),
    )
    .unwrap();
    checkpoint::save(
        home,
        &Checkpoint {
            schema: CHECKPOINT_SCHEMA,
            run_id: RUN.into(),
            iteration_run_id: format!("{RUN}-0"),
            fleet: "dev".into(),
            iteration: 0,
            spent_usd: FROZEN_SPEND,
            active_elapsed_ms: 0,
            stuck_elapsed_ms: 0,
            start_seq: 0,
            job_id: None,
            goal_override: None,
            deadline_ms: 600_000,
            stuck_ms: None,
            cost_usd: None,
            hitl_unanswered: "defer".into(),
            target_cwd: None,
            procedure: vec![ProcedureStep {
                id: Some("s0".into()),
                description: "wipe the scratch dir".into(),
                command: Some("true".into()),
                risk: Some(mur_common::hitl::RiskTier::Destructive),
                ..Default::default()
            }],
            paused_at: "2026-10-22T00:00:00Z".into(),
            binary_version: "test".into(),
        },
    )
    .unwrap();
    let now = chrono::Utc::now();
    crate::run_status::store::save(
        home,
        &crate::run_status::RunState {
            schema: crate::run_status::RUN_SCHEMA,
            run_id: RUN.into(),
            channel_id: Some("fleet-dev".into()),
            kind: crate::run_status::RunKind::Fleet,
            label: "fleet dev loop".into(),
            pid: 1,
            started_at: now,
            last_heartbeat_at: Some(now),
            state: crate::run_status::State::Paused,
            steps: vec![],
            blocked_on: None,
            binary_version: "test".into(),
            build_sha: String::new(),
        },
    )
    .unwrap();
    tmp
}

#[tokio::test]
async fn a_blocked_iteration_still_charges_its_cost() {
    let tmp = blocked_home();
    let home = tmp.path();
    let cp = resume::admit(home, "dev").expect("resumable");
    let from = resume::resume_from(&cp, None, true).unwrap();

    let (stop, _, spent) = run_guarded_from(home, "dev", None, None, Some(from))
        .await
        .unwrap();

    assert_eq!(stop, LoopStop::AwaitingApproval, "the gate parked the step");
    assert!(
        spent > FROZEN_SPEND,
        "the blocked iteration's cost must reach the returned total: ${spent}"
    );
    let (p, _) = crate::cmd::fleet::progress::load(home, "dev").expect("progress written");
    assert!(
        (p.spend_usd - spent).abs() < 1e-9,
        "progress.spend_usd ({}) must match the returned total ({spent})",
        p.spend_usd
    );
}

/// The charge for one iteration: the metered cost when any turn reported usage,
/// the projection only when none did. The end-to-end test above runs a local
/// command step (0 tokens), so it can only exercise the projection fallback.
#[test]
fn metered_iteration_charges_metered_cost_not_projection() {
    use super::meter::settle_iteration;
    assert_eq!(settle_iteration(500, 0, 0.03, 0.40), 0.03, "member tokens");
    assert_eq!(
        settle_iteration(0, 300, 0.02, 0.40),
        0.02,
        "synthesis-only tokens"
    );
}

#[test]
fn zero_token_iteration_falls_back_to_projection() {
    use super::meter::settle_iteration;
    assert_eq!(settle_iteration(0, 0, 0.0, 0.40), 0.40);
}
