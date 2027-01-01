//! The output-token ceiling each model call is sent with.
//!
//! Thinking and the reply share this one budget, so a ceiling below what the
//! model can do cuts it off before it has written anything. The ceiling is the
//! model's own maximum, from the first source that knows it:
//!
//! 1. `max_tokens:` on the model's `models.yaml` entry.
//! 2. The cached models.dev catalog, up to [`AUTO_CEILING`].
//! 3. [`GUESSED_CEILING`], raised to [`AUTO_CEILING`] once a reply hits it.
//!
//! 2 applies only where sending a value helps, [`CEILING_REQUIRED`] and
//! [`LOW_DEFAULT_VENDORS`]; 3 only where one must be sent, [`CEILING_REQUIRED`].
//! Everyone else is left on the provider's own default.
//! A provider that refuses a value is believed over all three, so a wrong
//! catalog entry costs one free 400, not the agent.
//!
//! A request that names its own `max_tokens` (a one-line translation, a short
//! summary) keeps it. This sits in front of the provider client rather than
//! inside each one: one rule, and a new provider inherits it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use mur_common::model::ModelEntry;
use mur_model_catalog::{Catalog, CatalogCache, ModelLimits};

pub(crate) use super::anthropic::DEFAULT_MAX_TOKENS as GUESSED_CEILING;
use super::{LlmClient, LlmError, LlmRequest, LlmResponse, RichMessage, StopReason, StreamDelta};

/// The most MUR asks for on its own. A runaway reply is billed up to the
/// ceiling, so a model that can write more needs `max_tokens:` to do it.
pub const AUTO_CEILING: u32 = 128_000;

/// Providers whose API rejects a request without the field.
const CEILING_REQUIRED: &[&str] = &["anthropic", "claude"];

/// Vendors that stop well below the model's maximum when the field is absent.
const LOW_DEFAULT_VENDORS: &[&str] = &["deepseek"];

/// Bytes per token when checking that prompt and ceiling fit the window. Lower
/// than the usual 4, so the prompt is over-counted rather than under-counted.
const BYTES_PER_TOKEN: usize = 3;

/// What one image counts as in that check, in bytes of text.
const IMAGE_BYTES: usize = 15_000;

/// Retries per call. The final refusal still teaches future calls.
const MAX_RETRIES: u32 = 2;

/// In Anthropic's refusal of a prompt that leaves too little room: `input
/// length and max_tokens exceed context limit: 150000 + 64000 > 200000, …`.
const OVER_WINDOW: &str = "exceed context limit";

static CATALOG: CatalogCache = CatalogCache::new();

/// What providers' answers taught this process, per model. Process-wide
/// because a fallback chain builds a new client for every request.
static LEARNED: Mutex<BTreeMap<String, Learned>> = Mutex::new(BTreeMap::new());

