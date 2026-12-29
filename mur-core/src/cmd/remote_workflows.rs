//! Reads the workflow list of the mur server, page by page.

use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::time::Duration;

/// Largest page the server returns; it lowers anything above this.
const PAGE_SIZE: usize = 100;
const TIMEOUT: Duration = Duration::from_secs(10);

/// How often the list is read before giving up on a consistent one.
const MAX_ATTEMPTS: usize = 3;
const RETRY_DELAY: Duration = Duration::from_millis(300);

/// Every workflow the account can see: its own and those teammates shared.
///
/// The whole list or an error. A partial list would hide server changes from
/// the caller. The server pages by offset over the most recently updated
/// first, so a change made between two pages moves entries across them; the
/// list is then read again from the start.
pub(crate) async fn fetch_all(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
) -> Result<Vec<serde_json::Value>> {
    for attempt in 1..=MAX_ATTEMPTS {
        if let Some(all) = read_pages(client, server_url, token).await? {
            return Ok(all);
        }
        if attempt < MAX_ATTEMPTS {
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }
    bail!("the workflow list kept changing while it was read; try again")
}

/// One pass over the pages. `None` when they do not add up to one list.
async fn read_pages(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
) -> Result<Option<Vec<serde_json::Value>>> {
    let mut all = Vec::new();
    let mut ids = HashSet::new();
    let mut expected = None;
    loop {
        let (page, total) = fetch_page(client, server_url, token, all.len()).await?;
        if *expected.get_or_insert(total) != total {
            return Ok(None);
        }
        let last = page.is_empty();
        for item in page {
            let id = item["id"]
                .as_str()
                .context("invalid workflow list response: an entry has no `id`")?;
            // Seen on an earlier page: the entries moved, so one was missed.
            if !ids.insert(id.to_string()) {
                return Ok(None);
            }
            all.push(item);
        }
        if all.len() == total {
            return Ok(Some(all));
        }
        if last || all.len() > total {
            return Ok(None);
        }
    }
}

/// The entries from `offset` on, and how many the server has in total.
async fn fetch_page(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
    offset: usize,
) -> Result<(Vec<serde_json::Value>, usize)> {
    let resp = client
        .get(format!("{server_url}/api/v1/workflows"))
        .query(&[("limit", PAGE_SIZE), ("offset", offset)])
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
    // Without it, a short list cannot be told from a complete one.
    let total = body["meta"]["total"]
        .as_u64()
        .context("invalid workflow list response: no `meta.total`")?;
    let serde_json::Value::Array(page) = body["data"].take() else {
        bail!("invalid workflow list response: `data` is not a list");
    };
    Ok((page, usize::try_from(total)?))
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
            .map(|n| serde_json::json!({"id": format!("id-{n}"), "name": format!("wf-{n}")}))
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

    async fn fetch(server: &MockServer) -> Result<Vec<serde_json::Value>> {
        fetch_all(&reqwest::Client::new(), &server.uri(), "t").await
    }

    /// Entries moved, the total changed, or the list ended early.
    #[tokio::test]
    async fn pages_that_never_add_up_are_an_error() {
        for second in [items(99..129, 130), items(100..131, 131), items(0..0, 130)] {
            let server = MockServer::start().await;
            page(&server, 0, items(0..100, 130)).await;
            page(&server, 100, second).await;
            assert!(fetch(&server).await.is_err());
            let requests = server.received_requests().await.unwrap().len();
            assert_eq!(requests, 2 * MAX_ATTEMPTS);
        }
    }

    #[tokio::test]
    async fn a_list_that_changed_while_it_was_read_is_read_again() {
        let server = MockServer::start().await;
        page(&server, 0, items(0..100, 130)).await;
        Mock::given(query_param("offset", "100"))
            .respond_with(items(99..129, 130))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        page(&server, 100, items(100..130, 130)).await;
        assert_eq!(fetch(&server).await.unwrap().len(), 130);
    }

    #[tokio::test]
    async fn a_list_without_a_total_is_an_error() {
        let server = MockServer::start().await;
        let body = serde_json::json!({"data": [{"id": "a", "name": "demo"}]});
        page(&server, 0, ResponseTemplate::new(200).set_body_json(body)).await;
        assert!(fetch(&server).await.is_err());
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
