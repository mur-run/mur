//! The model behind co-watching, screen explanation and video analysis: the
//! registry entry named by `roles.media`.
//!
//! What it is sent shows what is on the user's screen, so it has to run on this
//! machine. A loopback address does not prove that: `mur-model-gateway` listens
//! on loopback and forwards to a cloud model, and so can Ollama. See
//! [`LocalMediaModel::from_entry`] and [`LocalMediaModel::check`].

use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use mur_common::llm::{Effort, qwen_enable_thinking};
use mur_common::model::{MEDIA_ROLE, ModelEntry, ModelRegistry};
use reqwest::StatusCode;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};

use super::loopback::is_loopback_base_url;
use crate::sandbox::reqwest_guard::{error_reply, json_reply, url_origin};

/// For questions that must be answered at once if the server is up.
const CHECK_TIMEOUT: Duration = Duration::from_secs(3);
/// For reading the key: a keychain may ask the user first.
const KEY_TIMEOUT: Duration = Duration::from_secs(30);
/// For the first request, which may have to load the model from disk.
pub const LOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// Room for a one-word answer and the few words some models put around it.
const TEST_MAX_TOKENS: u32 = 64;
const TEST_QUESTION: &str = "What colour is this picture? Answer with one English word.";
/// The size of a frame: a server may prepare itself for each new size.
const TEST_PICTURE: (u32, u32) = (896, 504);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LocalMediaError {
    #[error(
        "no model is set for video and screen. Set one that runs on this machine and accepts \
         pictures with `mur model role set media <model>` (`mur model list` shows them), or \
         start MUR Hub to use its built-in model"
    )]
    NotSet,
    #[error("models.yaml cannot be read: {0}. If it was just changed, restart the agent")]
    Registry(String),
    /// It does not run on this machine, or nothing will tell.
    #[error("model `{id}` cannot be used: {why}")]
    Refused { id: String, why: String },
    /// Its server gave no usable answer when asked, which may pass.
    #[error("it could not be checked whether `{model}` runs on this machine: {why}")]
    Unchecked { model: String, why: String },
    #[error("the key of `{model}` cannot be read: {why}")]
    Key { model: String, why: String },
    #[error(
        "the model server at {server} is not answering ({why}). Start it and try again. If the \
         model was added after this agent started, restart the agent"
    )]
    Unreachable { server: String, why: String },
    #[error("`{model}` did not answer within {secs} seconds")]
    TimedOut { model: String, secs: u64 },
    #[error("`{model}` failed: {why}")]
    Failed { model: String, why: String },
    #[error("the picture could not be prepared: {why}")]
    Frame { why: String },
    #[error("`{model}` did not recognise the test picture. Choose a model that accepts pictures")]
    NoVision { model: String },
}

/// One request to the model.
#[derive(Debug, Clone, Copy)]
pub struct Ask<'a> {
    pub system: Option<&'a str>,
    pub text: &'a str,
    pub png: Option<&'a [u8]>,
    pub max_tokens: u32,
    pub temperature: Option<f32>,
    pub timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct LocalMediaModel {
    /// Registry id, for messages.
    id: String,
    /// OpenAI-compatible base, without a trailing slash.
    base_url: String,
    model: String,
    /// The server's own address when it is Ollama: the entry says so, or
    /// [`Self::check`] found out.
    ollama: OnceLock<String>,
    secret: Option<mur_common::secret::SecretRef>,
    /// The value of `secret`, if [`Self::with_key_read`] has read it.
    key: Option<SecretString>,
    http: reqwest::Client,
}

impl LocalMediaModel {
    /// The model the user chose, or the Hub's built-in one while none is
    /// chosen. Call [`Self::check`] before sending it anything.
    pub fn from_home(mur_home: &Path) -> Result<Self, LocalMediaError> {
        let registry = ModelRegistry::load_from(&mur_home.join("models.yaml"))
            .map_err(|e| LocalMediaError::Registry(e.to_string()))?;
        if let Some(role) = registry.roles.get(MEDIA_ROLE) {
            let id = registry.resolve_role(MEDIA_ROLE).ok_or_else(|| {
                refused(
                    &role.primary,
                    "it is no longer in the model registry".into(),
                )
            })?;
            return Self::from_entry(id, &registry.models[id], mur_home);
        }
        Self::bundled(mur_home)
    }

    /// The Hub's built-in model, if the Hub has started it.
    pub fn bundled(mur_home: &Path) -> Result<Self, LocalMediaError> {
        let entry = ModelEntry {
            provider: "local".into(),
            model: mur_common::config::DEFAULT_BUNDLED_MODEL_ID.into(),
            base_url: Some(
                mur_common::local_llm::read_base_url(mur_home).ok_or(LocalMediaError::NotSet)?,
            ),
            ..Default::default()
        };
        Self::from_entry(&entry.model, &entry, mur_home)
    }