#[derive(Debug, Clone, Copy, Default)]
struct Learned {
    /// A reply hit the guessed ceiling, so the guess was too small.
    raise: bool,
    /// The smallest maximum the provider named when it refused a larger one.
    max: Option<u32>,
    /// The provider refused MUR's own choice without naming a maximum.
    refused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Configured,
    Catalog,
    Guess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ceiling {
    tokens: u32,
    source: Source,
    context: Option<u64>,
}

impl Ceiling {
    /// The ceiling for this prompt: no more than the window has left, because
    /// older models refuse a request whose prompt and ceiling exceed it. Never
    /// less than [`GUESSED_CEILING`], which MUR always sent, and never applied
    /// to a value the user chose.
    fn fit(&self, req: &LlmRequest) -> u32 {
        let Some(context) = self.context.filter(|_| self.source != Source::Configured) else {
            return self.tokens;
        };
        let left = context.saturating_sub(prompt_tokens(req));
        let left = u32::try_from(left).unwrap_or(u32::MAX);
        self.tokens.min(left.max(GUESSED_CEILING))
    }
}

fn prompt_tokens(req: &LlmRequest) -> u64 {
    let messages: usize = req
        .messages
        .iter()
        .map(|m| match m {
            RichMessage::Text { content, .. } | RichMessage::TurnContext { content } => {
                content.len()
            }
            RichMessage::ImageText { text, .. } => text.len() + IMAGE_BYTES,
            RichMessage::ToolUse { text, calls } => {
                text.as_deref().map_or(0, str::len)
                    + calls
                        .iter()
                        .map(|c| c.input.to_string().len())
                        .sum::<usize>()
            }
            RichMessage::ToolResults { results } => results
                .iter()
                .map(|r| r.content.len() + r.images.len() * IMAGE_BYTES)
                .sum(),
            RichMessage::TurnLedger { turn, memory } => {
                crate::turn_ledger::render_memory(*turn, memory).len()
            }
        })
        .sum();
    let tools: usize = req
        .tools
        .iter()
        .map(|t| t.description.len() + t.input_schema.to_string().len())
        .sum();
    ((messages + tools) / BYTES_PER_TOKEN) as u64
}

fn listed(entry: &ModelEntry, catalog: &Catalog) -> Option<ModelLimits> {
    let vendors = entry.catalog_vendors();
    vendors.iter().find_map(|v| catalog.limits(v, &entry.model))
}

/// Decide the ceiling for `entry`. `None` = send no value.
fn resolve(entry: &ModelEntry, catalog: Option<&Catalog>, learned: Learned) -> Option<Ceiling> {
    let vendors = entry.catalog_vendors();
    let listed = catalog.and_then(|c| listed(entry, c));
    let required = CEILING_REQUIRED.contains(&entry.provider.as_str());
    // After an unnamed refusal: less, or nothing where the API allows that.
    let most = if learned.refused {
        GUESSED_CEILING
    } else {
        AUTO_CEILING
    };
    let low_default = vendors
        .iter()
        .any(|v| LOW_DEFAULT_VENDORS.contains(&v.as_str()));
    let wanted = required || (low_default && !learned.refused);
    let maximum = listed.and_then(|l| l.output).filter(|_| wanted);
    // A zero is a typo no provider accepts, so it counts as unset.
    let (tokens, source) = if let Some(n) = entry.max_tokens.filter(|n| *n > 0) {
        (n, Source::Configured)
    } else if let Some(n) = maximum {
        (u32::try_from(n).unwrap_or(most).min(most), Source::Catalog)
    } else if required {
        let n = if learned.raise { most } else { GUESSED_CEILING };
        (n, Source::Guess)
    } else {
        return None;
    };
    Some(Ceiling {
        tokens: learned.max.map_or(tokens, |m| tokens.min(m)),
        source,
        context: entry
            .context_window
            .or_else(|| listed.and_then(|l| l.context)),
    })
}

fn model_key(entry: &ModelEntry) -> String {
    let url = entry.base_url.as_deref().unwrap_or_default();
    format!("{}|{url}|{}", entry.provider, entry.model)
}

fn learned(entry: &ModelEntry) -> Learned {
    let all = LEARNED.lock().unwrap_or_else(|e| e.into_inner());
    all.get(&model_key(entry)).copied().unwrap_or_default()
}

fn learn(entry: &ModelEntry, change: impl FnOnce(&mut Learned)) {
    let mut all = LEARNED.lock().unwrap_or_else(|e| e.into_inner());
    change(all.entry(model_key(entry)).or_default());
}

fn ceiling_for(entry: &ModelEntry, mur_home: &Path) -> Option<Ceiling> {
    resolve(entry, CATALOG.get(mur_home).as_deref(), learned(entry))
}

/// The ceiling MUR sends for `entry`, or `None` when it sends none.
pub(crate) fn output_ceiling(entry: &ModelEntry, mur_home: &Path) -> Option<u32> {
    ceiling_for(entry, mur_home).map(|c| c.tokens)
}

/// The context window the cached catalog lists for `entry`.
pub(crate) fn listed_context(entry: &ModelEntry, mur_home: &Path) -> Option<u64> {
    let catalog = CATALOG.get(mur_home)?;
    listed(entry, &catalog).and_then(|l| l.context)
}

/// One line for `mur model show`: the ceiling and where it comes from.
pub fn describe(entry: &ModelEntry, mur_home: &Path) -> String {
    match ceiling_for(entry, mur_home) {
        None => "the provider's default (MUR sends no limit)".into(),
        Some(c) => {
            let from = match c.source {
                Source::Configured => "max_tokens in models.yaml",
                Source::Catalog => "models.dev catalog",
                Source::Guess => "default for an unlisted model, raised when a reply hits it",
            };
            format!("{} tokens per response ({from})", c.tokens)
        }
    }
}

/// Read the catalog now, so a sandbox that later hides the file does not matter.
pub(crate) fn load_catalog(mur_home: &Path) {
    CATALOG.get(mur_home);
}

/// The maximum in Anthropic's refusal: `max_tokens: 128001 > 128000, which is
/// the maximum allowed number of output tokens for …`.
fn named_maximum(body: &str) -> Option<u32> {
    let rest = body.split_once("max_tokens: ")?.1.split_once(" > ")?.1;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// Learn from a refused request. Returns the most to ask for instead, or
/// `None` when the refusal is not about a ceiling MUR may lower.
fn learn_refusal(entry: &ModelEntry, source: Source, sent: u32, body: &str) -> Option<u32> {
    if !body.contains("max_tokens") {
        return None;
    }
    if let Some(m) = named_maximum(body).filter(|m| (1..sent).contains(m)) {
        learn(entry, |l| l.max = Some(l.max.map_or(m, |old| old.min(m))));
        return Some(m);
    }
    if source == Source::Configured {
        return None;
    }
    // A full window is about this prompt. The next one may be shorter.
    if !body.contains(OVER_WINDOW) {
        learn(entry, |l| l.refused = true);
    }
    Some(GUESSED_CEILING)
}

struct OutputCeiling {
    inner: Arc<dyn LlmClient>,
    entry: ModelEntry,
    mur_home: PathBuf,
}

impl OutputCeiling {
    /// What to send with `req`, at most `most`, and who chose it. `None` when
    /// the request names its own value or this model is sent none.
    fn ask(&self, req: &LlmRequest, most: u32) -> Option<(u32, Source)> {
        let ceiling =
            ceiling_for(&self.entry, &self.mur_home).filter(|_| req.max_tokens.is_none())?;
        Some((ceiling.fit(req).min(most), ceiling.source))
    }

    async fn call(
        &self,
        req: LlmRequest,
        sink: Option<tokio::sync::mpsc::Sender<StreamDelta>>,
    ) -> Result<LlmResponse, LlmError> {
        let mut asked = self.ask(&req, u32::MAX);
        let mut retries = 0;
        loop {
            let mut attempt = req.clone();
            attempt.max_tokens = req.max_tokens.or(asked.map(|(n, _)| n));
            tracing::debug!(model = %self.entry.model, max_tokens = attempt.max_tokens, ?asked);
            let result = match &sink {
                Some(s) => self.inner.generate_stream(attempt, s.clone()).await,
                None => self.inner.generate(attempt).await,
            };
            let Some((sent, source)) = asked else {
                return result;
            };
            match &result {
                Err(LlmError::Rejected(_, body)) => {
                    let Some(most) = learn_refusal(&self.entry, source, sent, body) else {
                        return result;
                    };
                    if retries == MAX_RETRIES {
                        return result;
                    }
                    let next = self.ask(&req, most);
                    // A refusal is free and arrives before any output, so it is
                    // safe to send the request again. It only helps with a
                    // smaller value, or none.
                    if next.is_none_or(|(n, _)| n < sent) {
                        tracing::warn!(
                            model = %self.entry.model,
                            sent,
                            next = next.map(|(n, _)| n),
                            "provider refused this output ceiling; trying a smaller one, or none"
                        );
                        asked = next;
                        retries += 1;
                        continue;
                    }
                }
                Ok(r) if r.stop_reason == StopReason::MaxTokens && source == Source::Guess => {
                    learn(&self.entry, |l| l.raise = true);
                }
                _ => {}
            }
            return result;
        }
    }
}

#[async_trait]
impl LlmClient for OutputCeiling {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        self.call(req, None).await
    }

    fn model_name(&self) -> &str {
        self.inner.model_name()
    }

    fn output_ceiling(&self) -> Option<u32> {
        output_ceiling(&self.entry, &self.mur_home)
    }

    fn history_budget(&self) -> Option<u64> {
        Some(crate::task_runner::history_budget::history_budget(
            &self.entry,
            &self.mur_home,
        ))
    }

    async fn generate_stream(
        &self,
        req: LlmRequest,
        sink: tokio::sync::mpsc::Sender<StreamDelta>,
    ) -> Result<LlmResponse, LlmError> {
        self.call(req, Some(sink)).await
    }
}

/// Wrap `inner` so requests without their own `max_tokens` get this model's.
pub(crate) fn with_output_ceiling(
    inner: Arc<dyn LlmClient>,
    entry: &ModelEntry,
    mur_home: &Path,
) -> Arc<dyn LlmClient> {
    Arc::new(OutputCeiling {
        inner,
        entry: entry.clone(),
        mur_home: mur_home.to_path_buf(),
    })
}

#[cfg(test)]
mod tests;

/// End to end through the real builder and the real provider clients: what
/// matters is the JSON on the wire, not what the wrapper hands its inner.
#[cfg(test)]
pub(super) mod wire_tests {
    use crate::llm::client_builder::build_client_from_entry;
    use crate::llm::{LlmRequest, RichMessage};
    use crate::profile::Profile;
    use mur_common::agent::AgentProfile;
    use mur_common::model::ModelEntry;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Per-wait bound for the loopback wire tests, so they fail instead of
    /// waiting forever (#2634). It is applied separately to the client call
    /// and then to the server task, so a fully stuck test can take up to
    /// twice this long before failing. A healthy run finishes in
    /// milliseconds; each bound only has to outlast a loaded CI box.
    pub(in crate::llm) const WIRE_TEST_DEADLINE: std::time::Duration =
        std::time::Duration::from_secs(30);

