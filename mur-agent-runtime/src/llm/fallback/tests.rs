use super::super::BackgroundKind;
use super::*;

#[test]
fn cooldown_marks_and_expires() {
    let cm = CooldownMap::new();
    let now = Instant::now();
    assert!(!cm.is_cooling("m", now));
    cm.mark("m", now + Duration::from_secs(60));
    assert!(cm.is_cooling("m", now)); // within window
    assert!(!cm.is_cooling("m", now + Duration::from_secs(61))); // after window
    assert!(!cm.is_cooling("other", now));
}

#[test]
fn backoff_grows_and_stays_in_bounds() {
    let base = 500u64;
    for attempt in 0..4u32 {
        let d = backoff_delay(attempt, base).as_millis() as u64;
        let floor = base * 2u64.pow(attempt);
        assert!(
            d >= floor && d < floor + base,
            "attempt {attempt}: {d} not in [{floor}, {})",
            floor + base
        );
    }
}

#[test]
fn estimate_tokens_sums_text_over_rich_messages() {
    let req = LlmRequest {
        messages: vec![
            RichMessage::Text {
                role: "user".into(),
                content: "a".repeat(40),
            },
            RichMessage::ImageText {
                role: "user".into(),
                media_type: "image/png".into(),
                data: String::new(),
                text: "b".repeat(40),
            },
        ],
        temperature: None,
        max_tokens: None,
        tools: vec![],
        ..Default::default()
    };
    assert_eq!(estimate_input_tokens(&req), 20); // 80 chars / 4
}

use super::super::StopReason;
use std::sync::atomic::{AtomicUsize, Ordering};

// LlmResponse has no Default (StopReason has no default variant), so build
// one explicitly.
fn mk_resp(text: &str) -> LlmResponse {
    LlmResponse {
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
        text: text.to_string(),
        input_tokens: 0,
        output_tokens: 0,
        model: text.to_string(),
        tool_calls: vec![],
        stop_reason: StopReason::EndTurn,
        registry_key: None,
    }
}

// Mock client whose Nth generate() outcome is scripted.
struct ScriptClient {
    name: String,
    outcomes: Vec<Result<(), LlmError>>,
    idx: AtomicUsize,
}
#[async_trait]
impl LlmClient for ScriptClient {
    async fn generate(&self, _req: LlmRequest) -> Result<LlmResponse, LlmError> {
        let i = self
            .idx
            .fetch_add(1, Ordering::SeqCst)
            .min(self.outcomes.len() - 1);
        match &self.outcomes[i] {
            Ok(()) => Ok(mk_resp(&self.name)),
            Err(e) => Err(e.clone()),
        }
    }
    fn model_name(&self) -> &str {
        &self.name
    }
}

pub(super) fn factory_for(scripts: HashMap<String, Vec<Result<(), LlmError>>>) -> ClientFactory {
    Box::new(move |r: &str| {
        let o = scripts.get(r).cloned().unwrap_or_else(|| vec![Ok(())]);
        let client: Arc<dyn LlmClient> = Arc::new(ScriptClient {
            name: r.to_string(),
            outcomes: o,
            idx: AtomicUsize::new(0),
        });
        Box::pin(async move { Ok(client) })
    })
}

pub(super) fn retry0() -> RetryConfig {
    RetryConfig {
        max_retries: 0,
        backoff_base_ms: 1,
        cooldown_secs: 60,
    }
}

#[tokio::test]
async fn advances_chain_on_retryable_then_succeeds() {
    let mut s = HashMap::new();
    s.insert("a".into(), vec![Err(LlmError::ServerError(500))]); // a fails (retryable)
    s.insert("b".into(), vec![Ok(())]); // b succeeds
    let fb = FallbackLlmClient::new(vec!["a".into(), "b".into()], factory_for(s), retry0());
    let resp = fb.generate(LlmRequest::default()).await.unwrap();
    assert_eq!(resp.text, "b"); // fell through to b
}

#[tokio::test]
async fn connect_error_advances_chain() {
    // Transport failure (endpoint unreachable — e.g. a dead local proxy) must
    // advance the chain: the server rendered no verdict, so this is not the
    // auth/misconfig class that stays Fatal.
    let mut s = HashMap::new();
    s.insert(
        "a".into(),
        vec![Err(LlmError::Connect("connection refused".into()))],
    );
    s.insert("b".into(), vec![Ok(())]);
    let fb = FallbackLlmClient::new(vec!["a".into(), "b".into()], factory_for(s), retry0());
    let resp = fb.generate(LlmRequest::default()).await.unwrap();
    assert_eq!(resp.text, "b");
}

