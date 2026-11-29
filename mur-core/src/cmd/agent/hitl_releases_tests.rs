use std::sync::Arc;

use chrono::Utc;
use mur_agent_runtime::hitl::store::ChannelDecisionStore;
use mur_channel::ChannelService;
use mur_common::channel::ChannelActor;
use mur_common::hitl::reviewer::BlastRadius;
use mur_common::hitl::surface::{AUTO_SURFACE, CLI_SURFACE};
use tempfile::TempDir;

use super::*;

const AGENT: &str = "qa";

struct Fixture {
    _dir: TempDir,
    home: std::path::PathBuf,
    identity: Arc<AgentIdentity>,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let home = dir.path().to_path_buf();
        let identity = Arc::new(AgentIdentity::generate());
        identity.save(&home.join("agents").join(AGENT)).unwrap();
        Self {
            _dir: dir,
            home,
            identity,
        }
    }

    fn store(&self) -> ChannelDecisionStore {
        ChannelDecisionStore::new(self.home.clone(), AGENT.into(), self.identity.clone(), 0)
    }

    fn answer(&self, hitl_id: &str, allow: bool, surface: &str, label: &str) {
        self.store()
            .record_checked(&HitlResponse {
                hitl_id: hitl_id.into(),
                action_hash: format!("hash-{hitl_id}"),
                allow,
                reason: String::new(),
                surface: surface.into(),
                issued_at: Some(Utc::now()),
                label: Some(label.into()),
            })
            .unwrap();
    }

    fn shadow(&self, hitl_id: &str, decision: Decision, bytes: Option<u64>) {
        self.store()
            .record_shadow(&verdict(hitl_id, decision, bytes))
            .unwrap();
    }

    /// An unsigned shadow note on the decision log: someone else's line.
    fn unsigned_shadow(&self, hitl_id: &str) {
        let svc = ChannelService::open(&self.home).unwrap();
        svc.append(
            &self.channel_id(),
            ChannelActor::Agent { id: AGENT.into() },
            EventKind::Note,
            verdict(hitl_id, Decision::Allow, Some(1)).to_payload(),
            None,
        )
        .unwrap();
    }

    fn channel_id(&self) -> String {
        let marker = self.home.join("agents").join(AGENT).join(HITL_CHANNEL_FILE);
        std::fs::read_to_string(marker).unwrap().trim().to_string()
    }

    fn rows(&self) -> Vec<ReleaseRow> {
        let id = self.channel_id();
        let events = ChannelStore::new(&self.home).load_events(&id).unwrap();
        shadow_rows(&id, &events, &self.identity.verifying_key_bytes())
    }

    fn report(&self, shadow: bool, json: bool) -> String {
        report(&self.home, AGENT, shadow, json, Utc::now()).unwrap()
    }
}

fn verdict(hitl_id: &str, decision: Decision, bytes: Option<u64>) -> HitlShadowVerdict {
    HitlShadowVerdict {
        hitl_id: hitl_id.into(),
        action_hash: format!("hash-{hitl_id}"),
        eligible_bytes: bytes,
        paths: vec!["~/p/build/out.o".into()],
        matches_user_request: true,
        verdict: ReviewerVerdict {
            model_id: "local-small".into(),
            decision,
            reason: "user asked to clean the build".into(),
            blast_radius: BlastRadius::TurnTrack,
            snapshot_id: None,
            latency_ms: 40,
        },
    }
}

fn ids(rows: &[ReleaseRow]) -> Vec<&str> {
    rows.iter().map(|r| r.hitl_id.as_str()).collect()
}

#[test]
fn shadow_rows_join_the_human_answer_and_drop_unsigned_notes() {
    let f = Fixture::new();
    f.shadow("h1", Decision::Allow, Some(2048));
    f.answer("h1", false, CLI_SURFACE, "bash: rm -rf build");
    f.shadow("h2", Decision::Ask, None);
    f.unsigned_shadow("h3");

    let rows = f.rows();
    assert_eq!(ids(&rows), ["h2", "h1"], "newest first, no unsigned h3");
    let h1 = &rows[1];
    assert_eq!(h1.human, Some(false));
    assert_eq!(h1.label.as_deref(), Some("bash: rm -rf build"));
    assert_eq!(h1.eligible_bytes, Some(2048));
    assert_eq!(h1.verdict.decision, Decision::Allow);
    assert_eq!(rows[0].human, None);
    assert_eq!(rows[0].label, None);
}

