//! HTTP client that talks to mur-server for sync (`/v1/signals/*`).
//!
//! Used by `mur push` (sends outbox contents via `push_batch`) and by
//! `mur fetch` (calls `fetch_pending` → writes to Inbox → `ack`).

use anyhow::{Context, Result, bail};
use mur_common::Signal;
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};

/// HTTP client for the mur-server sync API. Carries a bearer token.
pub struct SyncClient {
    base_url: String,
    token: String,
    http: Client,
}

#[derive(Debug, Serialize)]
struct BatchRequest<'a> {
    signals: &'a [Signal],
}

#[derive(Debug, Serialize)]
struct AckRequest<'a> {
    ids: &'a [String],
}

#[derive(Debug, Deserialize, Clone)]
pub struct BatchResponse {
    pub accepted: Vec<String>,
    pub rejected: Vec<RejectedSignal>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RejectedSignal {
    pub id: String,
    pub reason: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct PendingResponse {
    pub signals: Vec<Signal>,
    pub next_cursor: Option<String>,
}

/// One pending skill draft from `GET /api/v1/core/skills/pending`.
#[derive(Debug, Deserialize, Clone)]
pub struct SkillDraft {
    pub id: String,
    /// Raw SkillManifest JSON from the server.
    pub payload: String,
    pub origin_context: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct PendingSkillDraftsResponse {
    pub drafts: Vec<SkillDraft>,
    pub next_cursor: Option<String>,
}

/// `error_for_status` lets a 3xx through, and the client's redirect policy
/// refuses to follow one to another origin. The server has not acted on that
/// request, so it must not be reported as done.
fn ensure_success(resp: Response, context: &'static str) -> Result<Response> {
    let status = resp.status();
    if status.is_redirection() {
        let target = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("an unnamed location");
        bail!(
            "{context}: {} answered {status}, redirecting to {target}, which was not followed; \
             if the server has moved, set `server.url` to its new address",
            resp.url()
        );
    }
    resp.error_for_status().context(context)
}

impl SyncClient {
    pub fn new(base_url: impl Into<String>, token: impl Into<String>) -> Result<Self> {
        let http = Client::builder()
            .gzip(true)
            .redirect(mur_agent_runtime::sandbox::reqwest_guard::same_origin_redirect_policy())
            .build()
            .context("build reqwest client")?;
        Ok(Self {
            base_url: base_url.into(),
            token: token.into(),
            http,
        })
    }

    pub async fn push_batch(&self, signals: &[Signal]) -> Result<BatchResponse> {
        let url = format!("{}/api/v1/core/signals/batch", self.base_url);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.token)
            .json(&BatchRequest { signals })
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let resp = ensure_success(resp, "push_batch non-2xx")?;
        resp.json::<BatchResponse>()
            .await
            .context("decode BatchResponse")
    }

    pub async fn fetch_pending(&self, cursor: Option<&str>) -> Result<PendingResponse> {
        let url = match cursor {
            Some(c) => format!(
                "{}/api/v1/core/signals/pending?since={}",
                self.base_url,
                urlencoding::encode(c)
            ),
            None => format!("{}/api/v1/core/signals/pending", self.base_url),
        };
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        let resp = ensure_success(resp, "fetch_pending non-2xx")?;
        resp.json::<PendingResponse>()
            .await
            .context("decode PendingResponse")
    }

    pub async fn ack(&self, signal_ids: &[String]) -> Result<()> {
        if signal_ids.is_empty() {
            return Ok(());
        }
        let url = format!("{}/api/v1/core/signals/ack", self.base_url);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.token)
            .json(&AckRequest { ids: signal_ids })
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        ensure_success(resp, "ack non-2xx")?;
        Ok(())
    }

    /// Fetch a page of pending skill drafts proposed by peers.
    pub async fn fetch_pending_skill_drafts(
        &self,
        cursor: Option<&str>,
    ) -> Result<PendingSkillDraftsResponse> {
        let url = match cursor {
            Some(c) => format!("{}/api/v1/core/skills/pending?since={}", self.base_url, c),
            None => format!("{}/api/v1/core/skills/pending", self.base_url),
        };
        let resp = self.http.get(&url).bearer_auth(&self.token).send().await?;
        ensure_success(resp, "fetch_pending_skill_drafts non-2xx")?
            .json()
            .await
            .map_err(anyhow::Error::from)
    }

    /// Acknowledge (accept) a pending skill draft by id.
    pub async fn ack_skill_draft(&self, id: &str) -> Result<()> {
        let url = format!("{}/api/v1/core/skills/{}/ack", self.base_url, id);
        let resp = self.http.post(&url).bearer_auth(&self.token).send().await?;
        ensure_success(resp, "ack_skill_draft non-2xx")?;
        Ok(())
    }

    /// Reject a pending skill draft by id.
    pub async fn reject_skill_draft(&self, id: &str, reason: &str) -> Result<()> {
        let url = format!("{}/api/v1/core/skills/{}/reject", self.base_url, id);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.token)
            .json(&serde_json::json!({ "reason": reason }))
            .send()
            .await?;
        ensure_success(resp, "reject_skill_draft non-2xx")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::{Actor, ActorSource, SIGNAL_SCHEMA_VERSION, Scope, SignalKind, SignalTarget};
    use uuid::Uuid;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn sample_signal() -> Signal {
        Signal {
            id: Uuid::new_v4(),
            emitted_at: chrono::Utc::now(),
            actor: Actor {
                source: ActorSource::CommanderDaemon,
                native_id: "svc-1".into(),
                display_name: None,
                resolved_user_id: None,
            },
            target: SignalTarget::Pattern {
                name: "foo".into(),
                scope: Scope::Personal,
            },
            kind: SignalKind::ExecutionSuccess,
            scope: Scope::Personal,
            confidence: 1.0,
            schema_version: SIGNAL_SCHEMA_VERSION,
            sig: None,
            key_version: 0,
        }
    }

    #[tokio::test]
    async fn push_batch_happy_path() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/core/signals/batch"))
            .and(header("authorization", "Bearer TEST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accepted": ["sig-1"],
                "rejected": []
            })))
            .mount(&server)
            .await;

        let c = SyncClient::new(server.uri(), "TEST").unwrap();
        let r = c.push_batch(&[sample_signal()]).await.unwrap();
        assert_eq!(r.accepted, vec!["sig-1".to_string()]);
        assert!(r.rejected.is_empty());
    }

    #[tokio::test]
    async fn push_batch_returns_rejected() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/core/signals/batch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accepted": ["sig-ok"],
                "rejected": [{"id": "sig-bad", "reason": "dedupe_window"}]
            })))
            .mount(&server)
            .await;

        let c = SyncClient::new(server.uri(), "tok").unwrap();
        let r = c.push_batch(&[sample_signal()]).await.unwrap();
        assert_eq!(r.accepted.len(), 1);
        assert_eq!(r.rejected.len(), 1);
        assert_eq!(r.rejected[0].reason, "dedupe_window");
    }

    #[tokio::test]
    async fn push_batch_non_2xx_is_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/core/signals/batch"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let c = SyncClient::new(server.uri(), "tok").unwrap();
        let err = c.push_batch(&[sample_signal()]).await.unwrap_err();
        let msg = format!("{:#}", err);
        assert!(
            msg.contains("non-2xx"),
            "expected non-2xx context, got: {msg}"
        );
    }

    #[tokio::test]
    async fn fetch_pending_with_cursor_includes_since_param() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/core/signals/pending"))
            .and(query_param("since", "abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "signals": [],
                "next_cursor": null
            })))
            .mount(&server)
            .await;

        let c = SyncClient::new(server.uri(), "tok").unwrap();
        let r = c.fetch_pending(Some("abc")).await.unwrap();
        assert!(r.signals.is_empty());
        assert!(r.next_cursor.is_none());
    }

    #[tokio::test]
    async fn fetch_pending_without_cursor_has_no_query() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/core/signals/pending"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "signals": [],
                "next_cursor": "future-cursor"
            })))
            .mount(&server)
            .await;

        let c = SyncClient::new(server.uri(), "tok").unwrap();
        let r = c.fetch_pending(None).await.unwrap();
        assert_eq!(r.next_cursor.as_deref(), Some("future-cursor"));
    }

    #[tokio::test]
    async fn fetch_pending_returns_signals() {
        let server = MockServer::start().await;
        let sig = sample_signal();
        let sig_json = serde_json::to_value(&sig).unwrap();
        Mock::given(method("GET"))
            .and(path("/api/v1/core/signals/pending"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "signals": [sig_json],
                "next_cursor": null
            })))
            .mount(&server)
            .await;

        let c = SyncClient::new(server.uri(), "tok").unwrap();
        let r = c.fetch_pending(None).await.unwrap();
        assert_eq!(r.signals.len(), 1);
        assert_eq!(r.signals[0].id, sig.id);
    }

    #[tokio::test]
    async fn ack_sends_ids_payload() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/core/signals/ack"))
            .and(header("authorization", "Bearer tok"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let c = SyncClient::new(server.uri(), "tok").unwrap();
        c.ack(&["id-1".into(), "id-2".into()]).await.unwrap();
    }

    #[tokio::test]
    async fn ack_empty_list_is_noop() {
        // MockServer with NO mock mounted — if our code hits the network, wiremock errors
        let server = MockServer::start().await;
        let c = SyncClient::new(server.uri(), "tok").unwrap();
        c.ack(&[]).await.unwrap();
        // No assertion needed — passing means we didn't call the server
    }

    #[tokio::test]
    async fn cursor_with_special_chars_is_url_encoded() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/core/signals/pending"))
            .and(query_param("since", "uuid with spaces/and/slashes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "signals": [],
                "next_cursor": null
            })))
            .mount(&server)
            .await;

        let c = SyncClient::new(server.uri(), "tok").unwrap();
        // If urlencoding breaks, the mock won't match and this will 404 → error
        let r = c
            .fetch_pending(Some("uuid with spaces/and/slashes"))
            .await
            .unwrap();
        assert!(r.signals.is_empty());
    }

    // ─── Skill draft API tests ───────────────────────────────────

    #[tokio::test]
    async fn fetch_pending_skill_drafts_parses_response() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/core/skills/pending"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "drafts": [{"id": "d1", "payload": "{\"name\":\"foo\"}", "origin_context": "chat"}],
                "next_cursor": null
            })))
            .mount(&mock)
            .await;

        let c = SyncClient::new(mock.uri(), "tok").unwrap();
        let r = c.fetch_pending_skill_drafts(None).await.unwrap();
        assert_eq!(r.drafts.len(), 1);
        assert_eq!(r.drafts[0].id, "d1");
    }

    #[tokio::test]
    async fn ack_skill_draft_sends_post() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/core/skills/d1/ack"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&mock)
            .await;

        let c = SyncClient::new(mock.uri(), "tok").unwrap();
        c.ack_skill_draft("d1").await.unwrap();
    }

    // ─── Redirects ───────────────────────────────────────────────

    /// A server that answers every request with a 307 to `location`.
    async fn redirecting_to(location: String) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(307).insert_header("location", location.as_str()))
            .mount(&server)
            .await;
        server
    }

    /// The hop is refused, so the server never recorded the call: reporting
    /// success would lose it.
    #[tokio::test]
    async fn a_refused_redirect_is_an_error_for_every_call() {
        let dest = MockServer::start().await;
        let moved = format!("{}/moved", dest.uri());
        let origin = redirecting_to(moved.clone()).await;
        let c = SyncClient::new(origin.uri(), "tok").unwrap();

        let outcomes = [
            ("push_batch", c.push_batch(&[sample_signal()]).await.err()),
            ("fetch_pending", c.fetch_pending(None).await.err()),
            ("ack", c.ack(&["id-1".into()]).await.err()),
            (
                "fetch_pending_skill_drafts",
                c.fetch_pending_skill_drafts(None).await.err(),
            ),
            ("ack_skill_draft", c.ack_skill_draft("d1").await.err()),
            (
                "reject_skill_draft",
                c.reject_skill_draft("d1", "no").await.err(),
            ),
        ];

        let sent = origin.received_requests().await.unwrap();
        assert_eq!(
            sent.len(),
            outcomes.len(),
            "each call must reach the origin"
        );
        let leaked = dest.received_requests().await.unwrap();
        assert!(leaked.is_empty(), "the second origin saw {leaked:?}");
        let wrong: Vec<String> = outcomes
            .into_iter()
            .filter_map(|(call, err)| match err.map(|e| format!("{e:#}")) {
                None => Some(format!("{call} reported success")),
                Some(msg) if msg.contains("307") && msg.contains(&moved) => None,
                Some(msg) => Some(format!("{call} does not name the redirect: {msg}")),
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[tokio::test]
    async fn a_same_origin_redirect_is_followed() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/core/signals/ack"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", "/moved"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/moved"))
            .and(header("authorization", "Bearer tok"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let c = SyncClient::new(server.uri(), "tok").unwrap();
        c.ack(&["id-1".into()]).await.unwrap();
    }
}
