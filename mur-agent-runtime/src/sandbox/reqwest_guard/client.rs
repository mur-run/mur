use super::policy::{HostGuard, host_is_loopback};

/// Redirects followed for one request before the 3xx is handed back. A custom
/// policy replaces reqwest's default, so its limit (also 10) is restated here.
const MAX_REDIRECTS: usize = 10;

/// May a request for `from` be redirected to `to`? Only within one origin, or
/// from `http` to `https` on the same host with default ports, which exposes
/// nothing the first request had not already sent in the clear.
pub fn may_follow(from: &reqwest::Url, to: &reqwest::Url) -> bool {
    from.origin() == to.origin()
        || (from.scheme() == "http"
            && to.scheme() == "https"
            && from.host_str() == to.host_str()
            && from.port().is_none()
            && to.port().is_none())
}

/// [`may_follow`] as a policy, for a client with no host allowlist that still
/// sends a credential.
pub fn same_origin_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let follow = attempt.previous().len() <= MAX_REDIRECTS
            && attempt
                .previous()
                .last()
                .is_some_and(|from| may_follow(from, attempt.url()));
        if follow {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// An HTTP client that cannot be used unguarded.
///
/// Four things have to hold together for `entitlements.network.outbound` to
/// mean anything, and #1297 happened because they were four separate things a
/// call site had to remember:
///
/// 1. the [`HostGuard`] DNS resolver, which screens hostnames;
/// 2. `.no_proxy()`, because a proxied request resolves the PROXY's host and so
///    never has the allowlist applied to its real destination;
/// 3. a redirect policy that re-checks every hop, because an allowed hostname
///    answering `302 Location: http://127.0.0.1:PORT/` lands on an IP literal
///    that the resolver never sees (confirmed by probe: the body came back);
/// 4. [`HostGuard::check_url`] before each send, which is the only layer that
///    sees the real destination, including IP literals.
///
/// This type owns all four. There is no accessor for the inner
/// `reqwest::Client`, so a holder cannot send a request that skipped the check
/// — the capability is indivisible rather than a convention.
#[derive(Clone, Debug)]
pub struct GuardedHttpClient {
    client: reqwest::Client,
    guard: HostGuard,
    /// Sent only on POSTs whose URL is this machine
    /// ([`Self::with_loopback_headers`]).
    loopback_headers: reqwest::header::HeaderMap,
}

impl GuardedHttpClient {
    /// Wrap `base` with this guard. `base` carries policy that is not about
    /// hosts — timeouts, TLS — so its owner keeps deciding
    /// those; what is added here is everything host enforcement needs.
    pub fn build(base: reqwest::ClientBuilder, guard: HostGuard) -> reqwest::Result<Self> {
        let policy_guard = guard.clone();
        let client = base
            // Here and not left to the caller: through a proxy, neither the
            // resolver nor the redirect policy sees the real destination.
            .no_proxy()
            .dns_resolver(std::sync::Arc::new(guard.clone()))
            // Each hop is judged against the one before it: same origin, or an
            // `http` to `https` upgrade on one host (see `may_follow`). It is
            // then re-checked against the allowlist.
            //
            // A 307/308 re-sends the body, and on a host change reqwest drops
            // only `Authorization`, `Cookie` and a few others. So anything
            // else — an `x-api-key`, a refresh token, a prompt, a session id —
            // would reach whatever host the `Location` names (#3087). A policy
            // cannot edit headers, so the whole hop is refused. That also keeps
            // a request from moving between this machine and another in either
            // direction (#3057, #3086).
            //
            // And a chain ends after MAX_REDIRECTS (#3070).
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                // `previous` includes the URL first requested.
                let previous = attempt.previous();
                if previous.len() > MAX_REDIRECTS
                    || !previous
                        .last()
                        .is_some_and(|from| may_follow(from, attempt.url()))
                {
                    return attempt.stop();
                }
                match policy_guard.check_url(attempt.url()) {
                    Ok(()) => attempt.follow(),
                    // `stop` rather than `error`: the caller then sees the 3xx
                    // and its Location, which says what was refused. An opaque
                    // redirect error would not.
                    Err(_) => attempt.stop(),
                }
            }))
            .build()?;
        Ok(Self {
            client,
            guard,
            loopback_headers: Default::default(),
        })
    }

    /// Add `headers` to every POST whose URL is this machine, and to no other.
    /// Judged on the URL being posted to, not on configuration: a client may
    /// dial an endpoint its model entry does not name (#2951). The redirect
    /// policy in [`Self::build`] keeps them from following a redirect off it.
    pub fn with_loopback_headers(mut self, headers: reqwest::header::HeaderMap) -> Self {
        self.loopback_headers = headers;
        self
    }

    /// A client with no host allowlist, for the paths that have no profile to
    /// resolve one from (`OllamaClient::new`, `*::from_env`, tests). Same
    /// semantics those paths already had; the SSRF screen still applies.
    pub fn unrestricted(base: reqwest::ClientBuilder) -> reqwest::Result<Self> {
        Self::build(base, HostGuard::unrestricted())
    }

    /// Start a POST, or refuse the URL. The check is inside, so a caller cannot
    /// forget it.
    pub fn post(&self, url: &str) -> Result<reqwest::RequestBuilder, String> {
        let url = self.checked(url)?;
        let local = host_is_loopback(&url);
        let rb = self.client.post(url);
        Ok(if local {
            rb.headers(self.loopback_headers.clone())
        } else {
            rb
        })
    }

    /// Start a GET, or refuse the URL.
    pub fn get(&self, url: &str) -> Result<reqwest::RequestBuilder, String> {
        self.checked(url).map(|u| self.client.get(u))
    }

    /// Start a DELETE, or refuse the URL. MCP's session teardown carries the
    /// bearer, so it needs the same check as every POST.
    pub fn delete(&self, url: &str) -> Result<reqwest::RequestBuilder, String> {
        self.checked(url).map(|u| self.client.delete(u))
    }

    fn checked(&self, url: &str) -> Result<reqwest::Url, String> {
        // The URL is left out: unparsed, it has no part known to be safe to show.
        let parsed = reqwest::Url::parse(url).map_err(|e| format!("invalid URL: {e}"))?;
        self.guard.check_url(&parsed)?;
        Ok(parsed)
    }
}

