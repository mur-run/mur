//! Reads the workflow list of the mur server, page by page.

use anyhow::{Context, Result, bail};
use std::time::Duration;

/// Largest page the server returns; it lowers anything above this.
const PAGE_SIZE: usize = 100;
const TIMEOUT: Duration = Duration::from_secs(10);

/// Every workflow the account can see: its own and those teammates shared.
///
/// All pages or an error. A partial list would hide server changes from the
/// caller.
pub(crate) async fn fetch_all(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
) -> Result<Vec<serde_json::Value>> {
    let mut all = Vec::new();
    loop {
        let resp = client
            .get(format!("{server_url}/api/v1/workflows"))
            .query(&[("limit", PAGE_SIZE), ("offset", all.len())])
            .timeout(TIMEOUT)
            .header("Authorization", format!("Bearer {token}"))
            .header("X-Device-ID", crate::auth::get_device_id())
            .header("X-Device-Name", crate::auth::get_device_name())
            .header("X-Device-OS", crate::auth::get_device_os())
            .send()
            .await
            .context("connect to the mur server")?;
        let status = resp.status();
        if !status.is_success() {
            bail!("listing workflows failed: HTTP {status}");
        }
        let mut body: serde_json::Value = resp
            .json()
            .await
            .context("invalid workflow list response")?;
        // A server that reports no total sent everything it has.
        let total = body["meta"]["total"].as_u64().unwrap_or(0) as usize;
        let serde_json::Value::Array(page) = body["data"].take() else {
            bail!("invalid workflow list response: `data` is not a list");
        };
        let last = page.is_empty();
        all.extend(page);
        if last || all.len() >= total {
            return Ok(all);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn page(server: &MockServer, offset: usize, reply: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path("/api/v1/workflows"))
            .and(query_param("offset", offset.to_string()))
            .respond_with(reply)
            .mount(server)
            .await;
    }

    fn items(range: std::ops::Range<usize>, total: usize) -> ResponseTemplate {
        let data: Vec<_> = range
            .map(|n| serde_json::json!({"name": format!("wf-{n}")}))
            .collect();
        ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"data": data, "meta": {"total": total}}))
    }

    #[tokio::test]
    async fn every_page_is_read() {
        let server = MockServer::start().await;
        page(&server, 0, items(0..100, 130)).await;
        page(&server, 100, items(100..130, 130)).await;
        let all = fetch_all(&reqwest::Client::new(), &server.uri(), "t")
            .await
            .unwrap();
        assert_eq!(all.len(), 130);
        assert_eq!(all[129]["name"], "wf-129");
    }

    #[tokio::test]
    async fn a_failed_page_is_an_error_not_a_short_list() {
        let server = MockServer::start().await;
        page(&server, 0, items(0..100, 130)).await;
        page(&server, 100, ResponseTemplate::new(500)).await;
        assert!(
            fetch_all(&reqwest::Client::new(), &server.uri(), "t")
                .await
                .is_err()
        );
    }

    /// Workflows deleted while the pages are read leave the total too high.
    #[tokio::test]
    async fn an_empty_page_ends_the_list() {
        let server = MockServer::start().await;
        page(&server, 0, items(0..100, 130)).await;
        page(&server, 100, items(0..0, 130)).await;
        let all = fetch_all(&reqwest::Client::new(), &server.uri(), "t")
            .await
            .unwrap();
        assert_eq!(all.len(), 100);
    }

    #[tokio::test]
    async fn an_empty_account_is_not_an_error() {
        let server = MockServer::start().await;
        page(&server, 0, items(0..0, 0)).await;
        assert!(
            fetch_all(&reqwest::Client::new(), &server.uri(), "t")
                .await
                .unwrap()
                .is_empty()
        );
    }
}