    /// Refuses an entry that does not run on this machine, as far as the entry
    /// itself can tell. Sends nothing.
    pub fn from_entry(
        id: &str,
        entry: &ModelEntry,
        mur_home: &Path,
    ) -> Result<Self, LocalMediaError> {
        let refuse = |why: &str| Err(refused(id, why.into()));
        let env = |name: &str| std::env::var(name).ok();
        let base = endpoint(entry, &env, mur_home).filter(|b| is_loopback_base_url(b));
        let Some(base) = base else {
            return refuse("it does not run on this machine");
        };
        if !entry.runs_on_this_machine() {
            // Without `billing` nobody has said what is behind the address.
            return refuse(if entry.billing.is_none() {
                "its entry does not say that it runs on this machine. If it does, and is not a \
                 gateway to a cloud model, set `billing: local` on it in models.yaml"
            } else {
                "it does not run on this machine; its address is a gateway"
            });
        }
        let base = base.trim_end_matches('/');
        // Whatever the entry calls the server: see `check`.
        if is_ollama_cloud_name(&entry.model) {
            return refuse("Ollama runs this model in the cloud");
        }
        let ollama = OnceLock::new();
        if entry.provider == OLLAMA {
            let _ = ollama.set(server_root(base).to_owned());
        }
        // No proxy and no redirects: a frame must not leave this machine.
        let http = super::llm_client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| refused(id, e.to_string()))?;
        Ok(Self {
            id: id.to_owned(),
            base_url: match ollama.get() {
                Some(root) => format!("{root}/v1"),
                None => base.to_owned(),
            },
            model: entry.model.clone(),
            ollama,
            secret: entry.secret.clone(),
            key: None,
            http,
        })
    }

    /// Read the key now, so that no request has to. Blocks for as long as that
    /// takes: a keychain may ask the user first.
    pub fn with_key_read(mut self) -> Result<Self, LocalMediaError> {
        if let Some(secret) = &self.secret {
            let key = secret.resolve_blocking();
            self.key = Some(key.map_err(|e| self.key_unreadable(&e))?);
        }
        Ok(self)
    }

    /// Whether the server answers, and, for Ollama, whether it runs the model
    /// itself. Quick: this never loads the model.
    ///
    /// The server is asked whether it is Ollama, because the entry may not say
    /// so: `provider: openai` names the protocol, and Ollama speaks it too. An
    /// error other than "no such page" leaves the question open, which is an
    /// error here too. A server that answers 200 without an Ollama version is
    /// taken for another server, for which the entry is the user's word. One
    /// that has an Ollama version but does not say where the model runs is
    /// refused.
    pub async fn check(&self) -> Result<(), LocalMediaError> {
        self.check_within(Some(CHECK_TIMEOUT)).await
    }

    /// [`Self::check`] with the time limit of each request. `None`: the caller
    /// has set one for all of it.
    async fn check_within(&self, limit: Option<Duration>) -> Result<(), LocalMediaError> {
        let key = tokio::time::timeout(KEY_TIMEOUT, self.key())
            .await
            .unwrap_or_else(|_| {
                Err(LocalMediaError::Key {
                    model: self.model.clone(),
                    why: format!("no answer within {} seconds", KEY_TIMEOUT.as_secs()),
                })
            })?;
        let key = key.as_ref();
        let root = server_root(&self.base_url);
        let named = self.ollama.get().is_some();
        if !named && !self.may_be_ollama(root, key, limit).await? {
            return Ok(());
        }
        let request = self
            .http
            .post(format!("{root}/api/show"))
            .json(&json!({ "model": self.model }));
        let resp = self.send(within(request, limit), key).await?;
        if resp.status() == StatusCode::NOT_FOUND {
            // Ollama without the model, or something in front of Ollama that
            // hides the page. The model may then run in Ollama's cloud.
            let why = format!(
                "Ollama does not say where this model runs (`404` for `/api/show`). If Ollama \
                 does not have it, run `ollama pull {}`. If a proxy in front of Ollama blocks \
                 that page, allow it",
                self.model
            );
            return Err(refused(&self.id, why));
        }
        let shown = self.reply(resp, key).await;
        let shown = shown.map_err(|why| self.unchecked(why))?;
        // Ollama sets these on a model it forwards to another host.
        let forwarded = ["remote_host", "remote_model"]
            .iter()
            .any(|k| shown[k].as_str().is_some_and(|v| !v.is_empty()));
        if forwarded {
            return Err(refused(
                &self.id,
                "Ollama runs this model on another machine".into(),
            ));
        }
        // Every version of Ollama sends this with a model it has.
        if !shown["details"].is_object() {
            return Err(refused(
                &self.id,
                "Ollama does not say where this model runs (no `details` from `/api/show`). If a \
                 proxy in front of Ollama answers that page itself, let it through"
                    .into(),
            ));
        }
        self.ollama.get_or_init(|| root.to_owned());
        Ok(())
    }

    /// Whether the server at `root` has Ollama's version page. An error means
    /// that it cannot be told: nothing answers there, or not with a yes or no.
    async fn may_be_ollama(
        &self,
        root: &str,
        key: Option<&SecretString>,
        limit: Option<Duration>,
    ) -> Result<bool, LocalMediaError> {
        let request = self.http.get(format!("{root}/api/version"));
        let resp = self.send(within(request, limit), key).await?;
        match resp.status() {
            // Some servers answer 200 to every path.
            s if s.is_success() => {
                let page = resp.bytes().await.map_err(|e| self.unreachable(e))?;
                Ok(serde_json::from_slice::<Value>(&page).is_ok_and(|v| v["version"].is_string()))
            }
            StatusCode::NOT_FOUND
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::NOT_IMPLEMENTED => Ok(false),
            s => {
                let hint = match s {
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                        ". Check the `secret` of the entry"
                    }
                    _ => "",
                };
                Err(self.unchecked(format!(
                    "its server answered `{s}` when asked whether it is Ollama{hint}"
                )))
            }
        }
    }

    async fn send(
        &self,
        mut request: reqwest::RequestBuilder,
        key: Option<&SecretString>,
    ) -> Result<reqwest::Response, LocalMediaError> {
        if let Some(key) = key {
            request = request.bearer_auth(key.expose_secret());
        }
        request.send().await.map_err(|e| self.unreachable(e))
    }

    async fn key(&self) -> Result<Option<SecretString>, LocalMediaError> {
        if self.key.is_some() {
            return Ok(self.key.clone());
        }
        let Some(secret) = &self.secret else {
            return Ok(None);
        };
        // A sealed agent may only have the value read before the seal.
        if let Some(key) = secret.resolve_preseal_cached() {
            return Ok(Some(key));
        }
        let key = secret.resolve().await;
        key.map(Some).map_err(|e| self.key_unreadable(&e))
    }

    /// The text ends up in the conversation, so not `e` itself: that has the
    /// whole command of a `cmd:` secret, where a token can be.
    fn key_unreadable(&self, e: &mur_common::secret::SecretError) -> LocalMediaError {
        LocalMediaError::Key {
            model: self.model.clone(),
            why: e.log_reason(),
        }
    }

    /// [`Self::check`], then send a picture and wait for any answer, so that
    /// the next one is quick. The server may still be busy with a request that
    /// was given up, so the check may take as long as the model.
    pub async fn load(&self) -> Result<(), LocalMediaError> {
        let load = async {
            self.check_within(None).await?;
            self.test_answer().await.map(drop)
        };
        tokio::time::timeout(LOAD_TIMEOUT, load)
            .await
            .unwrap_or_else(|_| Err(self.timed_out(LOAD_TIMEOUT)))
    }

    /// Whether the model can see: it is shown a red picture and asked for the
    /// colour. Loads the model.
    pub async fn check_vision(&self) -> Result<(), LocalMediaError> {
        if says_red(&self.test_answer().await?) {
            Ok(())
        } else {
            Err(LocalMediaError::NoVision {
                model: self.model.clone(),
            })
        }
    }

    async fn test_answer(&self) -> Result<String, LocalMediaError> {
        let png = red_picture().map_err(|why| self.failed(why))?;
        self.ask(Ask {
            system: None,
            text: TEST_QUESTION,
            png: Some(&png),
            max_tokens: TEST_MAX_TOKENS,
            temperature: Some(0.0),
            timeout: LOAD_TIMEOUT,
        })
        .await
    }

    /// The model's answer. An empty one is an error.
    pub async fn ask(&self, ask: Ask<'_>) -> Result<String, LocalMediaError> {
        tokio::time::timeout(ask.timeout, self.answer(&ask))
            .await
            .unwrap_or_else(|_| Err(self.timed_out(ask.timeout)))
    }

    async fn answer(&self, ask: &Ask<'_>) -> Result<String, LocalMediaError> {
        let key = self.key().await?;
        let request = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .json(&self.body(ask));
        let resp = self.send(request, key.as_ref()).await?;
        let reply = self.reply(resp, key.as_ref()).await;
        let reply = reply.map_err(|why| self.failed(why))?;
        reply["choices"][0]["message"]["content"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| self.failed("it returned no text".into()))
    }

    fn body(&self, ask: &Ask<'_>) -> Value {
        let content = match ask.png {
            None => json!(ask.text),
            Some(png) => {
                use base64::Engine;
                let data = base64::engine::general_purpose::STANDARD.encode(png);
                json!([
                    { "type": "text", "text": ask.text },
                    { "type": "image_url",
                      "image_url": { "url": format!("data:image/png;base64,{data}") } }
                ])
            }
        };
        let mut messages = Vec::with_capacity(2);
        if let Some(system) = ask.system {
            messages.push(json!({ "role": "system", "content": system }));
        }
        messages.push(json!({ "role": "user", "content": content }));
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "max_tokens": ask.max_tokens,
        });
        if let Some(t) = ask.temperature {
            body["temperature"] = json!(t);
        }
        // A model that thinks first spends `max_tokens` on it and returns no
        // answer. Ollama and the other servers have different switches.
        if self.ollama.get().is_some() {
            body["reasoning_effort"] = json!("none");
        } else if let Some(on) = qwen_enable_thinking(&self.model, Effort::Low) {
            body["chat_template_kwargs"] = json!({ "enable_thinking": on });
        }
        body
    }

    /// The JSON in `resp`, or what is wrong with it.
    async fn reply(
        &self,
        resp: reqwest::Response,
        key: Option<&SecretString>,
    ) -> Result<Value, String> {
        let secrets: Vec<&str> = key.map(|k| k.expose_secret()).into_iter().collect();
        let status = resp.status();
        if !status.is_success() {
            let body = error_reply(resp, &self.base_url, &secrets).await;
            return Err(format!("{status} {body}"));
        }
        json_reply(resp, &self.base_url, &secrets)
            .await
            .map_err(|e| e.to_string())
    }

    fn unreachable(&self, e: reqwest::Error) -> LocalMediaError {
        LocalMediaError::Unreachable {
            server: url_origin(&self.base_url),
            why: e.without_url().to_string(),
        }
    }

    fn unchecked(&self, why: String) -> LocalMediaError {
        LocalMediaError::Unchecked {
            model: self.model.clone(),
            why,
        }
    }

    fn timed_out(&self, limit: Duration) -> LocalMediaError {
        LocalMediaError::TimedOut {
            model: self.model.clone(),
            secs: limit.as_secs(),
        }
    }

    fn failed(&self, why: String) -> LocalMediaError {
        LocalMediaError::Failed {
            model: self.model.clone(),
            why,
        }
    }
}