#[tokio::test]
async fn fatal_error_does_not_advance() {
    let mut s = HashMap::new();
    s.insert("a".into(), vec![Err(LlmError::Http("401".into()))]); // fatal
    s.insert("b".into(), vec![Ok(())]);
    let fb = FallbackLlmClient::new(vec!["a".into(), "b".into()], factory_for(s), retry0());
    let err = fb.generate(LlmRequest::default()).await.unwrap_err();
    assert!(matches!(err, LlmError::Http(_))); // returned a's fatal error, never tried b
}

/// A renamed or retired model id is exactly what a fallback chain is for. It
/// used to be lumped into the `Http` catch-all and stop the turn outright,
/// leaving a perfectly good fallback unused.
#[tokio::test]
async fn a_model_not_found_advances_to_the_next_candidate() {
    let mut s = HashMap::new();
    s.insert(
        "a".into(),
        vec![Err(LlmError::ModelNotFound("claude-sonnet-4-6".into()))],
    );
    s.insert("b".into(), vec![Ok(())]);
    let fb = FallbackLlmClient::new(vec!["a".into(), "b".into()], factory_for(s), retry0());
    let resp = fb.generate(LlmRequest::default()).await.unwrap();
    assert_eq!(resp.text, "b", "the chain must survive a retired model id");
}

/// ...and it must advance WITHOUT spending the retry budget. A 404 cannot
/// become a 200 by asking the same endpoint again, so backing off against it
/// is pure latency. The script makes the difference observable: candidate `a`
/// would succeed on its second call, so any retry at all returns "a".
#[tokio::test]
async fn a_model_not_found_does_not_burn_retries_on_the_same_candidate() {
    let retry3 = RetryConfig {
        max_retries: 3,
        backoff_base_ms: 1,
        cooldown_secs: 60,
    };
    let mut s = HashMap::new();
    s.insert(
        "a".into(),
        vec![Err(LlmError::ModelNotFound("gone".into())), Ok(())],
    );
    s.insert("b".into(), vec![Ok(())]);
    let fb = FallbackLlmClient::new(vec!["a".into(), "b".into()], factory_for(s), retry3);
    let resp = fb.generate(LlmRequest::default()).await.unwrap();
    assert_eq!(
        resp.text, "b",
        "a retry would have hit a's scripted Ok and returned \"a\""
    );
}

/// Control for the two above: auth still stops the chain dead. Falling back
/// here would re-present the same broken credential to a second provider and
/// bury a config error the operator has to fix.
#[tokio::test]
async fn auth_still_does_not_advance() {
    let mut s = HashMap::new();
    s.insert("a".into(), vec![Err(LlmError::Http("status 401".into()))]);
    s.insert("b".into(), vec![Ok(())]);
    let fb = FallbackLlmClient::new(vec!["a".into(), "b".into()], factory_for(s), retry0());
    let err = fb.generate(LlmRequest::default()).await.unwrap_err();
    assert!(matches!(err, LlmError::Http(_)), "never tried b");
}

/// Exhaustion used to return only the LAST candidate's error, which made the
/// diagnosis an accident of chain order — a wrong API key on the primary was
/// invisible behind a rate limit on the third candidate. Now every failure is
/// listed, and the one the operator can actually act on leads.
#[tokio::test]
async fn exhaustion_reports_every_candidate_and_leads_with_the_actionable_one() {
    let mut s = HashMap::new();
    // All three ADVANCE. An Auth here would short-circuit and never reach
    // exhaustion at all — that is the next test.
    s.insert(
        "a".into(),
        vec![Err(LlmError::ModelNotFound("claude-sonnet-4-6".into()))],
    );
    s.insert("b".into(), vec![Err(LlmError::RateLimit(None))]); // weather — not fixable
    s.insert("c".into(), vec![Err(LlmError::ServerError(503))]);
    let fb = FallbackLlmClient::new(
        vec!["a".into(), "b".into(), "c".into()],
        factory_for(s),
        retry0(),
    );
    let err = fb.generate(LlmRequest::default()).await.unwrap_err();

    let LlmError::AllCandidatesFailed { source, summary } = &err else {
        panic!("expected an aggregate, got {err:?}");
    };
    // `a` failed FIRST and `c` failed LAST; `a` leads because a model id that
    // no longer exists is something the operator can go and fix, and a 503 is
    // not. Returning the last error made this an accident of chain order.
    assert!(
        matches!(**source, LlmError::ModelNotFound(_)),
        "lead was {source:?}"
    );
    for candidate in ["a", "b", "c"] {
        assert!(
            summary.contains(candidate),
            "{candidate} missing: {summary}"
        );
    }
    assert!(
        summary.contains("rate limit") && summary.contains("503"),
        "{summary}"
    );
}