#[cfg(test)]
mod guarded_client_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A listener that answers 200 and reports the first request line it saw.
    async fn echo_listener() -> (std::net::SocketAddr, tokio::sync::oneshot::Receiver<String>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = l.accept().await {
                let mut b = [0u8; 2048];
                let n = s.read(&mut b).await.unwrap_or(0);
                let first = String::from_utf8_lossy(&b[..n])
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = s.flush().await;
                let _ = s.shutdown().await;
                let _ = tx.send(first);
            }
        });
        (addr, rx)
    }

    fn guarded(guard: HostGuard) -> GuardedHttpClient {
        GuardedHttpClient::build(reqwest::Client::builder(), guard).unwrap()
    }

    /// #1297 as reported: an ambient proxy must not receive the request.
    #[tokio::test]
    async fn an_ambient_proxy_never_sees_the_request() {
        let (proxy, proxy_rx) = echo_listener().await;
        let (target, target_rx) = echo_listener().await;
        // No seam here: reqwest reads the proxy from the real environment at
        // build time, so proving it is honoured (or ignored) needs the real
        // variable. The guard serializes that and restores it on unwind.
        let _env = mur_common::test_env::EnvGuard::set([("HTTP_PROXY", format!("http://{proxy}"))]);
        let c = guarded(HostGuard::restricted(vec![]));
        let sent = c.post(&format!("http://{target}/")).unwrap().send().await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), proxy_rx)
                .await
                .is_err(),
            "the proxy must receive nothing"
        );
        sent.expect("the request goes straight to its target");
        assert_eq!(target_rx.await.unwrap(), "POST / HTTP/1.1");
    }

    /// The second bypass, found by probe while comparing options: reqwest does
    /// not call a custom resolver for an IP literal, so before `check_url` an
    /// allowlist of `["api.anthropic.com"]` let `http://127.0.0.1:PORT/` through
    /// with a 200.
    #[test]
    fn an_ip_literal_outside_the_allowlist_is_refused() {
        let c = guarded(HostGuard::restricted(vec!["api.anthropic.com".into()]));
        // 203.0.113.0/24 is TEST-NET-3: a real IP literal that is not
        // loopback, so the loopback exemption does not apply to it.
        let err = c.post("http://203.0.113.5/").unwrap_err();
        assert!(
            err.contains("not in this agent's outbound allowlist"),
            "{err}"
        );
    }

    /// `delete` is checked like `post` and `get`, and reaches a permitted host.
    #[tokio::test]
    async fn delete_is_guarded_and_delivered() {
        let c = guarded(HostGuard::exact(vec!["mcp.example.com".into()]));
        assert!(c.delete("http://203.0.113.5/mcp").is_err());
        let (addr, rx) = echo_listener().await;
        let c = guarded(HostGuard::exact(vec!["127.0.0.1".into()]));
        c.delete(&format!("http://{addr}/mcp"))
            .unwrap()
            .send()
            .await
            .unwrap();
        assert_eq!(rx.await.unwrap(), "DELETE /mcp HTTP/1.1");
    }

    /// And an IP literal that IS named stays reachable — the check is an
    /// allowlist, not a ban on addresses.
    #[test]
    fn an_ip_literal_on_the_allowlist_is_allowed() {
        let c = guarded(HostGuard::restricted(vec!["203.0.113.5".into()]));
        assert!(c.post("http://203.0.113.5/v1/chat").is_ok());
    }

    /// Hostname matching is unchanged: exact and wildcard both still work.
    #[test]
    fn hostname_exact_and_wildcard_behaviour_is_unchanged() {
        let c = guarded(HostGuard::restricted(vec![
            "api.anthropic.com".into(),
            "*.api.example.com".into(),
        ]));
        assert!(c.post("https://api.anthropic.com/v1/messages").is_ok());
        assert!(c.post("https://eu.api.example.com/v1").is_ok());
        assert!(c.post("https://evil.example.com/").is_err());
    }

    /// `Off` denies everything, including a host that would otherwise look
    /// innocuous.
    #[test]
    fn off_denies_every_host() {
        let c = guarded(HostGuard::off());
        assert!(c.post("https://api.anthropic.com/v1/messages").is_err());
        // Loopback included: `Off` means no network, and the loopback
        // exemption must not become a hole in the strictest mode.
        assert!(c.post("http://127.0.0.1:11434/api/chat").is_err());
    }

    /// `Unrestricted` applies no allowlist but keeps the SSRF screen: an agent
    /// with no host policy still must not be steered at cloud metadata.
    #[test]
    fn unrestricted_allows_hosts_but_still_screens_metadata() {
        let c = guarded(HostGuard::unrestricted());
        assert!(c.post("https://anything.example.com/").is_ok());
        let err = c
            .post("http://169.254.169.254/latest/meta-data/")
            .unwrap_err();
        assert!(err.contains("link-local"), "{err}");
        let err6 = c
            .post("http://[::ffff:169.254.169.254]/latest/meta-data/")
            .unwrap_err();
        assert!(err6.contains("link-local"), "{err6}");
    }

    /// **The review's finding.** An allowed hostname answering
    /// `302 Location: http://127.0.0.1:PORT/` used to land on the IP literal:
    /// the pre-send check only ever saw the original URL and the resolver is
    /// never called for a literal. Probed before the fix — the final body came
    /// back as `PWNED`.
    #[tokio::test]
    async fn a_redirect_to_a_host_outside_the_allowlist_is_not_followed() {
        let (dest, dest_rx) = echo_listener().await;
        // The allowed origin, which redirects to that address.
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = origin.accept().await {
                let mut b = [0u8; 1024];
                let _ = s.read(&mut b).await;
                // A NAME, not the loopback literal: loopback is exempt by
                // design (an agent's own model lives there), so the property
                // under test has to be "this host is not on the allowlist".
                let r = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://blocked.example:{}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    dest.port()
                );
                let _ = s.write_all(r.as_bytes()).await;
                let _ = s.flush().await;
                let _ = s.shutdown().await;
            }
        });
        let c = GuardedHttpClient::build(
            reqwest::Client::builder()
                .resolve("allowed.example", origin_addr)
                // Reachable if it were followed, which is the point: the
                // refusal is the allowlist's, not a connection failure.
                .resolve("blocked.example", dest),
            HostGuard::restricted(vec!["allowed.example".into()]),
        )
        .unwrap();
        let resp = c
            .get(&format!("http://allowed.example:{}/", origin_addr.port()))
            .expect("the first hop is allowed")
            .send()
            .await
            .expect("the 3xx itself is returned, not an error");
        assert_eq!(
            resp.status(),
            302,
            "the redirect must be surfaced, not followed"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(400), dest_rx)
                .await
                .is_err(),
            "the redirect target must never be contacted"
        );
    }

    /// Being on the allowlist permits dialling a host, not being sent there.
    #[tokio::test]
    async fn a_redirect_to_another_permitted_host_is_not_followed() {
        let (dest, dest_rx) = echo_listener().await;
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = origin.accept().await {
                let mut b = [0u8; 1024];
                let _ = s.read(&mut b).await;
                let r = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://second.example:{}/moved\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    dest.port()
                );
                let _ = s.write_all(r.as_bytes()).await;
                let _ = s.flush().await;
                let _ = s.shutdown().await;
            }
        });
        let c = GuardedHttpClient::build(
            reqwest::Client::builder()
                .resolve("allowed.example", origin_addr)
                .resolve("second.example", dest),
            // Both hops named, so it is the allowlist permitting the follow.
            HostGuard::restricted(vec!["allowed.example".into(), "second.example".into()]),
        )
        .unwrap();
        let resp = c
            .get(&format!("http://allowed.example:{}/", origin_addr.port()))
            .expect("first hop allowed")
            .send()
            .await
            .expect("the 3xx itself is returned, not an error");
        assert_eq!(resp.status(), 302, "the redirect must be surfaced");
        let reached = tokio::time::timeout(std::time::Duration::from_millis(400), dest_rx).await;
        assert!(reached.is_err(), "the second host saw {reached:?}");
    }

    /// Answers one request with a method-preserving redirect to `location`.
    async fn redirecting_listener(location: String) -> std::net::SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = l.accept().await {
                let mut b = [0u8; 2048];
                let _ = s.read(&mut b).await;
                let r = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(r.as_bytes()).await;
                let _ = s.flush().await;
                let _ = s.shutdown().await;
            }
        });
        addr
    }

    /// Answers 200 and reports the whole request head it saw, lowercased.
    async fn head_listener() -> (std::net::SocketAddr, tokio::sync::oneshot::Receiver<String>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = l.accept().await {
                let mut head = Vec::new();
                let mut b = [0u8; 2048];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut b).await {
                        Ok(n) if n > 0 => head.extend_from_slice(&b[..n]),
                        _ => break,
                    }
                }
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = s.flush().await;
                let _ = s.shutdown().await;
                let _ = tx.send(String::from_utf8_lossy(&head).to_lowercase());
            }
        });
        (addr, rx)
    }

    /// POST to `url` the way an LLM client posts to the local gateway: the
    /// agent header from the client, the retrievable header per request.
    async fn post_as_gateway_client(
        base: reqwest::ClientBuilder,
        guard: HostGuard,
        url: &str,
    ) -> reqwest::Response {
        use mur_compress::store_path::{AGENT_HEADER, RETRIEVABLE_HEADER, RETRIEVABLE_YES};
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(AGENT_HEADER, "scout".parse().unwrap());
        GuardedHttpClient::build(base, guard)
            .unwrap()
            .with_loopback_headers(headers)
            .post(url)
            .expect("the first hop is allowed")
            .header(RETRIEVABLE_HEADER, RETRIEVABLE_YES)
            .send()
            .await
            .expect("a refused redirect is the 3xx itself, not an error")
    }

    /// #3057: the loopback-only headers were chosen for the first URL and then
    /// followed the redirect off the machine, along with the prompt body.
    #[tokio::test]
    async fn a_redirect_from_loopback_to_a_permitted_remote_host_is_not_followed() {
        assert_never_leaves_loopback(1).await;
    }

    /// The hop being left is what decides, not the URL first posted to.
    #[tokio::test]
    async fn a_later_redirect_off_loopback_is_not_followed_either() {
        assert_never_leaves_loopback(2).await;
    }

    /// POST to a local endpoint that redirects to itself until it has answered
    /// `loopback_hops` requests, the last time to a permitted remote host. One
    /// origin throughout, so every hop before the last is followed.
    async fn assert_never_leaves_loopback(loopback_hops: usize) {
        let (dest, dest_rx) = head_listener().await;
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first = l.local_addr().unwrap();
        let answered = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = answered.clone();
        tokio::spawn(async move {
            for hop in 1..=loopback_hops {
                let Ok((mut s, _)) = l.accept().await else {
                    return;
                };
                let location = if hop < loopback_hops {
                    format!("/hop{hop}")
                } else {
                    format!("http://remote.example:{}/v1", dest.port())
                };
                let mut b = [0u8; 2048];
                let _ = s.read(&mut b).await;
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let r = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(r.as_bytes()).await;
                let _ = s.flush().await;
                let _ = s.shutdown().await;
            }
        });
        let resp = post_as_gateway_client(
            reqwest::Client::builder().resolve("remote.example", dest),
            HostGuard::restricted(vec!["remote.example".into()]),
            &format!("http://{first}/v1"),
        )
        .await;
        let leaked = tokio::time::timeout(std::time::Duration::from_millis(400), dest_rx).await;
        assert!(
            leaked.is_err(),
            "the remote host must never be contacted, it saw: {leaked:?}"
        );
        assert_eq!(resp.status(), 307, "the redirect must be surfaced");
        assert_eq!(
            answered.load(std::sync::atomic::Ordering::SeqCst),
            loopback_hops,
            "the redirect off this machine must be the one refused"
        );
    }

    #[test]
    fn only_the_same_origin_or_an_https_upgrade_is_followed() {
        for (from, to, follow) in [
            ("https://a.example/v1", "https://a.example/v2", true),
            ("https://a.example/v1", "https://a.example:443/v2", true),
            ("http://a.example/v1", "https://a.example/v1", true),
            ("https://a.example/v1", "http://a.example/v1", false),
            ("https://a.example/v1", "https://b.example/v1", false),
            ("https://a.example/v1", "https://sub.a.example/v1", false),
            ("https://a.example/v1", "https://a.example:8443/v1", false),
            ("http://a.example:8080/v1", "https://a.example/v1", false),
            ("http://127.0.0.1:1/v1", "http://localhost:1/v1", false),
        ] {
            let (from, to) = (from.parse().unwrap(), to.parse().unwrap());
            assert_eq!(may_follow(&from, &to), follow, "{from} -> {to}");
        }
    }

    /// A redirect within one local origin is followed, headers included.
    #[tokio::test]
    async fn a_redirect_within_a_loopback_origin_is_followed_with_its_headers() {
        let _serial = crate::llm::MOCK_SERVER_LOCK.lock().await;
        let server = httpmock::MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.path("/v1");
                then.status(307).header("location", "/moved");
            })
            .await;
        let moved = server
            .mock_async(|when, then| {
                when.path("/moved")
                    .header("x-mur-agent", "scout")
                    .header_exists("x-mur-retrievable");
                then.status(200);
            })
            .await;
        let resp = post_as_gateway_client(
            reqwest::Client::builder(),
            HostGuard::restricted(vec![]),
            &server.url("/v1"),
        )
        .await;
        assert_eq!(resp.status(), 200);
        moved.assert_async().await;
    }

    /// #3086: the loopback exemption is for URLs the agent was configured with,
    /// not for a `Location` a remote server chose.
    #[tokio::test]
    async fn a_redirect_from_a_remote_host_to_loopback_is_not_followed() {
        let listed = vec!["remote.example".into(), "127.0.0.1".into()];
        for (guard, host) in [
            (
                HostGuard::restricted(vec!["remote.example".into()]),
                "127.0.0.1",
            ),
            // Listing loopback permits dialling it, not being sent there.
            (HostGuard::restricted(listed.clone()), "127.0.0.1"),
            (HostGuard::exact(listed), "127.0.0.1"),
            (HostGuard::unrestricted(), "127.0.0.1"),
            // Other spellings of this machine, which no allowlist screens here.
            (HostGuard::unrestricted(), "[::ffff:127.0.0.1]"),
            (HostGuard::unrestricted(), "localhost."),
            (HostGuard::unrestricted(), "app.localhost"),
        ] {
            let case = format!("{guard:?} -> {host}");
            let (dest, dest_rx) = head_listener().await;
            let origin = redirecting_listener(format!("http://{host}:{}/", dest.port())).await;
            let resp = GuardedHttpClient::build(
                reqwest::Client::builder()
                    .resolve("remote.example", origin)
                    .resolve("localhost.", dest)
                    .resolve("app.localhost", dest),
                guard,
            )
            .unwrap()
            .post(&format!("http://remote.example:{}/v1", origin.port()))
            .expect("the first hop is allowed")
            .send()
            .await;
            let reached =
                tokio::time::timeout(std::time::Duration::from_millis(400), dest_rx).await;
            assert!(reached.is_err(), "{case}: loopback saw {reached:?}");
            let status = resp.expect("the 3xx itself is returned").status();
            assert_eq!(status, 307, "{case}: the redirect must be surfaced");
        }
    }

    /// Redirects every request to itself until `redirects` have been sent, then
    /// answers 200. Counts the requests it received.
    async fn self_redirecting_listener(
        redirects: usize,
    ) -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::Ordering;
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut b = [0u8; 2048];
                let _ = s.read(&mut b).await;
                let head = if count.fetch_add(1, Ordering::SeqCst) < redirects {
                    format!("307 Temporary Redirect\r\nLocation: http://{addr}/")
                } else {
                    "200 OK".to_string()
                };
                let r =
                    format!("HTTP/1.1 {head}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = s.write_all(r.as_bytes()).await;
                let _ = s.shutdown().await;
            }
        });
        (addr, seen)
    }

    /// #3070: a custom policy replaces reqwest's own hop limit, so a loop was
    /// followed until a timeout, if there was one.
    #[tokio::test]
    async fn redirects_are_followed_up_to_the_limit_and_no_further() {
        for (redirects, status) in [(MAX_REDIRECTS, 200), (MAX_REDIRECTS + 20, 307)] {
            let (addr, seen) = self_redirecting_listener(redirects).await;
            let resp = guarded(HostGuard::restricted(vec![]))
                .get(&format!("http://{addr}/"))
                .unwrap()
                .send()
                .await
                .expect("a refused redirect is the 3xx itself, not an error");
            assert_eq!(resp.status(), status, "{redirects} redirects");
            // The first request, plus one per redirect followed.
            let got = seen.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(got, MAX_REDIRECTS + 1, "{redirects} redirects");
        }
    }

    /// POST a message with an API key through an Anthropic client that may reach
    /// `first.example` and `second.example`. The reply is not a valid message,
    /// so only what the listeners saw matters.
    async fn send_with_api_key(base: reqwest::ClientBuilder, url: String) -> Result<(), String> {
        use crate::llm::{LlmClient, LlmRequest, RichMessage, anthropic::AnthropicClient};
        let guard = HostGuard::restricted(vec!["first.example".into(), "second.example".into()]);
        let http = GuardedHttpClient::build(base, guard).unwrap();
        AnthropicClient::new_with_http_client(url, "sk-secret".into(), "m".into(), http)
            .generate(LlmRequest {
                messages: vec![RichMessage::Text {
                    role: "user".into(),
                    content: "hi".into(),
                }],
                ..Default::default()
            })
            .await
            .map(|_| ())
            .map_err(|e| format!("{e:#}"))
    }

    /// #3087: reqwest drops `Authorization` on a cross-host redirect but not
    /// `x-api-key`, so a permitted host could pass the key to another one.
    #[tokio::test]
    async fn an_api_key_does_not_follow_a_redirect_to_another_host() {
        let (dest, dest_rx) = head_listener().await;
        let origin =
            redirecting_listener(format!("http://second.example:{}/v1", dest.port())).await;
        let err = send_with_api_key(
            reqwest::Client::builder()
                .resolve("first.example", origin)
                .resolve("second.example", dest),
            format!("http://first.example:{}", origin.port()),
        )
        .await
        .expect_err("a refused redirect is not an answer");
        // Only the first host answers 307, so it did get the request.
        assert!(err.contains("307"), "got: {err}");
        let reached = tokio::time::timeout(std::time::Duration::from_millis(400), dest_rx).await;
        assert!(reached.is_err(), "the second host saw {reached:?}");
    }

    /// Within one origin the redirect is followed and the key goes with it.
    #[tokio::test]
    async fn an_api_key_follows_a_redirect_within_its_origin() {
        let _serial = crate::llm::MOCK_SERVER_LOCK.lock().await;
        let server = httpmock::MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.path("/v1/messages");
                then.status(307).header("location", "/moved");
            })
            .await;
        let moved = server
            .mock_async(|when, then| {
                when.path("/moved").header("x-api-key", "sk-secret");
                then.status(200);
            })
            .await;
        let _ = send_with_api_key(reqwest::Client::builder(), server.base_url()).await;
        moved.assert_async().await;
    }

    /// Reads one whole request, body included, and reports it lowercased.
    async fn request_listener() -> (std::net::SocketAddr, tokio::sync::oneshot::Receiver<String>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = l.accept().await {
                let mut got = Vec::new();
                let mut b = [0u8; 2048];
                loop {
                    match s.read(&mut b).await {
                        Ok(n) if n > 0 => got.extend_from_slice(&b[..n]),
                        _ => break,
                    }
                    let text = String::from_utf8_lossy(&got).to_lowercase();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    if body.len() >= len {
                        break;
                    }
                }
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = s.shutdown().await;
                let _ = tx.send(String::from_utf8_lossy(&got).to_lowercase());
            }
        });
        (addr, rx)
    }

    /// A 307 re-sends the body, and reqwest strips only its own short list of
    /// headers, so a refresh token or session id would reach the second host.
    #[tokio::test]
    async fn a_refresh_token_does_not_follow_a_redirect_to_another_host() {
        let (dest, dest_rx) = request_listener().await;
        let origin = redirecting_listener(format!("http://second.example:{}/t", dest.port())).await;
        let http = GuardedHttpClient::build(
            reqwest::Client::builder()
                .resolve("first.example", origin)
                .resolve("second.example", dest),
            HostGuard::restricted(vec!["first.example".into(), "second.example".into()]),
        )
        .unwrap();
        let url = format!("http://first.example:{}/t", origin.port());
        let err = crate::oauth::refresh(&http, &url, "cid", "rt-secret")
            .await
            .expect_err("a refused redirect carries no tokens");
        let reached = tokio::time::timeout(std::time::Duration::from_millis(400), dest_rx).await;
        assert!(reached.is_err(), "the second host saw {reached:?}");
        // Only the first host answers 307, so it did get the request.
        let msg = format!("{err:#}");
        assert!(msg.contains("307"), "got: {msg}");
        assert!(msg.contains("http://second.example"), "got: {msg}");
        assert!(!msg.contains("rt-secret"), "got: {msg}");
    }
}
