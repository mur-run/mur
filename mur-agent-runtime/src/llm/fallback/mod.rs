//! Failure-fallback for LLM calls: cooldown circuit-breaker, backoff, and token
//! estimate. See the model-switch spec.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::BoxFuture;
use mur_common::agent::AgentProfile;
use mur_common::config::{ModelSwitchConfig, RetryConfig};
use mur_common::model::{Requirement, choose_by_difficulty, resolve_model_refs};

use super::{
    BackgroundKind, Disposition, LlmClient, LlmError, LlmRequest, LlmResponse, RequestIntent,
    RichMessage, StreamDelta, classify,
};
use crate::telemetry_writer::Event;

/// Max chars kept from the first user message for `Event::Routing::task_summary`
/// — enough to identify the turn in telemetry review without leaking a whole
/// prompt into the local JSONL log.
const ROUTING_SUMMARY_MAX: usize = 200;

/// Buffer for one candidate's deltas on their way to the caller's sink.
/// Only has to absorb the gap between a provider emitting and the forwarder
/// relaying; the caller's own channel provides the real backpressure.
const CANDIDATE_DELTA_CAP: usize = 256;

/// Factory that builds a concrete `LlmClient` for a given model_ref. Boxed so
/// `FallbackLlmClient` doesn't need a generic parameter per candidate type.
/// Async: the chain runs it for every call, and a credential lookup must not
/// block the worker the turn runs on.
pub type ClientFactory = Box<dyn Fn(&str) -> ClientBuild + Send + Sync>;

/// What a [`ClientFactory`] returns: one client being built.
pub type ClientBuild = BoxFuture<'static, anyhow::Result<Arc<dyn LlmClient>>>;

/// How the adapter decides the ordered candidate list for a request.
enum CandidateSource {
    /// Fixed list (unit tests / simple wiring).
    Static(Vec<String>),
    /// Recomputed per request: applies opt-in difficulty routing (which needs
    /// the request's token estimate) then `resolve_model_refs` (priority
    /// per-agent → global). Reuses the pure, tested mur-common fns.
    PerRequest {
        profile: Box<AgentProfile>,
        cfg: Box<ModelSwitchConfig>,
    },
}

/// An `LlmClient` that tries an ordered list of model_refs, advancing on
/// retryable failures (per-candidate backoff retries first), skipping models in
/// cooldown, and returning a fatal error immediately. Drops into the existing
/// `Arc<dyn LlmClient>` slot with no agent-loop change.
pub struct FallbackLlmClient {
    source: CandidateSource,
    factory: ClientFactory,
    retry: RetryConfig,
    cooldown: CooldownMap,
    primary_name: String,
    /// Best-effort routing telemetry sink (Phase B). `None` in every existing
    /// unit test and any client built without `with_telemetry` — recording is
    /// additive, never load-bearing for the generate loop itself.
    telemetry: Option<tokio::sync::mpsc::Sender<Event>>,
    /// Owning agent's name, stamped onto each `Event::Routing`. Empty when
    /// `telemetry` is `None`.
    agent: String,
}

impl FallbackLlmClient {
    pub fn new(candidates: Vec<String>, factory: ClientFactory, retry: RetryConfig) -> Self {
        let primary_name = candidates.first().cloned().unwrap_or_default();
        Self {
            source: CandidateSource::Static(candidates),
            factory,
            retry,
            cooldown: CooldownMap::new(),
            primary_name,
            telemetry: None,
            agent: String::new(),
        }
    }

    /// Routing-aware constructor: candidates are computed per request so the
    /// difficulty heuristic can see the request size.
    pub fn new_routed(
        profile: AgentProfile,
        cfg: ModelSwitchConfig,
        factory: ClientFactory,
        retry: RetryConfig,
    ) -> Self {
        // primary_name for model_name(): the non-routed primary (model_ref/default).
        let primary_name = resolve_model_refs(&profile, &cfg, None)
            .first()
            .cloned()
            .unwrap_or_default();
        Self {
            source: CandidateSource::PerRequest {
                profile: Box::new(profile),
                cfg: Box::new(cfg),
            },
            factory,
            retry,
            cooldown: CooldownMap::new(),
            primary_name,
            telemetry: None,
            agent: String::new(),
        }
    }