/// A Stop-class failure on the primary still stops immediately — the aggregate
/// only exists for a chain that actually ran out.
#[tokio::test]
async fn a_single_stop_still_short_circuits_without_an_aggregate() {
    let mut s = HashMap::new();
    s.insert("a".into(), vec![Err(LlmError::Auth(401, "bad key".into()))]);
    s.insert("b".into(), vec![Ok(())]);
    let fb = FallbackLlmClient::new(vec!["a".into(), "b".into()], factory_for(s), retry0());
    let err = fb.generate(LlmRequest::default()).await.unwrap_err();
    assert!(matches!(err, LlmError::Auth(401, _)), "{err:?}");
}

/// Unknown client refusals are not proven candidate-specific. Fleet-wide
/// fallback must stop rather than route around billing, safety, or permission.
#[tokio::test]
async fn an_unrecognised_4xx_stops_before_the_next_candidate() {
    let mut s = HashMap::new();
    s.insert(
        "a".into(),
        vec![Err(LlmError::Rejected(413, "payload too large".into()))],
    );
    s.insert("b".into(), vec![Ok(())]);
    let fb = FallbackLlmClient::new(vec!["a".into(), "b".into()], factory_for(s), retry0());
    let err = fb.generate(LlmRequest::default()).await.unwrap_err();
    assert!(matches!(err, LlmError::Rejected(413, _)), "{err:?}");
}

#[tokio::test]
async fn factory_failure_stays_in_the_exhaustion_diagnostics() {
    let factory: ClientFactory = Box::new(|model_ref| {
        let err = anyhow::anyhow!("cannot build {model_ref}");
        Box::pin(async move { Err(err) })
    });
    let fb = FallbackLlmClient::new(vec!["broken".into()], factory, retry0());
    let err = fb.generate(LlmRequest::default()).await.unwrap_err();
    let LlmError::AllCandidatesFailed { summary, .. } = err else {
        panic!("expected aggregate");
    };
    assert!(
        summary.contains("broken") && summary.contains("cannot build broken"),
        "{summary}"
    );
}

#[test]
fn candidates_pin_overrides_everything() {
    // A pinned ref returns exactly [pinned] regardless of source.
    let fb = FallbackLlmClient::new(
        vec!["a".into(), "b".into()],
        factory_for(Default::default()),
        retry0(),
    );
    let req = LlmRequest {
        pin_model_ref: Some("frontier".into()),
        ..Default::default()
    };
    assert_eq!(fb.candidates_for(&req), vec!["frontier".to_string()]);
}

#[test]
fn candidates_smart_background_prepends_cheap() {
    use mur_common::agent::AgentProfile;
    use mur_common::config::{ModelSwitchConfig, SmartConfig};
    let cfg = ModelSwitchConfig {
        default: Some("primary".into()),
        fallback_chain: vec!["primary".into(), "mid".into()],
        smart: SmartConfig {
            enabled: true,
            cheap: Some("cheap".into()),
            max_escalations: 1,
        },
        ..Default::default()
    };
    let fb = FallbackLlmClient::new_routed(
        AgentProfile::default_for_tests(),
        cfg,
        factory_for(Default::default()),
        retry0(),
    );
    // Background + smart → cheap first, then phase-1 candidates, deduped.
    let bg = LlmRequest {
        intent: RequestIntent::Background(BackgroundKind::Companion),
        ..Default::default()
    };
    assert_eq!(
        fb.candidates_for(&bg),
        vec!["cheap".to_string(), "primary".into(), "mid".into()]
    );
    // Interactive → unchanged (no cheap prepend).
    let inter = LlmRequest::default();
    assert_eq!(
        fb.candidates_for(&inter),
        vec!["primary".to_string(), "mid".into()]
    );
}

