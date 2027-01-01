use super::*;
use chrono::Utc;
use mur_common::channel::ChannelActor;
use mur_common::identity::AgentIdentity;

fn request_payload(hitl_id: &str, issued_at: Option<chrono::DateTime<Utc>>) -> serde_json::Value {
    serde_json::to_value(HitlRequest {
        hitl_id: hitl_id.to_string(),
        action_hash: "deadbeef".into(),
        tier: RiskTier::Write,
        tool_name: "fs_write".into(),
        tool_input: serde_json::json!({}),
        step_or_call_id: "step-1".into(),
        agent_id: "buildy".into(),
        timeout_ms: 60_000,
        summary: "write config.yaml".into(),
        issued_at,
    })
    .unwrap()
}

fn response_payload(hitl_id: &str) -> serde_json::Value {
    serde_json::to_value(HitlResponse {
        reviewer_verdict: None,
        hitl_id: hitl_id.to_string(),
        action_hash: "deadbeef".into(),
        allow: true,
        reason: String::new(),
        surface: "cli".into(),
        issued_at: Some(Utc::now()),
        label: None,
    })
    .unwrap()
}

/// A home with the router's identity planted, so requests can be written
/// the way the gate writes them (`channel_writer`: router-signed `System`).
struct Home {
    tmp: tempfile::TempDir,
    router: AgentIdentity,
    svc: ChannelService,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let router = crate::channel_writer::plant_writer_identity(tmp.path());
        let svc = ChannelService::open(tmp.path()).unwrap();
        Self { tmp, router, svc }
    }

    fn path(&self) -> &Path {
        self.tmp.path()
    }

    fn channel(&self) -> String {
        self.svc
            .create_for_workflow("g", mur_channel::service::ChannelOwner::Legacy)
            .unwrap()
            .id
    }

    /// The gate's request: router-signed, fresh.
    fn ask(&self, ch: &str, hitl_id: &str) {
        self.ask_at(ch, hitl_id, Some(Utc::now()));
    }

    fn ask_at(&self, ch: &str, hitl_id: &str, issued_at: Option<chrono::DateTime<Utc>>) {
        self.ask_payload(ch, request_payload(hitl_id, issued_at));
    }

    /// A router-signed request with an arbitrary payload; returns the
    /// event's `ts` so a test can tell which of several requests is shown.
    fn ask_payload(&self, ch: &str, payload: serde_json::Value) -> chrono::DateTime<Utc> {
        self.svc
            .append_signed(
                ch,
                &self.router,
                0,
                ChannelActor::System,
                EventKind::HitlRequest,
                payload,
                None,
            )
            .unwrap()
            .ts
    }

    /// A request with no router signature, as an agent could write one.
    fn ask_unsigned(&self, ch: &str, hitl_id: &str) {
        self.ask_unsigned_payload(ch, request_payload(hitl_id, Some(Utc::now())));
    }

    fn ask_unsigned_payload(&self, ch: &str, payload: serde_json::Value) {
        self.svc
            .append(
                ch,
                ChannelActor::System,
                EventKind::HitlRequest,
                payload,
                None,
            )
            .unwrap();
    }

    fn answer(&self, ch: &str, hitl_id: &str) {
        self.answer_as(ch, hitl_id, ChannelActor::local_human(), "cli");
    }

    fn answer_as(&self, ch: &str, hitl_id: &str, actor: ChannelActor, surface: &str) {
        let mut p = response_payload(hitl_id);
        p["surface"] = surface.into();
        self.svc
            .append(ch, actor, EventKind::HitlResponse, p, None)
            .unwrap();
    }

    fn gates_in(&self, ch: &str) -> Vec<PendingHitlGate> {
        let ctx = AuthorityCtx::load(self.path(), ch).unwrap();
        let events = self.svc.load_events(ch).unwrap();
        unresolved_gates_in(&ctx, ch, &events, Utc::now())
    }
}

/// Far enough past `APPROVAL_TTL_SECS` that clock skew cannot save it.
fn expired() -> chrono::DateTime<Utc> {
    Utc::now()
        - chrono::Duration::seconds(
            mur_common::hitl::APPROVAL_TTL_SECS + mur_common::hitl::HITL_CLOCK_SKEW_SECS + 60,
        )
}

