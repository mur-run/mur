//! Reading a reply whose content may repeat the secrets in the request's URL.

use super::redact::{ERROR_BODY_MAX, ERROR_BODY_SCAN_MAX, error_body, error_body_within};

/// Shown when the connection failed before the whole reply arrived.
const INCOMPLETE: &str = "[reply incomplete]";

/// The body of a failed `resp`, safe to log; see [`error_body`]. Reading stops
/// once there is enough to show, however much the server sends.
pub async fn error_reply(resp: reqwest::Response, base_url: &str, secrets: &[&str]) -> String {
    let (body, failed) = read_start(resp).await;
    let body = String::from_utf8_lossy(&body);
    if !failed {
        return error_body(&body, base_url, secrets);
    }
    let room = ERROR_BODY_MAX - INCOMPLETE.len() - 1;
    let shown = error_body_within(room, &body, base_url, secrets);
    format!("{shown} {INCOMPLETE}").trim_start().into()
}

/// The part of the body that [`error_body`] looks at, and whether reading it
/// failed. One byte over, so that it can tell that something was left out.
async fn read_start(mut resp: reqwest::Response) -> (Vec<u8>, bool) {
    let mut body = Vec::new();
    while body.len() <= ERROR_BODY_SCAN_MAX {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let room = ERROR_BODY_SCAN_MAX + 1 - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            Ok(None) => return (body, false),
            Err(_) => return (body, true),
        }
    }
    (body, false)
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

    /// The reply of a server that sends `head`, then `body`: over and over if
    /// `endless`, or else once before it closes the connection.
    async fn reply(head: &'static str, body: &'static [u8], endless: bool) -> reqwest::Response {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let _ = conn.read(&mut [0; 1024]).await;
            let _ = conn.write_all(head.as_bytes()).await;
            while conn.write_all(body).await.is_ok() && endless {}
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        client.get(&url).send().await.unwrap()
    }

    /// The server never finishes its reply, so this only ends if reading does.
    #[tokio::test]
    async fn only_the_start_of_an_endless_error_reply_is_read() {
        let resp = reply("HTTP/1.1 502 Bad Gateway\r\n\r\n", &[b'x'; 4099], true).await;
        let limit = std::time::Duration::from_secs(20);
        let (body, failed) = tokio::time::timeout(limit, read_start(resp))
            .await
            .expect("kept reading");
        assert_eq!((body.len(), failed), (ERROR_BODY_SCAN_MAX + 1, false));
    }

    #[tokio::test]
    async fn a_reply_that_breaks_off_says_so() {
        const HEAD: &str = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 99\r\n\r\n";
        for (body, want) in [
            (&b"no model"[..], "no model [reply incomplete]"),
            (&b""[..], "[reply incomplete]"),
        ] {
            let resp = reply(HEAD, body, false).await;
            assert_eq!(error_reply(resp, "http://gw.test", &[]).await, want);
        }
        const LONG: &str = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 9999\r\n\r\n";
        let resp = reply(LONG, &[b'x'; ERROR_BODY_MAX], false).await;
        let shown = error_reply(resp, "http://gw.test", &[]).await;
        assert!(shown.ends_with("x… [reply incomplete]"), "{shown}");
        assert_eq!(shown.chars().count(), ERROR_BODY_MAX);
    }
}
