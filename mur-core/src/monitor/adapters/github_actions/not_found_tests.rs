//! A 404 means different things with and without a credential, and only
//! `fetch` knows which request was sent — so these drive `observe` against a
//! loopback server rather than the pure `classify`.

use std::io::{Read, Write};
use std::net::TcpListener;

use super::*;

/// Answers exactly one request with a 404, then stops.
fn adapter_answering_404() -> (GithubActionsAdapter, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        // Read the whole request head first: closing with unread bytes can
        // reset the connection before the client sees the response.
        let mut head = Vec::new();
        let mut buf = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match conn.read(&mut buf).unwrap() {
                0 => break,
                n => head.extend_from_slice(&buf[..n]),
            }
        }
        conn.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    let adapter = GithubActionsAdapter {
        api_base: format!("http://127.0.0.1:{port}"),
        timeout: Duration::from_secs(5),
    };
    (adapter, server)
}

#[test]
fn anonymous_404_names_the_missing_credential_without_blocking_add() {
    let (adapter, server) = adapter_answering_404();
    let obs = adapter.observe("owner/repo/1", None);
    server.join().unwrap();

    assert_eq!(obs.outcome, Outcome::Unknown);
    let err = obs.adapter_error.unwrap();
    assert!(err.contains("source.credential_ref"), "{err}");
    assert!(err.contains("not proven"), "{err}");
    assert!(
        !obs.credential_failure,
        "a just-dispatched run can 404 too, so `add` must not refuse"
    );
}

#[test]
fn authenticated_404_does_not_claim_the_credential_is_missing() {
    let (adapter, server) = adapter_answering_404();
    let obs = adapter.fetch("owner", "repo", 1, Some("dummy"));
    server.join().unwrap();

    assert_eq!(obs.outcome, Outcome::Unknown);
    let err = obs.adapter_error.unwrap();
    assert!(err.contains("not found (404)"), "{err}");
    assert!(!err.contains("no credential"), "{err}");
}