#[tokio::test]
async fn routed_generate_picks_frontier_for_large_request() {
    use mur_common::agent::AgentProfile;
    use mur_common::config::{ModelSwitchConfig, RoutingConfig};
    let cfg = ModelSwitchConfig {
        routing: RoutingConfig {
            enabled: true,
            cheap: Some("cheap".into()),
            frontier: Some("frontier".into()),
            threshold_input_tokens: Some(5),
        },
        ..Default::default()
    };
    let mut scripts = std::collections::HashMap::new();
    scripts.insert("frontier".to_string(), vec![Ok(())]);
    scripts.insert("cheap".to_string(), vec![Ok(())]);
    let fb = FallbackLlmClient::new_routed(
        AgentProfile::default_for_tests(),
        cfg,
        factory_for(scripts),
        retry0(),
    );
    // A big request (> threshold=5 tokens) routes to frontier.
    let big = LlmRequest {
        messages: vec![RichMessage::Text {
            role: "user".into(),
            content: "x".repeat(400),
        }],
        temperature: None,
        max_tokens: None,
        tools: vec![],
        ..Default::default()
    };
    assert_eq!(fb.generate(big).await.unwrap().text, "frontier");
    // A tiny request routes to cheap.
    let small = LlmRequest {
        messages: vec![RichMessage::Text {
            role: "user".into(),
            content: "x".into(),
        }],
        temperature: None,
        max_tokens: None,
        tools: vec![],
        ..Default::default()
    };
    assert_eq!(fb.generate(small).await.unwrap().text, "cheap");
}

#[tokio::test]
async fn cascade_escalates_structural_fail_under_background_smart() {
    use mur_common::agent::AgentProfile;
    use mur_common::config::{ModelSwitchConfig, SmartConfig};
    // cheap returns InvalidResponse (structural), then primary succeeds.
    let mut scripts = std::collections::HashMap::new();
    scripts.insert(
        "cheap".to_string(),
        vec![Err(LlmError::InvalidResponse("empty".into()))],
    );
    scripts.insert("primary".to_string(), vec![Ok(())]);

    let cfg = ModelSwitchConfig {
        default: Some("primary".into()),
        smart: SmartConfig {
            enabled: true,
            cheap: Some("cheap".into()),
            max_escalations: 1,
        },
        ..Default::default()
    };
    let fb = FallbackLlmClient::new_routed(
        AgentProfile::default_for_tests(),
        cfg,
        factory_for(scripts),
        retry0(),
    );

    let bg = LlmRequest {
        intent: RequestIntent::Background(BackgroundKind::Companion),
        ..Default::default()
    };
    assert_eq!(fb.generate(bg).await.unwrap().text, "primary");
}

#[tokio::test]
async fn interactive_invalid_response_stays_fatal() {
    let mut scripts = std::collections::HashMap::new();
    scripts.insert(
        "a".to_string(),
        vec![Err(LlmError::InvalidResponse("x".into()))],
    );
    scripts.insert("b".to_string(), vec![Ok(())]);
    let fb = FallbackLlmClient::new(vec!["a".into(), "b".into()], factory_for(scripts), retry0());
    // Interactive: InvalidResponse is Fatal → returns the error, never tries b.
    let err = fb.generate(LlmRequest::default()).await.unwrap_err();
    assert!(matches!(err, LlmError::InvalidResponse(_)));
}

#[tokio::test]
async fn cascade_respects_max_escalations() {
    use mur_common::agent::AgentProfile;
    use mur_common::config::{ModelSwitchConfig, SmartConfig};
    // Both cheap AND primary return InvalidResponse; max_escalations=1
    // means only one escalation is allowed, so the second structural
    // failure (on primary) must surface instead of looping past the cap.
    let mut scripts = std::collections::HashMap::new();
    scripts.insert(
        "cheap".to_string(),
        vec![Err(LlmError::InvalidResponse("empty".into()))],
    );
    scripts.insert(
        "primary".to_string(),
        vec![Err(LlmError::InvalidResponse("still empty".into()))],
    );

    let cfg = ModelSwitchConfig {
        default: Some("primary".into()),
        smart: SmartConfig {
            enabled: true,
            cheap: Some("cheap".into()),
            max_escalations: 1,
        },
        ..Default::default()
    };
    let fb = FallbackLlmClient::new_routed(
        AgentProfile::default_for_tests(),
        cfg,
        factory_for(scripts),
        retry0(),
    );

    let bg = LlmRequest {
        intent: RequestIntent::Background(BackgroundKind::Companion),
        ..Default::default()
    };
    let err = fb.generate(bg).await.unwrap_err();
    assert!(matches!(err, LlmError::InvalidResponse(_)));
}

#[tokio::test]
async fn generate_without_telemetry_never_panics() {
    // Every fixture above builds via `new`/`new_routed` with no
    // `with_telemetry` call — `telemetry` stays `None`, so this just
    // re-confirms the no-sink path is inert (no panic, normal result).
    let mut s = HashMap::new();
    s.insert("a".into(), vec![Ok(())]);
    let fb = FallbackLlmClient::new(vec!["a".into()], factory_for(s), retry0());
    let resp = fb.generate(LlmRequest::default()).await.unwrap();
    assert_eq!(resp.text, "a");
}