#[test]
fn a_machine_answer_is_not_the_human_answer() {
    let f = Fixture::new();
    f.shadow("h1", Decision::Allow, Some(1));
    f.answer("h1", true, AUTO_SURFACE, "bash: make clean");
    assert_eq!(f.rows()[0].human, None);
}

#[test]
fn plain_releases_says_shadow_only_and_never_lists_shadow_notes() {
    let f = Fixture::new();
    assert_eq!(f.report(false, false), NO_RELEASES, "no log yet");
    f.shadow("h1", Decision::Allow, Some(1));
    f.answer("h1", true, CLI_SURFACE, "bash: make clean");
    assert_eq!(f.report(false, false), NO_RELEASES);
    assert_eq!(f.report(false, true).trim(), "[]");
}

#[test]
fn a_reviewer_surface_answer_is_listed_as_a_release() {
    let f = Fixture::new();
    f.answer("h9", true, REVIEWER_SURFACE, "bash: rm -r dist");
    let out = f.report(false, false);
    assert!(out.contains("bash: rm -r dist"), "{out}");
    assert!(!out.contains(NO_RELEASES.trim()), "{out}");
}

#[test]
fn shadow_table_shows_model_human_and_size() {
    let f = Fixture::new();
    assert_eq!(f.report(true, false), NO_SHADOW_ROWS, "no log yet");
    f.shadow("h1", Decision::Allow, Some(2048));
    f.answer("h1", false, CLI_SURFACE, "bash: rm -rf build");
    f.shadow("h2", Decision::Ask, None);

    let out = f.report(true, false);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    assert!(lines[0].starts_with("WHEN"), "{out}");
    assert!(
        lines[1].contains("ask") && lines[1].contains(NO_ANSWER),
        "{out}"
    );
    assert!(
        lines[1].contains(OVER_CEILING) && lines[1].contains("h2"),
        "{out}"
    );
    assert!(
        lines[2].contains("allow") && lines[2].contains("deny"),
        "{out}"
    );
    assert!(
        lines[2].contains("2.0 KiB") && lines[2].contains("bash: rm -rf build"),
        "{out}"
    );
}

#[test]
fn shadow_json_is_the_row_vector() {
    let f = Fixture::new();
    f.shadow("h1", Decision::Allow, Some(5));
    let v: serde_json::Value = serde_json::from_str(&f.report(true, true)).unwrap();
    let rows = v.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["hitl_id"], "h1");
    assert_eq!(rows[0]["verdict"]["decision"], "allow");
    assert_eq!(rows[0]["human"], serde_json::Value::Null);
    assert_eq!(rows[0]["eligible_bytes"], 5);
}

#[test]
fn a_damaged_log_is_an_error_not_an_empty_list() {
    let f = Fixture::new();
    f.shadow("h1", Decision::Allow, Some(1));
    // Emptied under a signed head: the shape `ssh::status` tests use.
    let log = ChannelStore::new(&f.home)
        .events_path(&f.channel_id())
        .unwrap();
    std::fs::write(&log, "").unwrap();
    let err = report(&f.home, AGENT, true, false, Utc::now()).unwrap_err();
    assert!(format!("{err:#}").contains("mur channel repair"), "{err:#}");
}

#[test]
fn sizes_are_human_readable() {
    assert_eq!(size(Some(0)), "0 B");
    assert_eq!(size(Some(1023)), "1023 B");
    assert_eq!(size(Some(1024)), "1.0 KiB");
    assert_eq!(size(Some(5 * 1024 * 1024)), "5.0 MiB");
    assert_eq!(size(None), OVER_CEILING);
}