const OLLAMA: &str = "ollama";

fn refused(id: &str, why: String) -> LocalMediaError {
    LocalMediaError::Refused {
        id: id.to_owned(),
        why,
    }
}

fn within(request: reqwest::RequestBuilder, limit: Option<Duration>) -> reqwest::RequestBuilder {
    match limit {
        Some(limit) => request.timeout(limit),
        None => request,
    }
}

/// Where the entry is dialled, like the agent's own model
/// (`client_builder::build_bare_client`).
fn endpoint(
    entry: &ModelEntry,
    env: &dyn Fn(&str) -> Option<String>,
    mur_home: &Path,
) -> Option<String> {
    if entry.base_url.is_some() {
        return entry.base_url.clone();
    }
    match entry.provider.as_str() {
        OLLAMA => Some(
            env("OLLAMA_BASE_URL")
                .unwrap_or_else(|| crate::supervisor_runner::OLLAMA_DEFAULT_BASE_URL.to_owned()),
        ),
        "local" => {
            env("MUR_LOCAL_LLM_BASE_URL").or_else(|| mur_common::local_llm::read_base_url(mur_home))
        }
        _ => None,
    }
}

/// `base` without the `/v1` of the OpenAI protocol: where Ollama's own API is.
fn server_root(base: &str) -> &str {
    base.strip_suffix("/v1").unwrap_or(base)
}

/// Whether Ollama reads `name` as a model in its cloud: `x:cloud` or
/// `x:20b-cloud`.
fn is_ollama_cloud_name(name: &str) -> bool {
    name.rsplit_once(':').is_some_and(|(_, tag)| {
        let tag = tag.trim().to_ascii_lowercase();
        !tag.contains('/') && (tag == "cloud" || tag.ends_with("-cloud"))
    })
}

fn says_red(answer: &str) -> bool {
    answer
        .split(|c: char| !c.is_alphabetic())
        .any(|word| word.eq_ignore_ascii_case("red"))
        || answer.contains(['紅', '红'])
}

fn red_picture() -> Result<Vec<u8>, String> {
    let (w, h) = TEST_PICTURE;
    let picture = image::RgbImage::from_pixel(w, h, image::Rgb([220, 20, 20]));
    let mut png = std::io::Cursor::new(Vec::new());
    picture
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(png.into_inner())
}

#[cfg(test)]
#[path = "local_media_tests.rs"]
mod tests;