#[test]
fn unresolved_gate_included_resolved_gate_excluded() {
    let home = Home::new();
    // Channel A: one unresolved request.
    let a = home.channel();
    home.ask(&a, "hitl-open");
    // Channel B: a request later resolved by a matching response.
    let b = home.channel();
    home.ask(&b, "hitl-closed");
    home.answer(&b, "hitl-closed");

    let found = pending_hitl_gates(home.path()).unwrap();
    assert!(found.unreadable_channels.is_empty());
    let gates = found.gates;
    assert_eq!(gates.len(), 1);
    assert_eq!(gates[0].hitl_id, "hitl-open");
    assert_eq!(gates[0].channel_id, a);
    assert_eq!(gates[0].agent, "buildy");
    assert_eq!(gates[0].risk, RiskTier::Write);
}

/// An unreadable channel must not take a waiting approval down with it in
/// silence. The gate in the healthy channel still lists, and the failure
/// is warned — a listing that quietly shrinks is indistinguishable from
/// "nothing is waiting".
///
/// Unix-only because it needs a genuine read fault: `load_events` drops
/// unparseable LINES silently (`filter_map(.ok())`), so a corrupt line is
/// not an `Err` — only an unreadable file is.
#[cfg(unix)]
#[test]
fn an_unreadable_channel_is_warned_not_silently_skipped() {
    use std::os::unix::fs::PermissionsExt;

    let home = Home::new();
    // One healthy channel with a gate still waiting.
    let good = home.channel();
    home.ask(&good, "hitl-open");
    // One channel whose log exists but cannot be read.
    let bad = home.channel();
    home.ask(&bad, "hitl-hidden");
    let bad_log = home.svc.store().events_path(&bad).unwrap();
    std::fs::set_permissions(&bad_log, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_to_string(&bad_log).is_ok() {
        // Running as root, or a filesystem that ignores the mode bits.
        return;
    }

    let (gates, logged) =
        mur_test_log::capture(tracing::Level::WARN, || pending_hitl_gates(home.path()));
    let PendingHitlGates {
        gates,
        unreadable_channels,
    } = gates.unwrap();

    assert_eq!(
        gates.len(),
        1,
        "the unreadable neighbour must not hide the healthy channel's gate"
    );
    assert_eq!(gates[0].hitl_id, "hitl-open");

    assert_eq!(
        unreadable_channels,
        std::slice::from_ref(&bad),
        "the caller must be told which channel it knows nothing about"
    );
    assert!(
        logged.contains(&bad),
        "the unreadable channel must be named in a warning, not silently skipped: {logged}"
    );
}

#[test]
fn unresolved_gates_in_pure_helper() {
    let home = Home::new();
    let ch = home.channel();
    home.ask(&ch, "hitl-open");
    home.ask(&ch, "hitl-closed");
    home.answer(&ch, "hitl-closed");
    let gates = home.gates_in(&ch);
    assert_eq!(gates.len(), 1);
    assert_eq!(gates[0].hitl_id, "hitl-open");
}

#[test]
fn a_response_the_gate_ignores_leaves_the_gate_unresolved() {
    // `auto` / `policy` settle only as the gate's own `System` record.
    let system = || ChannelActor::System;
    let human = ChannelActor::local_human;
    for (actor, surface, still_open) in [
        (human(), "reviewer", true),
        (human(), "shadow", true),
        (human(), "unknown", true),
        (human(), "", true),
        (human(), "auto", true),
        (human(), "policy", true),
        (system(), "auto", false),
        (system(), "policy", false),
        (system(), "reviewer", true),
        (human(), "hub", false),
    ] {
        let home = Home::new();
        let ch = home.channel();
        home.ask(&ch, "h");
        home.answer_as(&ch, "h", actor, surface);
        let gates = home.gates_in(&ch);
        assert_eq!(gates.len() == 1, still_open, "surface {surface:?}");
    }
}

// --- #2836: list only what `request_to_answer` would accept ---

#[test]
fn a_request_the_router_did_not_sign_is_not_listed() {
    let home = Home::new();
    let ch = home.channel();
    home.ask_unsigned(&ch, "forged");
    assert!(home.gates_in(&ch).is_empty());
    assert!(pending_hitl_gates(home.path()).unwrap().gates.is_empty());
}

#[test]
fn a_router_signed_request_with_no_issue_time_is_not_listed() {
    let home = Home::new();
    let ch = home.channel();
    home.ask_at(&ch, "legacy", None);
    assert!(home.gates_in(&ch).is_empty());
}

#[test]
fn a_router_signed_request_past_its_ttl_is_not_listed() {
    let home = Home::new();
    let ch = home.channel();
    home.ask_at(&ch, "old", Some(expired()));
    assert!(home.gates_in(&ch).is_empty());
}

/// Several requests share an id: the listing shows the one the answer path
/// would answer (newest router-signed), once, and an unsigned copy written
/// after it can neither replace it nor add a second row.
#[test]
fn the_newest_router_signed_request_wins_and_is_listed_once() {
    // Every copy differs in summary, tier, and agent, so a listing that
    // showed the wrong copy's fields (not just the wrong count) fails.
    let variant = |summary: &str, tier: RiskTier, agent: &str| {
        let mut p = request_payload("h1", Some(Utc::now()));
        p["summary"] = summary.into();
        p["tier"] = serde_json::to_value(tier).unwrap();
        p["agent_id"] = agent.into();
        p
    };
    let home = Home::new();
    let ch = home.channel();
    home.ask_payload(&ch, variant("older signed", RiskTier::Read, "old-agent"));
    // Event timestamps must differ for the `ts` assertion to mean anything.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let newest_ts = home.ask_payload(&ch, variant("newest signed", RiskTier::Write, "new-agent"));
    std::thread::sleep(std::time::Duration::from_millis(5));
    home.ask_unsigned_payload(&ch, variant("forged", RiskTier::Read, "forger"));
    let gates = home.gates_in(&ch);
    assert_eq!(gates.len(), 1, "{gates:?}");
    let g = &gates[0];
    assert_eq!(g.hitl_id, "h1");
    assert_eq!(g.action.as_deref(), Some("newest signed"), "{g:?}");
    assert_eq!(g.risk, RiskTier::Write, "{g:?}");
    assert_eq!(g.agent, "new-agent", "{g:?}");
    assert_eq!(g.ts, newest_ts, "{g:?}");

    // A stale signed request re-asked fresh: the fresh one is answerable.
    let ch2 = home.channel();
    home.ask_at(&ch2, "h2", Some(expired()));
    home.ask(&ch2, "h2");
    assert_eq!(home.gates_in(&ch2).len(), 1);

    // ...but a fresh one re-asked with no time: the newest signed wins and
    // cannot be answered, so neither is listed.
    let ch3 = home.channel();
    home.ask(&ch3, "h3");
    home.ask_at(&ch3, "h3", None);
    assert!(home.gates_in(&ch3).is_empty());
}

/// Agreement (#2836): every gate the listing shows is one `request_to_answer`
/// accepts, and every unanswered request it does not show is one it refuses.
#[test]
fn every_listed_gate_is_answerable_and_every_hidden_one_is_not() {
    let home = Home::new();
    let ch = home.channel();
    home.ask(&ch, "fresh");
    home.ask_unsigned(&ch, "forged");
    home.ask_at(&ch, "legacy", None);
    home.ask_at(&ch, "old", Some(expired()));
    home.ask(&ch, "shadowed");
    home.ask_unsigned(&ch, "shadowed");

    let events = home.svc.load_events(&ch).unwrap();
    let listed: std::collections::HashSet<String> = pending_hitl_gates(home.path())
        .unwrap()
        .gates
        .into_iter()
        .map(|g| g.hitl_id)
        .collect();
    assert_eq!(
        listed,
        std::collections::HashSet::from(["fresh", "shadowed"].map(String::from)),
        "only answerable gates are listed"
    );
    for id in ["fresh", "forged", "legacy", "old", "shadowed"] {
        let answerable =
            crate::hitl::authority::request_to_answer(home.path(), &ch, &events, id, true).is_ok();
        assert_eq!(listed.contains(id), answerable, "{id}");
    }
}