#[tokio::test]
async fn routed_generate_emits_routing_event_on_escalation() {
    use mur_common::agent::AgentProfile;
    use mur_common::config::{ModelSwitchConfig, SmartConfig};
    // cheap structurally fails once, escalates to primary which succeeds
    // — exercises the "escalated" outcome + attempts/escalations counts
    // end-to-end through the real with_telemetry wiring.
    let mut scripts = HashMap::new();
    scripts.insert(
        "cheap".to_string(),
        vec![Err(LlmError::InvalidResponse("empty".into()))],
    );
    scripts.insert("primary".to_string(), vec![Ok(())]);

    let cfg = ModelSwitchConfig {
        default: Some("primary".into()),
        smart: SmartConfig {
            enabled: true,
            cheap: Some("cheap".into()),
            max_escalations: 1,
        },
        ..Default::default()
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let fb = FallbackLlmClient::new_routed(
        AgentProfile::default_for_tests(),
        cfg,
        factory_for(scripts),
        retry0(),
    )
    .with_telemetry(tx, "coach");

    let bg = LlmRequest {
        intent: RequestIntent::Background(BackgroundKind::Companion),
        messages: vec![RichMessage::Text {
            role: "user".into(),
            content: "do the thing".into(),
        }],
        ..Default::default()
    };
    let resp = fb.generate(bg).await.unwrap();
    assert_eq!(resp.text, "primary");

    let ev = rx.try_recv().expect("routing event emitted");
    match ev {
        Event::Routing {
            agent,
            intent,
            model_ref,
            reason,
            outcome,
            attempts,
            escalations,
            task_summary,
            ..
        } => {
            assert_eq!(agent, "coach");
            assert_eq!(intent, "background/companion");
            assert_eq!(model_ref, "primary");
            assert_eq!(reason, "smart-background");
            assert_eq!(outcome, "escalated");
            assert_eq!(attempts, 2);
            assert_eq!(escalations, 1);
            assert_eq!(task_summary, "do the thing");
        }
        other => panic!("expected Event::Routing, got {other:?}"),
    }
}

/// The incident at the candidate-assembly layer: a background image turn must
/// not be handed a cheap model that never declared it can see. Text work on the
/// same config is untouched — this gate costs nothing when nothing is required.
#[test]
fn background_image_turn_drops_a_cheap_model_that_cannot_see() {
    use mur_common::agent::AgentProfile;
    use mur_common::config::{ModelSwitchConfig, SmartConfig};
    use mur_common::model::{ModelEntry, ModelRegistry};

    let mk = |cost: f64, caps: &[&str]| ModelEntry {
        provider: "x".into(),
        model: "m".into(),
        capabilities: caps.iter().map(|s| s.to_string()).collect(),
        cost_per_1k_tokens: Some(cost),
        ..Default::default()
    };
    let tmp = tempfile::tempdir().unwrap();
    let mut reg = ModelRegistry::default();
    reg.models.insert("cheap".into(), mk(0.0001, &["chat"]));
    reg.models.insert("primary".into(), mk(0.01, &["chat"]));
    reg.save_to(&tmp.path().join("models.yaml")).unwrap();
    // Held for the rest of the test; restored on drop, so `cargo test`
    // (which shares one process) is not left pointing at a dead TempDir.
    let _env = mur_common::test_env::EnvGuard::set([("MUR_HOME", tmp.path())]);

    let cfg = ModelSwitchConfig {
        default: Some("primary".into()),
        smart: SmartConfig {
            enabled: true,
            cheap: Some("cheap".into()),
            max_escalations: 1,
        },
        ..Default::default()
    };
    let fb = FallbackLlmClient::new_routed(
        AgentProfile::default_for_tests(),
        cfg,
        factory_for(Default::default()),
        retry0(),
    );

    let text_turn = LlmRequest {
        intent: RequestIntent::Background(BackgroundKind::Companion),
        ..Default::default()
    };
    assert_eq!(
        fb.candidates_for(&text_turn),
        vec!["cheap".to_string(), "primary".into()],
        "text background work still downgrades"
    );

    let image_turn = LlmRequest {
        intent: RequestIntent::Background(BackgroundKind::Companion),
        messages: vec![RichMessage::ImageText {
            role: "user".into(),
            media_type: "image/png".into(),
            data: "aGk=".into(),
            text: "what is in this photo".into(),
        }],
        ..Default::default()
    };
    assert_eq!(
        fb.candidates_for(&image_turn),
        vec!["primary".to_string()],
        "nothing declares vision, so the explicit primary is all that is left"
    );

    // The other door: the agent fetched the picture itself. Nobody pastes an
    // image into a scheduled vehicle-recognition run — it arrives from
    // `read_file` or an MCP tool, inside a tool result, and the Anthropic
    // adapter renders those as real image blocks. Checking only the user turn
    // left automated work — the exact case this gate exists for — unprotected.
    let tool_image_turn = LlmRequest {
        intent: RequestIntent::Background(BackgroundKind::Companion),
        messages: vec![RichMessage::ToolResults {
            results: vec![crate::llm::ToolResultEntry {
                call_id: "c1".into(),
                content: "[image /plates/frame-0412.png]".into(),
                is_error: false,
                status: Default::default(),
                images: vec![crate::tools::ToolImage {
                    media_type: "image/png".into(),
                    data: "aGk=".into(),
                }],
            }],
        }],
        ..Default::default()
    };
    assert_eq!(
        fb.candidates_for(&tool_image_turn),
        vec!["primary".to_string()],
        "an image the agent fetched itself must gate the same as one pasted in"
    );

    // Negative control: the same shape with no images is not a vision request,
    // so Smart still downgrades. Otherwise the check above would pass for the
    // wrong reason — every tool-using turn would look like vision.
    let tool_text_turn = LlmRequest {
        intent: RequestIntent::Background(BackgroundKind::Companion),
        messages: vec![RichMessage::ToolResults {
            results: vec![crate::llm::ToolResultEntry {
                call_id: "c1".into(),
                content: "plain text output".into(),
                is_error: false,
                status: Default::default(),
                images: vec![],
            }],
        }],
        ..Default::default()
    };
    assert_eq!(
        fb.candidates_for(&tool_text_turn),
        vec!["cheap".to_string(), "primary".into()],
        "a tool result without images is ordinary background work"
    );
}

// ── #1298: the chain must stream ────────────────────────────────────────────

/// A candidate that emits `deltas` (text, then optionally thinking-only) and
/// then either completes or fails. `ScriptClient` cannot express this because
/// it only overrides `generate`, which is the whole bug being fixed.
struct StreamingClient {
    name: String,
    /// (text, thinking) pairs, sent in order before the outcome.
    deltas: Vec<(String, bool)>,
    outcome: Result<(), LlmError>,
    /// Counts calls, so a test can prove a candidate was never reached.
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl LlmClient for StreamingClient {
    async fn generate(&self, _req: LlmRequest) -> Result<LlmResponse, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match &self.outcome {
            Ok(()) => Ok(mk_resp(&self.name)),
            Err(e) => Err(e.clone()),
        }
    }
    fn model_name(&self) -> &str {
        &self.name
    }
    async fn generate_stream(
        &self,
        _req: LlmRequest,
        sink: tokio::sync::mpsc::Sender<StreamDelta>,
    ) -> Result<LlmResponse, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        for (text, thinking) in &self.deltas {
            let _ = sink
                .send(StreamDelta {
                    text: text.clone(),
                    thinking: *thinking,
                })
                .await;
        }
        match &self.outcome {
            Ok(()) => Ok(mk_resp(&self.name)),
            Err(e) => Err(e.clone()),
        }
    }
}

