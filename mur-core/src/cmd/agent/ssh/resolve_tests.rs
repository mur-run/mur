use super::*;

const ED25519_B64: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
const ED25519_FP: &str = "SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU";

#[test]
fn keyscan_output_parses_skipping_comments_garbage_and_duplicates() {
    let out = format!(
        "# github.com:22 SSH-2.0-x\n\
         github.com ssh-ed25519 {ED25519_B64}\n\
         github.com ssh-ed25519 {ED25519_B64}\n\
         github.com ssh-rsa !!notbase64!!\n\
         short line\n"
    );
    let keys = parse_keyscan(&out);
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].fingerprint, ED25519_FP);
    assert_eq!(keys[0].entry.host, "github.com");
    assert_eq!(keys[0].entry.key_type, "ssh-ed25519");
}

#[test]
fn hosts_that_could_be_options_or_lists_are_rejected() {
    for bad in [
        "",
        "-oProxyCommand=x",
        "a b",
        "a,b",
        "a\nb",
        "a/b",
        "..",
        "a..b",
    ] {
        assert!(validate_host(bad).is_err(), "{bad:?}");
    }
    assert!(validate_host("people.example.edu").is_ok());
}

#[test]
fn comment_lookup_needs_exactly_one_match_and_returns_only_the_fingerprint() {
    let listed = format!("ssh-ed25519 {ED25519_B64} deploy@ci\nssh-ed25519 {ED25519_B64} other\n");
    assert_eq!(
        match_comment(&listed, "deploy@ci").unwrap(),
        KeyRef::Resolved {
            fingerprint: ED25519_FP.into(),
            comment: "deploy@ci".into()
        }
    );
    assert!(match_comment(&listed, "missing").is_err());
    let dup = format!("ssh-ed25519 {ED25519_B64} same\nssh-ed25519 {ED25519_B64} same\n");
    assert!(match_comment(&dup, "same").is_err());
}

#[test]
fn a_fingerprint_is_taken_as_is_and_a_malformed_one_is_refused() {
    assert_eq!(
        resolve_key(ED25519_FP).unwrap(),
        KeyRef::Fingerprint(ED25519_FP.into())
    );
    assert!(resolve_key("SHA256:short").is_err());
}

#[test]
fn keyscan_timeout_defaults_to_thirty_seconds() {
    assert_eq!(keyscan_timeout_from(None), DEFAULT_KEYSCAN_TIMEOUT);
    assert_eq!(DEFAULT_KEYSCAN_TIMEOUT, Duration::from_secs(30));
}

#[test]
fn keyscan_timeout_honours_a_positive_override() {
    assert_eq!(keyscan_timeout_from(Some("45")), Duration::from_secs(45));
    assert_eq!(keyscan_timeout_from(Some(" 5 ")), Duration::from_secs(5));
}

#[test]
fn keyscan_timeout_ignores_zero_and_garbage() {
    for bad in ["0", "-3", "abc", ""] {
        assert_eq!(
            keyscan_timeout_from(Some(bad)),
            DEFAULT_KEYSCAN_TIMEOUT,
            "{bad:?}"
        );
    }
}

#[test]
fn keyscan_timeout_is_clamped_to_what_ssh_keyscan_accepts() {
    assert_eq!(
        keyscan_timeout_from(Some("18446744073709551615")),
        MAX_KEYSCAN_TIMEOUT
    );
    assert_eq!(
        keyscan_timeout_from(Some(&(MAX_KEYSCAN_TIMEOUT.as_secs() + 1).to_string())),
        MAX_KEYSCAN_TIMEOUT
    );
    assert_eq!(keyscan_timeout_from(Some("45")), Duration::from_secs(45));
}

#[test]
fn no_keys_message_reports_observation_not_diagnosis_when_port_is_open() {
    let msg = no_keys_message("h.example", 22, Duration::from_secs(30), true);
    assert!(msg.contains("h.example:22"), "{msg}");
    assert!(msg.contains("30s"), "{msg}");
    assert!(msg.contains("TCP connection"), "{msg}");
    assert!(msg.contains("likely"), "{msg}");
    assert!(msg.contains(&format!("{KEYSCAN_TIMEOUT_ENV}=60")), "{msg}");
    assert!(!msg.contains("is the host reachable"), "{msg}");
}

