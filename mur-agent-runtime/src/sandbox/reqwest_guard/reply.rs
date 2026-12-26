//! Reading a reply whose content may repeat the secrets in the request's URL.

use super::redact::{ERROR_BODY_SCAN_MAX, error_body};

/// The body of a failed `resp`, safe to log; see [`error_body`]. Reading stops
/// once there is enough to show, however much the server sends.
pub async fn error_reply(mut resp: reqwest::Response, base_url: &str, secrets: &[&str]) -> String {
    let mut body = Vec::new();
    // One byte over, so that `error_body` can tell that something was left out.
    while body.len() <= ERROR_BODY_SCAN_MAX
        && let Ok(Some(chunk)) = resp.chunk().await
    {
        body.extend_from_slice(&chunk);
    }
    error_body(&String::from_utf8_lossy(&body), base_url, secrets)
}

/// `resp` parsed as JSON. The parser's message quotes a value of the wrong
/// type, so it gets the same masking as an error reply.
pub async fn json_reply<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
    base_url: &str,
    secrets: &[&str],
) -> anyhow::Result<T> {
    let body = resp.bytes().await.map_err(reqwest::Error::without_url)?;
    serde_json::from_slice(&body)
        .map_err(|e| anyhow::anyhow!(error_body(&e.to_string(), base_url, secrets)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The server never finishes its reply, so this only ends if reading does.
    #[tokio::test]
    async fn an_endless_error_reply_is_not_read_to_its_end() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let _ = conn.read(&mut [0; 1024]).await;
            let _ = conn.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
            while conn.write_all(&[b'x'; 4096]).await.is_ok() {}
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client.get(&url).send().await.unwrap();
        let limit = std::time::Duration::from_secs(20);
        let shown = tokio::time::timeout(limit, error_reply(resp, &url, &[]))
            .await
            .expect("kept reading");
        assert!(shown.starts_with("xxx") && shown.ends_with('…'), "{shown}");
    }
}