struct Spec {
    deltas: Vec<(&'static str, bool)>,
    outcome: Result<(), LlmError>,
    calls: Arc<AtomicUsize>,
}

/// One candidate's scripted stream, owned by the factory closure.
type OwnedSpec = (Vec<(String, bool)>, Result<(), LlmError>, Arc<AtomicUsize>);

fn streaming_factory(specs: HashMap<String, Spec>) -> ClientFactory {
    let specs: HashMap<String, OwnedSpec> = specs
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                (
                    v.deltas
                        .into_iter()
                        .map(|(t, th)| (t.to_string(), th))
                        .collect(),
                    v.outcome,
                    v.calls,
                ),
            )
        })
        .collect();
    Box::new(move |r: &str| {
        let (deltas, outcome, calls) = specs
            .get(r)
            .cloned()
            .unwrap_or_else(|| (vec![], Ok(()), Arc::new(AtomicUsize::new(0))));
        let client: Arc<dyn LlmClient> = Arc::new(StreamingClient {
            name: r.to_string(),
            deltas,
            outcome,
            calls,
        });
        Box::pin(async move { Ok(client) })
    })
}

fn collect(rx: &mut tokio::sync::mpsc::Receiver<StreamDelta>) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    while let Ok(d) = rx.try_recv() {
        out.push((d.text, d.thinking));
    }
    out
}