    /// Attach the routing-telemetry sink + owning agent name. Optional — a
    /// client built without this call simply never emits `Event::Routing`
    /// (used by every existing fallback/cascade unit test). Wired in
    /// production by `build_provider_runner` (see `supervisor_runner/provider.rs`).
    pub fn with_telemetry(
        mut self,
        tx: tokio::sync::mpsc::Sender<Event>,
        agent: impl Into<String>,
    ) -> Self {
        self.telemetry = Some(tx);
        self.agent = agent.into();
        self
    }

    /// Which mechanism chose the candidate list for this request — recorded
    /// verbatim in `Event::Routing::reason`.
    fn selection_reason(&self, req: &LlmRequest) -> String {
        if req.pin_model_ref.is_some() {
            return "explicit".to_string();
        }
        if let CandidateSource::PerRequest { profile, cfg } = &self.source {
            let smart = profile.effective_smart(cfg);
            if smart_eligible(req.intent) && smart.enabled {
                return "smart-background".to_string();
            }
        }
        "fallback-advance".to_string()
    }

    /// The ordered candidate refs for this request.
    fn candidates_for(&self, req: &LlmRequest) -> Vec<String> {
        // Explicit pin (user re-run) wins over everything: bypasses routing,
        // Smart, and fallback candidate assembly entirely.
        if let Some(p) = &req.pin_model_ref {
            return vec![p.clone()];
        }
        match &self.source {
            CandidateSource::Static(v) => v.clone(),
            CandidateSource::PerRequest { profile, cfg } => {
                let reqs = requirements_of(req);
                let reg = if reqs.is_empty() {
                    None
                } else {
                    load_registry()
                };

                // Per-agent routing overrides global; disabled → None → normal
                // model_ref/default primary. A routed pick is an automatic
                // substitution, so it has to clear the capability bar too;
                // when it cannot, resolution falls through to the primary.
                let routing = profile.effective_routing(cfg);
                let routed = if routing.enabled {
                    choose_by_difficulty(estimate_input_tokens(req), &routing)
                        .filter(|r| ref_ok(reg.as_ref(), r, &reqs))
                } else {
                    None
                };
                let base = resolve_model_refs(profile, cfg, routed);
                let keep = base.first().cloned();

                // Smart background: cheap model first, base (primary + chain)
                // behind it (cascade). Per-agent Smart config overrides global.
                let smart = profile.effective_smart(cfg);
                if smart_eligible(req.intent) && smart.enabled {
                    let cheap = smart
                        .cheap
                        .clone()
                        .filter(|c| ref_ok(reg.as_ref(), c, &reqs))
                        .or_else(|| autopick_cheap(keep.as_deref(), &reqs));
                    if let Some(c) = cheap {
                        let mut out = vec![c];
                        for r in base {
                            if !out.contains(&r) {
                                out.push(r);
                            }
                        }
                        return filter_eligible(out, keep.as_deref(), &reqs, reg.as_ref());
                    }
                }
                filter_eligible(base, keep.as_deref(), &reqs, reg.as_ref())
            }
        }
    }
}

/// Per-call bookkeeping threaded alongside the `Result` so the routing
/// telemetry emitted by `generate()` can see attempts/escalations/the
/// last-tried model_ref even on the failure path (where `LlmResponse` isn't
/// available to read `model` off of).
struct RoutingMeta {
    attempts: u32,
    escalations: u32,
    last_model_ref: String,
    /// True when the final (non-escalated-further) failure was a structural
    /// one (`LlmError::InvalidResponse`) — distinguishes `structural_fail`
    /// from a plain `error` outcome in `Event::Routing`.
    structural_final: bool,
}

