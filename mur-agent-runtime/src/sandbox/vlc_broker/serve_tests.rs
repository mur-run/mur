use super::*;
use mur_common::agent::{FilesystemEntitlement, NetworkOutboundMode, OutboundNetwork};
use mur_vlc::Client;
use std::io::{Seek, Write};

/// A served [`Client`], and the thread that ends when it is dropped.
fn served(
    mut handle: impl FnMut(Request) -> Answer + Send + 'static,
) -> (Client, OwnedFd, std::thread::JoinHandle<io::Result<()>>) {
    let (broker, client) = socket::message_pair().unwrap();
    let raw = client.try_clone().unwrap();
    let thread = std::thread::spawn(move || serve(&broker, &mut handle));
    (Client::from_fd(client), raw, thread)
}

fn grants(home: &std::path::Path) -> Grants {
    Grants {
        mur_home: home.into(),
        agent_home: home.join("agents/a"),
        filesystem: FilesystemEntitlement::default(),
        outbound: OutboundNetwork {
            mode: NetworkOutboundMode::Off,
            allow_hosts: vec![],
            allow_ports: vec![],
            protocols: vec![],
            resolve_dns: Default::default(),
        },
    }
}

#[test]
fn a_frame_crosses_as_an_open_file_and_the_broker_ends_with_its_client() {
    let (client, raw, thread) = served(|_| {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(b"png").unwrap();
        f.rewind().unwrap();
        (Reply::Frame, Some(f.into()))
    });
    let mut got = String::new();
    client.snapshot().unwrap().read_to_string(&mut got).unwrap();
    assert_eq!(got, "png");
    drop((client, raw));
    thread.join().unwrap().unwrap();
}

#[test]
fn malformed_requests_are_refused_and_the_broker_keeps_serving() {
    let (client, raw, _thread) = served(|_| (Reply::error("reached"), None));
    let (mine, theirs) = socket::message_pair().unwrap();
    fdpass::send(raw.as_fd(), br#"{"vlm":"new"}"#, &[theirs.as_fd()]).unwrap();
    let mut buf = [0u8; MAX_MESSAGE_BYTES];
    let n = fdpass::recv(mine.as_fd(), &mut buf).unwrap().len;
    assert!(String::from_utf8_lossy(&buf[..n]).contains("malformed"));
    let err = client.status_of(&Request::Status).unwrap_err();
    assert_eq!(err.to_string(), "reached");
}

#[test]
fn a_refused_source_never_reaches_vlc() {
    let home = tempfile::tempdir().unwrap();
    let vlc = Vlc::new(home.path()).unwrap();
    let grants = grants(home.path());
    for source in ["/etc/hosts", "https://example.com/v", "vlc://quit"] {
        let request = Request::Open {
            source: source.into(),
        };
        let (reply, _) = handle(&grants, &vlc, request);
        assert!(matches!(reply, Reply::Error(_)), "{source}: {reply:?}");
    }
    // Starting VLC would have created its private directory.
    assert!(!home.path().join("secrets").exists());
}