/// **The regression guard for #1298.** Without an override, the trait's default
/// `generate_stream` calls `generate` and pushes the whole answer as ONE delta.
/// Here the caller must receive the candidate's deltas individually.
#[tokio::test]
async fn the_chain_streams_each_delta_instead_of_one_blob() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut s = HashMap::new();
    s.insert(
        "a".into(),
        Spec {
            deltas: vec![("one ", false), ("two ", false), ("three", false)],
            outcome: Ok(()),
            calls: calls.clone(),
        },
    );
    let fb = FallbackLlmClient::new(vec!["a".into()], streaming_factory(s), retry0());
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let resp = fb.generate_stream(LlmRequest::default(), tx).await.unwrap();
    assert_eq!(resp.text, "a");
    let got = collect(&mut rx);
    assert_eq!(
        got.len(),
        3,
        "three deltas must arrive as three, not as one blob: {got:?}"
    );
    assert_eq!(got[0].0, "one ");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// A candidate that fails BEFORE emitting anything still advances the chain —
/// the pre-existing behaviour, now also on the streaming path.
#[tokio::test]
async fn a_candidate_that_fails_before_streaming_still_advances() {
    let b_calls = Arc::new(AtomicUsize::new(0));
    let mut s = HashMap::new();
    s.insert(
        "a".into(),
        Spec {
            deltas: vec![],
            outcome: Err(LlmError::ServerError(500)),
            calls: Arc::new(AtomicUsize::new(0)),
        },
    );
    s.insert(
        "b".into(),
        Spec {
            deltas: vec![("from b", false)],
            outcome: Ok(()),
            calls: b_calls.clone(),
        },
    );
    let fb = FallbackLlmClient::new(vec!["a".into(), "b".into()], streaming_factory(s), retry0());
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let resp = fb.generate_stream(LlmRequest::default(), tx).await.unwrap();
    assert_eq!(resp.text, "b");
    assert_eq!(collect(&mut rx), vec![("from b".to_string(), false)]);
    assert_eq!(b_calls.load(Ordering::SeqCst), 1);
}

/// The hazard this design exists to avoid: a candidate that fails AFTER text
/// has reached the caller must NOT advance, because the next candidate would
/// write a second copy of the answer into the same stream.
#[tokio::test]
async fn a_candidate_that_fails_after_streaming_does_not_advance() {
    let b_calls = Arc::new(AtomicUsize::new(0));
    let mut s = HashMap::new();
    s.insert(
        "a".into(),
        Spec {
            deltas: vec![("half an ans", false)],
            // Retryable in isolation — so only the committed-delta rule can
            // stop the chain here.
            outcome: Err(LlmError::ServerError(500)),
            calls: Arc::new(AtomicUsize::new(0)),
        },
    );
    s.insert(
        "b".into(),
        Spec {
            deltas: vec![("a whole different answer", false)],
            outcome: Ok(()),
            calls: b_calls.clone(),
        },
    );
    let fb = FallbackLlmClient::new(vec!["a".into(), "b".into()], streaming_factory(s), retry0());
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let err = fb
        .generate_stream(LlmRequest::default(), tx)
        .await
        .unwrap_err();
    assert!(
        matches!(err, LlmError::ServerError(500)),
        "the real cause must survive, not be relabelled: {err:?}"
    );
    assert_eq!(
        b_calls.load(Ordering::SeqCst),
        0,
        "the second candidate must never run once text was streamed"
    );
    assert_eq!(
        collect(&mut rx),
        vec![("half an ans".to_string(), false)],
        "the caller keeps exactly what arrived, once"
    );
}