#[test]
fn no_keys_message_suggests_a_value_above_the_current_one() {
    let msg = no_keys_message("h", 22, Duration::from_secs(90), true);
    assert!(msg.contains(&format!("{KEYSCAN_TIMEOUT_ENV}=180")), "{msg}");
    let msg = no_keys_message("h", 22, MAX_KEYSCAN_TIMEOUT, true);
    assert!(!msg.contains(&format!("{KEYSCAN_TIMEOUT_ENV}=")), "{msg}");
}

#[test]
fn no_keys_message_asks_about_reachability_when_port_is_closed() {
    let msg = no_keys_message("h.example", 2222, Duration::from_secs(30), false);
    assert!(msg.contains("h.example:2222"), "{msg}");
    assert!(msg.contains("reachable"), "{msg}");
    assert!(msg.contains("--host-key"), "{msg}");
}

#[test]
fn port_probe_sees_a_real_loopback_listener() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    assert!(port_open_within(
        "127.0.0.1",
        port,
        PORT_PROBE_BUDGET,
        resolve_addrs,
        TcpStream::connect_timeout,
    ));
    drop(listener);
    assert!(!port_open_within(
        "127.0.0.1",
        port,
        PORT_PROBE_BUDGET,
        resolve_addrs,
        TcpStream::connect_timeout,
    ));
}

#[test]
fn port_probe_bounds_a_hanging_resolver_by_the_budget() {
    let budget = Duration::from_millis(200);
    let start = Instant::now();
    let open = port_open_within(
        "h",
        22,
        budget,
        |_, _| {
            std::thread::sleep(Duration::from_secs(5));
            Ok(vec![])
        },
        |_: &SocketAddr, _| Ok(()),
    );
    assert!(!open);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn port_probe_shares_one_deadline_across_addresses() {
    let budget = Duration::from_millis(300);
    let addrs: Vec<SocketAddr> = (1..=10)
        .map(|i| format!("192.0.2.{i}:22").parse().unwrap())
        .collect();
    let start = Instant::now();
    let open = port_open_within(
        "h",
        22,
        budget,
        move |_, _| Ok(addrs),
        |_: &SocketAddr, t: Duration| -> std::io::Result<()> {
            std::thread::sleep(t.min(Duration::from_millis(100)));
            Err(std::io::ErrorKind::TimedOut.into())
        },
    );
    assert!(!open);
    assert!(
        start.elapsed() < Duration::from_millis(900),
        "{:?}",
        start.elapsed()
    );
}

// Observed on macOS for a closed port: `ssh-keyscan -T 3 -p 1 127.0.0.1`
// exits 1 with "write (127.0.0.1): Broken pipe" on stderr and no keys. That
// is an unreachable host, so the reachability hint must win over the
// scanner-failure wording, and stderr is kept only as a note.
#[test]
fn empty_scan_on_a_closed_port_asks_about_reachability_even_when_keyscan_failed() {
    let msg = empty_scan_message(
        "127.0.0.1",
        1,
        Duration::from_secs(3),
        Some("exit status: 1"),
        "write (127.0.0.1): Broken pipe",
        || false,
    );
    assert!(msg.contains("is the host reachable?"), "{msg}");
    assert!(msg.contains("Broken pipe"), "stderr kept as a note: {msg}");
    assert!(!msg.contains("failed for"), "{msg}");
}

#[test]
fn empty_scan_on_an_open_port_with_a_failing_scanner_reports_the_scanner() {
    let msg = empty_scan_message(
        "example.test",
        22,
        Duration::from_secs(30),
        Some("exit status: 1"),
        "usage: ssh-keyscan [-46cDHv] ...",
        || true,
    );
    assert!(msg.contains("failed for example.test:22"), "{msg}");
    assert!(msg.contains("usage:"), "{msg}");
}

#[test]
fn empty_scan_on_an_open_port_with_a_clean_exit_suggests_a_slow_banner() {
    let msg = empty_scan_message(
        "example.test",
        22,
        Duration::from_secs(30),
        None,
        "",
        || true,
    );
    assert_eq!(
        msg,
        no_keys_message("example.test", 22, Duration::from_secs(30), true)
    );
}

#[test]
fn empty_scan_with_a_clean_exit_and_closed_port_needs_no_note() {
    let msg = empty_scan_message(
        "example.test",
        22,
        Duration::from_secs(30),
        None,
        "",
        || false,
    );
    assert_eq!(
        msg,
        no_keys_message("example.test", 22, Duration::from_secs(30), false)
    );
}