impl FallbackLlmClient {
    /// The exact pre-Task-5 fallback/cascade loop, unchanged in behavior —
    /// only the return type grew a `RoutingMeta` sidecar so `generate()`
    /// (below) can emit `Event::Routing` without touching this control flow.
    /// Run one attempt against one candidate.
    ///
    /// Returns the candidate's result and **how many answer deltas reached the
    /// caller**. That count is what makes streaming safe to put behind a
    /// fallback chain: once the caller has seen text, advancing to another
    /// candidate would replay the same prose into the same stream, so the
    /// chain must stop instead (see `generate_with_meta`).
    ///
    /// Thinking deltas are deliberately not counted. They are a transient
    /// indicator, not the answer, so re-running after emitting only thinking
    /// duplicates nothing the user keeps.
    async fn attempt_once(
        client: &Arc<dyn LlmClient>,
        req: &LlmRequest,
        sink: Option<&tokio::sync::mpsc::Sender<StreamDelta>>,
    ) -> (Result<LlmResponse, LlmError>, u64) {
        let Some(out) = sink else {
            return (client.generate(req.clone()).await, 0);
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<StreamDelta>(CANDIDATE_DELTA_CAP);
        let committed = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counter = committed.clone();
        let out = out.clone();
        let forward = tokio::spawn(async move {
            while let Some(d) = rx.recv().await {
                if !d.thinking {
                    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                if out.send(d).await.is_err() {
                    break; // the caller went away
                }
            }
        });
        let result = client.generate_stream(req.clone(), tx).await;
        // `generate_stream` owns the sender and drops it on return, which ends
        // the forwarder. Awaiting it is what guarantees every delta the
        // candidate emitted has reached the caller before the count is read.
        let _ = forward.await;
        (result, committed.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// The chain. `sink` present = stream from whichever candidate answers;
    /// absent = the whole-response call. One loop for both, so retry, cooldown,
    /// escalation and telemetry cannot drift between them — which is how
    /// streaming came to be missing here in the first place (#1298).
    async fn generate_with_meta(
        &self,
        req: &LlmRequest,
        sink: Option<&tokio::sync::mpsc::Sender<StreamDelta>>,
    ) -> (Result<LlmResponse, LlmError>, RoutingMeta) {
        let now = Instant::now();
        // Every candidate's failure, in order. Reporting only the last one
        // made the diagnosis an accident of chain order (#947).
        let mut failures: Vec<(String, LlmError)> = Vec::new();
        let candidates = self.candidates_for(req);

        // Structural-failure escalation (cascade) is allowed ONLY for
        // Background+Smart turns — Interactive InvalidResponse must stay
        // Fatal (Phase-1 security boundary: a malformed response on the
        // user's chosen model must surface, never silently switch models).
        let max_esc: u32 = match &self.source {
            CandidateSource::PerRequest { profile, cfg } if smart_eligible(req.intent) => {
                let smart = profile.effective_smart(cfg);
                if smart.enabled {
                    smart.max_escalations
                } else {
                    0
                }
            }
            _ => 0,
        };
        let mut escalations = 0u32;
        let mut attempts = 0u32;
        let mut last_model_ref = String::new();

        'candidates: for model_ref in &candidates {
            last_model_ref = model_ref.clone();
            if self.cooldown.is_cooling(model_ref, now) {
                continue;
            }
            let client = match (self.factory)(model_ref).await {
                Ok(c) => c,
                Err(e) => {
                    failures.push((
                        model_ref.clone(),
                        LlmError::Http(format!("build {model_ref}: {e}")),
                    ));
                    continue;
                }
            };
            for attempt in 0..=self.retry.max_retries {
                attempts += 1;
                let (outcome, committed) = Self::attempt_once(&client, req, sink).await;
                // Text has already reached the caller's stream. Retrying this
                // candidate or advancing to the next would send a second copy
                // of the same answer down the same channel, so the chain ends
                // here and the error is surfaced with whatever was streamed.
                // The partial is not converted into a success: unlike a stream
                // that simply went quiet (#1287), this carries a real error the
                // operator can act on, and hiding it behind a truncation marker
                // would lose the cause.
                if let Err(e) = &outcome
                    && committed > 0
                {
                    tracing::info!(
                        model_ref,
                        deltas = committed,
                        error = %e,
                        "llm fallback: candidate failed after streaming to the caller — \
                         not advancing, a second candidate would duplicate the reply"
                    );
                    let meta = RoutingMeta {
                        attempts,
                        escalations,
                        last_model_ref: model_ref.clone(),
                        structural_final: false,
                    };
                    return (outcome, meta);
                }
                match outcome {
                    Ok(mut resp) => {
                        // The chain knows which registry entry answered; the
                        // provider client only knows its provider name.
                        resp.registry_key = Some(model_ref.clone());
                        let meta = RoutingMeta {
                            attempts,
                            escalations,
                            last_model_ref: model_ref.clone(),
                            structural_final: false,
                        };
                        return (Ok(resp), meta);
                    }
                    Err(e) => match classify(&e) {
                        // Permanent for this candidate, plausibly fine on the
                        // next: skip the retry budget entirely and advance.
                        // Backing off three times against a model id the
                        // endpoint does not serve buys nothing but latency.
                        Disposition::AdvanceNow => {
                            tracing::info!(
                                model_ref,
                                error = %e,
                                "llm fallback: permanent for this candidate, advancing chain now"
                            );
                            // Cool it down so a later request this session does
                            // not pay the same failing round-trip again.
                            self.cooldown.mark(
                                model_ref,
                                Instant::now() + Duration::from_secs(self.retry.cooldown_secs),
                            );
                            failures.push((model_ref.clone(), e));
                            continue 'candidates;
                        }
                        Disposition::Stop => {
                            // Structural failure is escalatable ONLY under
                            // Background+Smart, within the per-call cap. A
                            // refusal is not structural: the model answered,
                            // and its answer was no. It surfaces as it is
                            // rather than being put to a stronger model.
                            let structural = matches!(e, LlmError::InvalidResponse(_));
                            if structural && escalations < max_esc {
                                escalations += 1;
                                tracing::info!(
                                    model_ref,
                                    escalations,
                                    "smart cascade: structural fail, escalating"
                                );
                                failures.push((model_ref.clone(), e));
                                continue 'candidates; // advance to next candidate (the better model)
                            }
                            // Interactive / over-cap / non-structural Fatal → surface (Phase-1 boundary).
                            let meta = RoutingMeta {
                                attempts,
                                escalations,
                                last_model_ref: last_model_ref.clone(),
                                structural_final: structural,
                            };
                            return (Err(e), meta);
                        }
                        Disposition::RetryThenAdvance => {
                            tracing::info!(model_ref, attempt, error = %e, "llm fallback: retryable failure");
                            if attempt < self.retry.max_retries {
                                tokio::time::sleep(backoff_delay(
                                    attempt,
                                    self.retry.backoff_base_ms,
                                ))
                                .await;
                            } else {
                                let until =
                                    Instant::now() + Duration::from_secs(self.retry.cooldown_secs);
                                self.cooldown.mark(model_ref, until);
                                tracing::info!(
                                    model_ref,
                                    "llm fallback: cooling down, advancing chain"
                                );
                                failures.push((model_ref.clone(), e));
                            }
                        }
                    },
                }
            }
        }
        let err = crate::llm::all_candidates_failed(failures);
        let meta = RoutingMeta {
            attempts,
            escalations,
            last_model_ref,
            structural_final: false,
        };
        (Err(err), meta)
    }
}

#[async_trait]
impl LlmClient for FallbackLlmClient {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        let (result, meta) = self.generate_with_meta(&req, None).await;
        self.emit_routing(&req, &result, &meta);
        result
    }

    fn model_name(&self) -> &str {
        &self.primary_name
    }

    /// The primary's. A fallback model may have another one, but which model
    /// answers is only known afterwards.
    fn output_ceiling(&self) -> Option<u32> {
        let home = mur_common::home::mur_home_or_err().ok()?;
        let registry = load_registry()?;
        let entry = registry.models.get(&self.primary_name)?;
        crate::llm::max_tokens::output_ceiling(entry, &home)
    }

    /// Sized for the whole chain: any of its models can be sent the history.
    fn history_budget(&self) -> Option<u64> {
        let CandidateSource::PerRequest { profile, cfg } = &self.source else {
            return None;
        };
        let home = mur_common::home::mur_home_or_err().ok()?;
        let registry = load_registry()?;
        let mut refs = resolve_model_refs(profile, cfg, None);
        let routing = profile.effective_routing(cfg);
        if routing.enabled {
            refs.extend(routing.cheap);
        }
        // An unregistered primary must not pass its place to the next model.
        registry.models.get(refs.first()?)?;
        let chain: Vec<_> = refs.iter().filter_map(|r| registry.models.get(r)).collect();
        crate::task_runner::history_budget::chain_budget(&chain, &home)
    }

    /// The reason this impl exists (#1298): without it the trait's default
    /// `generate_stream` ran `generate` and emitted the whole answer as one
    /// delta, so every agent with a fallback chain — which, with a global
    /// `models.fallback_chain`, is every agent — silently never streamed.
    async fn generate_stream(
        &self,
        req: LlmRequest,
        sink: tokio::sync::mpsc::Sender<StreamDelta>,
    ) -> Result<LlmResponse, LlmError> {
        let (result, meta) = self.generate_with_meta(&req, Some(&sink)).await;
        self.emit_routing(&req, &result, &meta);
        result
    }
}

impl FallbackLlmClient {
    /// Best-effort routing telemetry (Phase B training-data feed) — never
    /// await, never let a full mpsc channel or missing sink affect the turn.
    /// `try_send` + ignored result is the entire contract.
    ///
    /// Shared by both entry points: when it lived inside `generate` only, a
    /// streaming turn would have been absent from routing telemetry.
    fn emit_routing(
        &self,
        req: &LlmRequest,
        result: &Result<LlmResponse, LlmError>,
        meta: &RoutingMeta,
    ) {
        if let Some(tx) = &self.telemetry {
            let outcome = match (result, meta.structural_final) {
                (Ok(_), _) if meta.escalations > 0 => "escalated",
                (Ok(_), _) => "ok",
                (Err(_), true) => "structural_fail",
                (Err(_), false) => "error",
            };
            let (model_ref, input_tokens, output_tokens, cache_creation, cache_read) = match result
            {
                Ok(resp) => (
                    resp.model.clone(),
                    resp.input_tokens,
                    resp.output_tokens,
                    resp.cache_creation_input_tokens,
                    resp.cache_read_input_tokens,
                ),
                Err(_) => (meta.last_model_ref.clone(), 0, 0, 0, 0),
            };
            let ev = Event::Routing {
                agent: self.agent.clone(),
                task_id: req.task_id.clone(),
                intent: intent_label(&req.intent),
                model_ref,
                reason: self.selection_reason(req),
                outcome: outcome.to_string(),
                attempts: meta.attempts,
                escalations: meta.escalations,
                input_tokens,
                output_tokens,
                cache_creation_input_tokens: cache_creation,
                cache_read_input_tokens: cache_read,
                task_summary: task_summary(req),
            };
            let _ = tx.try_send(ev);
        }
    }
}

/// May Smart put a cheap model in front of this request?
///
/// Companion chatter and maintenance: yes — nobody asked for them by name, and
/// a weak answer costs little. A scheduled turn: no (#2464). It is a request the
/// user wrote and then walked away from, so nobody is there to notice a cheap
/// model fumbling it; it carries the full tool list and conversation-sized
/// context, and a 4B local model given exactly that called a tool that does not
/// exist, gave up, and was recorded `ok`.
fn smart_eligible(intent: RequestIntent) -> bool {
    matches!(
        intent,
        RequestIntent::Background(BackgroundKind::Companion | BackgroundKind::Maintenance)
    )
}

/// Label for `Event::Routing::intent` — `"interactive"` or
/// `"background/<kind>"`.
fn intent_label(intent: &RequestIntent) -> String {
    match intent {
        RequestIntent::Interactive => "interactive".to_string(),
        RequestIntent::Background(BackgroundKind::Scheduled) => "background/scheduled".to_string(),
        RequestIntent::Background(BackgroundKind::Companion) => "background/companion".to_string(),
        RequestIntent::Background(BackgroundKind::Maintenance) => {
            "background/maintenance".to_string()
        }
    }
}

/// First user-authored text in the request, truncated to
/// `ROUTING_SUMMARY_MAX` chars — enough to identify the turn in the local
/// telemetry log without persisting a whole prompt.
fn task_summary(req: &LlmRequest) -> String {
    let text = req
        .messages
        .iter()
        .find_map(|m| match m {
            RichMessage::Text { role, content } if role == "user" => Some(content.clone()),
            RichMessage::ImageText { role, text, .. } if role == "user" => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default();
    truncate_chars(&text, ROUTING_SUMMARY_MAX)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

/// The capabilities this request needs from whatever model serves it. Derived
/// from the request, never from config: an image in the messages means the
/// model has to be able to see it, a tool list means it has to be able to call.
///
/// An image reaches a turn by two different doors, and only one of them is the
/// obvious one. A user can attach a picture (`ImageText`), but an agent can
/// also fetch one itself — `read_file` on a PNG, or an MCP tool that returns an
/// image — and those arrive inside `ToolResults`, which the Anthropic adapter
/// renders as real `image` blocks. Checking only the first door left automated
/// work, the exact case this gate exists for, unprotected: nobody pastes a
/// picture into a scheduled vehicle-recognition run.
fn requirements_of(req: &LlmRequest) -> Vec<Requirement> {
    let mut out = Vec::new();
    let carries_image = req.messages.iter().any(|m| match m {
        RichMessage::ImageText { .. } => true,
        RichMessage::ToolResults { results } => results.iter().any(|r| !r.images.is_empty()),
        _ => false,
    });
    if carries_image {
        out.push(Requirement::Vision);
    }
    if !req.tools.is_empty() {
        out.push(Requirement::Tools);
    }
    out
}

/// Auto-pick a cheap model from the on-disk registry that can serve `reqs`,
/// excluding `primary`. Any failure (no registry path, load error, empty
/// registry, nothing capable enough) yields `None` so the caller falls through
/// to the `base` candidates (fail-expensive, never fail-hard).
fn autopick_cheap(primary: Option<&str>, reqs: &[Requirement]) -> Option<String> {
    let path = mur_common::model::ModelRegistry::default_path().ok()?;
    let reg = mur_common::model::ModelRegistry::load_from(&path).ok()?;
    mur_common::model::pick_cheap_model(&reg, primary, reqs)
}

/// The registry, or `None` when it cannot be read. Eligibility treats `None`
/// as "no opinion" and keeps every candidate: a routing heuristic must not turn
/// registry I/O into a hard dependency on the request path.
fn load_registry() -> Option<mur_common::model::ModelRegistry> {
    let path = mur_common::model::ModelRegistry::default_path().ok()?;
    mur_common::model::ModelRegistry::load_from(&path).ok()
}

/// Can `model_ref` serve a request needing `reqs`? A ref the registry does not
/// know is kept, so the existing per-candidate factory-error reporting (#947)
/// still names it instead of it vanishing from the failure list.
fn ref_ok(
    reg: Option<&mur_common::model::ModelRegistry>,
    model_ref: &str,
    reqs: &[Requirement],
) -> bool {
    match reg.and_then(|r| r.models.get(model_ref)) {
        Some(e) => mur_common::model::satisfies(e, reqs),
        None => true,
    }
}

/// Drop automatic candidates that cannot serve the request. `keep` — the user's
/// explicit primary — always survives: it is their choice and must fail loudly
/// rather than be second-guessed. Empty `reqs` is the common case and is free.
fn filter_eligible(
    refs: Vec<String>,
    keep: Option<&str>,
    reqs: &[Requirement],
    reg: Option<&mur_common::model::ModelRegistry>,
) -> Vec<String> {
    if reqs.is_empty() {
        return refs;
    }
    refs.into_iter()
        .filter(|r| Some(r.as_str()) == keep || ref_ok(reg, r, reqs))
        .collect()
}

/// In-memory per-model cooldown (circuit-breaker). Process-local; a restart
/// clears it (cooldowns are seconds-scale, so persistence is unnecessary).
#[derive(Default)]
pub struct CooldownMap {
    inner: Mutex<HashMap<String, Instant>>,
}

impl CooldownMap {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    pub fn mark(&self, model_ref: &str, until: Instant) {
        self.inner
            .lock()
            .unwrap()
            .insert(model_ref.to_string(), until);
    }

    pub fn is_cooling(&self, model_ref: &str, now: Instant) -> bool {
        match self.inner.lock().unwrap().get(model_ref) {
            Some(until) => now < *until,
            None => false,
        }
    }
}

/// Exponential backoff with jitter: `base * 2^attempt + rand[0, base)`.
pub fn backoff_delay(attempt: u32, base_ms: u64) -> Duration {
    let floor = base_ms.saturating_mul(2u64.saturating_pow(attempt));
    let jitter = if base_ms > 0 {
        rand::random::<u64>() % base_ms
    } else {
        0
    };
    Duration::from_millis(floor.saturating_add(jitter))
}

/// Coarse input-token estimate (chars/4) over the request's message texts —
/// enough for a routing heuristic, not billing. `LlmRequest.messages` is a
/// `Vec<RichMessage>` (an enum), so match the text-bearing variants.
pub fn estimate_input_tokens(req: &LlmRequest) -> u32 {
    let chars: usize = req
        .messages
        .iter()
        .map(|m| match m {
            RichMessage::Text { content, .. } | RichMessage::TurnContext { content } => {
                content.len()
            }
            RichMessage::ImageText { text, .. } => text.len(),
            RichMessage::ToolUse { text, .. } => text.as_deref().map_or(0, str::len),
            RichMessage::ToolResults { .. } => 0,
            RichMessage::TurnLedger { turn, memory } => {
                crate::turn_ledger::render_memory(*turn, memory).len()
            }
        })
        .sum();
    (chars / 4).min(u32::MAX as usize) as u32
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod refusal_tests;

#[cfg(test)]
mod registry_key_tests;