    /// Serve one request, return its JSON body, answer 400 so the client
    /// gives up at once instead of parsing a reply this test does not build.
    pub(in crate::llm) async fn capture_body(listener: TcpListener) -> serde_json::Value {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = s.read(&mut chunk).await.unwrap();
            assert!(n > 0, "connection closed before a full request arrived");
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf);
            if let Some(split) = text.find("\r\n\r\n") {
                let len = text[..split]
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                if buf.len() >= split + 4 + len {
                    let _ = s
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                        .await;
                    return serde_json::from_slice(&buf[split + 4..split + 4 + len]).unwrap();
                }
            }
        }
    }

    async fn sent_max_tokens(provider: &str, path: &str, configured: Option<u32>) -> Option<u64> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let entry = ModelEntry {
            provider: provider.into(),
            model: "wire-test-model".into(),
            base_url: Some(format!("http://{addr}{path}")),
            max_tokens: configured,
            ..Default::default()
        };
        let profile = Profile {
            inner: AgentProfile::default_for_tests(),
            agent_home: std::path::PathBuf::from("/tmp/does-not-need-to-exist"),
            digest: String::new(),
            raw_yaml: String::new(),
            system_prompt: None,
        };
        let client = build_client_from_entry(&entry, &profile, std::path::Path::new("/tmp"))
            .await
            .expect("loopback subscription entry builds");
        let server = tokio::spawn(capture_body(listener));
        // The server answers 400 on purpose, so the client's result is not
        // asserted — but it is kept: when the server never sees a request,
        // the client error is the only clue as to why.
        let sent = tokio::time::timeout(
            WIRE_TEST_DEADLINE,
            client.generate(LlmRequest {
                messages: vec![RichMessage::Text {
                    role: "user".into(),
                    content: "hi".into(),
                }],
                ..Default::default()
            }),
        )
        .await;
        let abort = server.abort_handle();
        let body = match tokio::time::timeout(WIRE_TEST_DEADLINE, server).await {
            Ok(joined) => joined.unwrap(),
            Err(_) => {
                abort.abort();
                let client = match sent {
                    Ok(result) => format!("{result:?}"),
                    Err(_) => format!("no result within {WIRE_TEST_DEADLINE:?}"),
                };
                panic!(
                    "loopback server at {addr} got no complete request within \
                     {WIRE_TEST_DEADLINE:?} (is loopback blocked?); client: {client}"
                );
            }
        };
        body.get("max_tokens").and_then(|v| v.as_u64())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn claude_sends_the_registry_value_instead_of_the_builtin_default() {
        assert_eq!(
            sent_max_tokens("claude", "/v1", Some(128_000)).await,
            Some(128_000)
        );
        // Unset still falls back to the Anthropic client's own constant,
        // because that API rejects a request without the field.
        assert_eq!(sent_max_tokens("claude", "/v1", None).await, Some(32_768));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn codex_sends_a_ceiling_only_when_the_registry_names_one() {
        assert_eq!(
            sent_max_tokens("codex", "/codex/v1", Some(128_000)).await,
            Some(128_000)
        );
        assert_eq!(sent_max_tokens("codex", "/codex/v1", None).await, None);
    }
}