/// Thinking is not the answer. A candidate that emits only thinking and then
/// fails has committed nothing the user keeps, so the chain still advances.
#[tokio::test]
async fn a_thinking_only_prefix_does_not_pin_the_chain() {
    let b_calls = Arc::new(AtomicUsize::new(0));
    let mut s = HashMap::new();
    s.insert(
        "a".into(),
        Spec {
            deltas: vec![("hmm ", true), ("still hmm", true)],
            outcome: Err(LlmError::ServerError(500)),
            calls: Arc::new(AtomicUsize::new(0)),
        },
    );
    s.insert(
        "b".into(),
        Spec {
            deltas: vec![("real answer", false)],
            outcome: Ok(()),
            calls: b_calls.clone(),
        },
    );
    let fb = FallbackLlmClient::new(vec!["a".into(), "b".into()], streaming_factory(s), retry0());
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let resp = fb.generate_stream(LlmRequest::default(), tx).await.unwrap();
    assert_eq!(resp.text, "b");
    assert_eq!(b_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn task_summary_skips_a_turn_ledger_and_tokens_count_it() {
    use crate::llm::{LlmRequest, RichMessage};
    let memory = crate::turn_ledger::TurnMemory::empty(0);
    let req = LlmRequest {
        messages: vec![
            RichMessage::TurnLedger {
                turn: 1,
                memory: memory.clone(),
            },
            RichMessage::Text {
                role: "user".into(),
                content: "hello there".into(),
            },
        ],
        ..Default::default()
    };
    assert_eq!(task_summary(&req), "hello there");
    let rendered = crate::turn_ledger::render_memory(1, &memory).len();
    assert_eq!(
        estimate_input_tokens(&req) as usize,
        (rendered + "hello there".len()) / 4
    );
}

/// #2464: a reminder the user set is their work, not housekeeping. Smart sent
/// one to a 4B local model with ~29k tokens of context and the full tool list;
/// it called a tool that did not exist, gave up, and the turn recorded `ok`.
/// Companion chatter and maintenance still downgrade — that is what Smart is for.
#[test]
fn scheduled_turns_are_not_downgraded_by_smart() {
    use mur_common::agent::AgentProfile;
    use mur_common::config::{ModelSwitchConfig, SmartConfig};
    let cfg = ModelSwitchConfig {
        default: Some("primary".into()),
        fallback_chain: vec!["primary".into(), "mid".into()],
        smart: SmartConfig {
            enabled: true,
            cheap: Some("cheap".into()),
            max_escalations: 1,
        },
        ..Default::default()
    };
    let fb = FallbackLlmClient::new_routed(
        AgentProfile::default_for_tests(),
        cfg,
        factory_for(Default::default()),
        retry0(),
    );
    let scheduled = LlmRequest {
        intent: RequestIntent::Background(BackgroundKind::Scheduled),
        ..Default::default()
    };
    assert_eq!(
        fb.candidates_for(&scheduled),
        vec!["primary".to_string(), "mid".into()]
    );
    assert_eq!(fb.selection_reason(&scheduled), "fallback-advance");
    for kind in [BackgroundKind::Companion, BackgroundKind::Maintenance] {
        let bg = LlmRequest {
            intent: RequestIntent::Background(kind),
            ..Default::default()
        };
        assert_eq!(
            fb.candidates_for(&bg)[0],
            "cheap",
            "{kind:?} still downgrades"
        );
    }
}

/// Any model of the chain can be sent the stored history, so a small one in it
/// keeps the history small (#3372).
#[test]
fn the_history_budget_fits_every_model_that_can_answer() {
    use crate::task_runner::history_budget::{
        DEFAULT_CONV_BUDGET_TOKENS, HOSTED_CONV_BUDGET_TOKENS,
    };
    use mur_common::config::RoutingConfig;
    use mur_common::model::{ModelEntry, ModelRegistry};

    let tmp = tempfile::tempdir().unwrap();
    let mut reg = ModelRegistry::default();
    for (key, provider) in [("big", "claude"), ("big2", "codex"), ("local", "ollama")] {
        let entry = ModelEntry {
            provider: provider.into(),
            model: key.into(),
            ..Default::default()
        };
        reg.models.insert(key.into(), entry);
    }
    reg.save_to(&tmp.path().join("models.yaml")).unwrap();
    let _env = mur_common::test_env::EnvGuard::set([("MUR_HOME", tmp.path())]);

    let budget = |primary: &str, chain: &[&str], cheap: Option<&str>| {
        let cfg = ModelSwitchConfig {
            default: Some(primary.into()),
            fallback_chain: chain.iter().map(|s| s.to_string()).collect(),
            routing: RoutingConfig {
                enabled: cheap.is_some(),
                cheap: cheap.map(Into::into),
                ..Default::default()
            },
            ..Default::default()
        };
        let fb = FallbackLlmClient::new_routed(
            AgentProfile::default_for_tests(),
            cfg,
            factory_for(Default::default()),
            retry0(),
        );
        crate::llm::keyed::KeyedLlmClient::wrap(
            crate::llm::switchable::SwitchableLlmClient::new(Arc::new(fb)),
            "k",
        )
        .history_budget()
    };
    assert_eq!(
        budget("big", &["big2"], None),
        Some(HOSTED_CONV_BUDGET_TOKENS)
    );
    let small = Some(DEFAULT_CONV_BUDGET_TOKENS);
    assert_eq!(budget("big", &["big2", "local"], None), small);
    assert_eq!(budget("big", &[], Some("local")), small);
    assert_eq!(budget("local", &["big"], None), small);
    assert_eq!(budget("gone", &["big"], None), None, "unknown primary");
}
