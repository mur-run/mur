use std::sync::Arc;

use chrono::{DateTime, Utc};
use mur_agent_runtime::hitl::store::ChannelDecisionStore;
use mur_common::hitl::HitlResponse;
use mur_common::hitl::reviewer::{BlastRadius, Decision, HitlShadowVerdict, ReviewerVerdict};
use mur_common::hitl::surface::CLI_SURFACE;
use mur_common::identity::AgentIdentity;
use tempfile::TempDir;

use super::*;

const AGENT: &str = "qa";

fn at() -> DateTime<Utc> {
    "2026-11-28T09:00:00Z".parse().unwrap()
}

fn verdict(decision: Decision, radius: BlastRadius) -> ReviewerVerdict {
    ReviewerVerdict {
        model_id: "local-small".into(),
        decision,
        reason: "r".into(),
        blast_radius: radius,
        snapshot_id: None,
        track: None,
        turn: None,
        latency_ms: 1,
    }
}

fn row(
    decision: Decision,
    matches: bool,
    path: &str,
    human: Option<bool>,
    bytes: Option<u64>,
) -> ReleaseRow {
    ReleaseRow {
        hitl_id: path.into(),
        at: at(),
        label: None,
        verdict: verdict(decision, BlastRadius::TurnTrack),
        human,
        eligible_bytes: bytes,
        paths: vec![path.into()],
        matches_user_request: matches,
    }
}

#[test]
fn hitl_baseline_model_side_counts_honoured_allow_only() {
    let mut wide = row(Decision::Allow, true, "/p/src/a", None, Some(1));
    wide.verdict.blast_radius = BlastRadius::Project;
    let rows = vec![
        row(Decision::Allow, true, "/p/src/a", None, Some(1)), // honoured
        row(Decision::Allow, false, "/p/src/a", None, Some(1)), // not the user's ask
        wide,                                                  // past the turn track
        row(Decision::Ask, true, "/p/src/a", None, Some(1)),
    ];
    let r = build(AGENT, &rows, DISPOSABLE_PATH_DEFAULTS);
    assert_eq!(r.counts.model_allow, 1);
    assert_eq!(r.counts.eligible, 4);
}

#[test]
fn hitl_baseline_counts_and_sizes() {
    let rows = vec![
        row(Decision::Allow, true, "/p/build/x", Some(false), Some(10)),
        row(Decision::Allow, true, "/p/src/a", Some(true), Some(20)),
        row(Decision::Ask, true, "/p/dist/y", Some(false), Some(30)),
        row(Decision::Ask, true, "/p/src/b", None, None),
    ];
    let r = build(AGENT, &rows, DISPOSABLE_PATH_DEFAULTS);
    let c = r.counts;
    assert_eq!((c.model_allow, c.rule_allow), (2, 2));
    assert_eq!((c.both, c.model_only, c.rule_only), (1, 1, 1));
    assert_eq!((c.model_allow_human_deny, c.rule_allow_human_deny), (1, 2));
    assert_eq!(r.sizes.measured, 3);
    assert_eq!(r.sizes.percentiles, vec![(50, 20), (90, 30), (99, 30)]);
    assert_eq!(r.sizes.max, Some(30));
    assert_eq!(r.sizes.over_ceiling, 1);
}

#[test]
fn hitl_baseline_disposable_override_replaces_defaults() {
    let rows = vec![row(Decision::Ask, true, "/p/gen/x", None, Some(1))];
    assert_eq!(
        build(AGENT, &rows, DISPOSABLE_PATH_DEFAULTS)
            .counts
            .rule_allow,
        0
    );
    assert_eq!(build(AGENT, &rows, &["gen"]).counts.rule_allow, 1);
    assert_eq!(build(AGENT, &rows, &["gen"]).disposable, vec!["gen"]);
}

#[test]
fn hitl_baseline_render_layout() {
    let rows = vec![
        row(Decision::Allow, true, "/p/build/x", Some(false), Some(2048)),
        row(Decision::Ask, true, "/p/src/a", None, None),
    ];
    let out = render(&build(AGENT, &rows, DISPOSABLE_PATH_DEFAULTS));
    let expected = "Static baseline for qa over 2 eligible shadow calls (spec §10.3)\n\
| Measure | Model | Rule |\n\
|---|---|---|\n\
| Would release | 1 | 1 |\n\
| ... of which the human denied at the prompt | 1 | 1 |\n\
Released by both: 1 · model only: 0 · rule only: 0\n\
Rows needing after-the-fact review (§10.2): model-only and rule-only rows — run `mur agent hitl qa releases --shadow`.\n\
\n\
Eligible-call sizes (spec §6 cap input), 2 calls\n\
p50 2.0 KiB · p90 2.0 KiB · p99 2.0 KiB · max 2.0 KiB · over sizing ceiling: 1\n";
    assert_eq!(out, expected);
}

#[test]
fn hitl_baseline_render_without_measured_sizes() {
    let rows = vec![row(Decision::Ask, true, "/p/src/a", None, None)];
    let out = render(&build(AGENT, &rows, DISPOSABLE_PATH_DEFAULTS));
    assert!(
        out.ends_with(&format!("{NO_SIZES} · over sizing ceiling: 1\n")),
        "{out}"
    );
}

#[test]
fn hitl_baseline_reads_signed_log_end_to_end() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().to_path_buf();
    let identity = Arc::new(AgentIdentity::generate());
    identity.save(&home.join("agents").join(AGENT)).unwrap();
    let store = ChannelDecisionStore::new(home.clone(), AGENT.into(), identity, 0);
    store
        .record_shadow(&HitlShadowVerdict {
            hitl_id: "h1".into(),
            action_hash: "hash-h1".into(),
            eligible_bytes: Some(512),
            paths: vec!["~/p/build/out.o".into()],
            matches_user_request: true,
            verdict: verdict(Decision::Allow, BlastRadius::TurnTrack),
        })
        .unwrap();
    store
        .record_checked(&HitlResponse {
            reviewer_verdict: None,
            hitl_id: "h1".into(),
            action_hash: "hash-h1".into(),
            allow: false,
            reason: String::new(),
            surface: CLI_SURFACE.into(),
            issued_at: Some(Utc::now()),
            label: Some("bash: rm -rf build".into()),
        })
        .unwrap();
    let v: serde_json::Value =
        serde_json::from_str(&report(&home, AGENT, None, true).unwrap()).unwrap();
    assert_eq!(v["counts"]["eligible"], 1, "{v}");
    assert_eq!(v["counts"]["both"], 1, "{v}");
    assert_eq!(v["counts"]["rule_allow_human_deny"], 1, "{v}");
    assert_eq!(v["sizes"]["max"], 512, "{v}");
}

#[test]
fn hitl_baseline_no_log_is_an_empty_report() {
    let dir = TempDir::new().unwrap();
    let out = report(dir.path(), AGENT, None, false).unwrap();
    assert!(
        out.starts_with("Static baseline for qa over 0 eligible"),
        "{out}"
    );
}
