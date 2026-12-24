//! Follow a URL's redirects before VLC does.
//!
//! VLC follows redirects by itself, so checking only the URL the agent gave
//! would let any allowed host send VLC anywhere. The broker walks the chain
//! first, checks every hop, and hands VLC the final URL.
//!
//! Not covered by host name: a server that answers VLC differently than it
//! answered us, and addresses inside the media itself. Those are limited only
//! by VLC's sandbox, which knows ports but not names.

use std::net::{IpAddr, ToSocketAddrs};
use std::time::{Duration, Instant};

use mur_common::agent::OutboundNetwork;
use reqwest::header::LOCATION;
use url::Url;

use super::authorize::authorize_url;

const MAX_REDIRECTS: usize = 5;
const HOP_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
/// Some sites redirect by client; ask as the one that will fetch it.
const USER_AGENT: &str = "VLC/3.0 LibVLC/3.0";

/// The URL `url` ends at, with every hop allowed by `net`.
pub fn settle(net: &OutboundNetwork, url: Url) -> Result<Url, String> {
    settle_with(net, url, refuse_local)
}

fn settle_with(
    net: &OutboundNetwork,
    mut url: Url,
    screen: fn(&Url) -> Result<(), String>,
) -> Result<Url, String> {
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HOP_TIMEOUT)
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + TOTAL_TIMEOUT;
    for _ in 0..=MAX_REDIRECTS {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!("the URL redirects to `{}:`", url.scheme()));
        }
        authorize_url(net, &url)?;
        screen(&url)?;
        if Instant::now() >= deadline {
            return Err("the URL took too long to answer".into());
        }
        // Dropped after the headers: the body is VLC's to fetch.
        let reply = http
            .get(url.clone())
            .send()
            .map_err(|e| format!("cannot reach the URL: {}", e.without_url()))?;
        let next = reply
            .status()
            .is_redirection()
            .then(|| reply.headers().get(LOCATION))
            .flatten();
        let Some(next) = next else {
            return Ok(url);
        };
        url = next
            .to_str()
            .ok()
            .and_then(|n| url.join(n).ok())
            .ok_or("the URL redirects to an invalid address")?;
    }
    Err("the URL redirects too many times".into())
}

/// Refuse this machine and link-local addresses (cloud metadata): the agent's
/// own sandbox decides which local ports it may reach, and VLC has none.
fn refuse_local(url: &Url) -> Result<(), String> {
    let host = url.host_str().ok_or("the URL names no host")?;
    let addrs = url
        .socket_addrs(|| None)
        .or_else(|_| (host, 0).to_socket_addrs().map(Iterator::collect))
        .map_err(|_| format!("cannot resolve {host}"))?;
    if addrs.iter().any(|a| is_local(a.ip())) {
        return Err(format!("{host} is a local address"));
    }
    Ok(())
}

fn is_local(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_unspecified() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unspecified() || ip.is_unicast_link_local(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::agent::NetworkOutboundMode;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn net(hosts: &[&str]) -> OutboundNetwork {
        OutboundNetwork {
            mode: NetworkOutboundMode::Restricted,
            allow_hosts: hosts.iter().map(|h| h.to_string()).collect(),
            allow_ports: vec![],
            protocols: vec![],
            resolve_dns: Default::default(),
        }
    }

    /// Answers one request with `head`.
    fn serve(head: String) -> Url {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v", l.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _ = s.read(&mut [0u8; 4096]);
            let _ = write!(s, "{head}Content-Length: 0\r\nConnection: close\r\n\r\n");
        });
        Url::parse(&url).unwrap()
    }

    /// `127.0.0.1` on the ports of `urls`.
    fn local(urls: &[&Url]) -> OutboundNetwork {
        let mut net = net(&["127.0.0.1"]);
        net.allow_ports = urls.iter().filter_map(|u| u.port()).collect();
        net
    }

    fn redirect_to(target: &str) -> Url {
        serve(format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\n"))
    }

    #[test]
    fn an_allowed_redirect_ends_at_its_target() {
        let end = serve("HTTP/1.1 200 OK\r\n".into());
        let start = redirect_to(end.as_str());
        let net = local(&[&start, &end]);
        assert_eq!(settle_with(&net, start, |_| Ok(())).unwrap(), end);
    }

    #[test]
    fn a_redirect_off_the_allowlist_is_refused() {
        let start = redirect_to("http://elsewhere.example/v");
        let err = settle_with(&local(&[&start]), start, |_| Ok(())).unwrap_err();
        assert!(err.contains("elsewhere.example"), "{err}");
    }

    #[test]
    fn a_redirect_to_another_scheme_is_refused() {
        let start = redirect_to("file:///etc/passwd");
        let err = settle_with(&local(&[&start]), start, |_| Ok(())).unwrap_err();
        assert!(err.contains("file"), "{err}");
    }

    #[test]
    fn local_addresses_are_refused_in_every_spelling() {
        for u in [
            "http://127.0.0.1:8080/",
            "http://localhost/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://0.0.0.0/",
            "http://169.254.169.254/latest",
        ] {
            assert!(refuse_local(&Url::parse(u).unwrap()).is_err(), "{u}");
        }
    }
}
