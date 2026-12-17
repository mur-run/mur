use super::*;
use std::net::TcpListener;

/// The profile fixture the runtime's own tests use, with the transports and
/// the inbound port under test switched on.
fn profile_with(tcp_bind: &str, ports: &[u16], webhook: Option<(&str, u16)>) -> Profile {
    let dir = tempfile::tempdir().unwrap();
    let agent_home = dir.path().join("agents").join("agent_t");
    std::fs::create_dir_all(&agent_home).unwrap();
    let mut yaml: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(include_str!("../../tests/fixtures/profile_stdio.yaml")).unwrap();
    if !tcp_bind.is_empty() {
        yaml["transport"]["tcp"] =
            serde_yaml_ng::from_str(&format!("{{ enabled: true, bind: \"{tcp_bind}\" }}")).unwrap();
    }
    yaml["entitlements"]["network"]["inbound"]["ports"] = serde_yaml_ng::to_value(ports).unwrap();
    if let Some((bind, port)) = webhook {
        yaml["transport"]["webhook"] = serde_yaml_ng::from_str(&format!(
            "{{ enabled: true, bind: \"{bind}\", port: {port}, hmac_secret_ref: \"svc:acct\" }}"
        ))
        .unwrap();
    }
    std::fs::write(
        agent_home.join("profile.yaml"),
        serde_yaml_ng::to_string(&yaml).unwrap(),
    )
    .unwrap();
    std::fs::write(agent_home.join("sys_prompt.md"), "You are a test.").unwrap();
    Profile::load(&agent_home).unwrap()
}

/// Port 0 asks the kernel for an ephemeral port at the bind itself, so no
/// other test can take it between choosing and binding (a probe-then-rebind
/// helper has that window). The entitlement gate compares ports literally,
/// so declaring `0` admits it.
const EPHEMERAL: u16 = 0;

#[test]
fn nothing_is_bound_when_no_listener_is_enabled() {
    let p = profile_with("", &[], None);
    let bound = bind_before_seal(&p).unwrap();
    assert!(bound.tcp.is_none() && bound.webhook.is_none());
}

#[test]
fn the_tcp_listener_is_bound_on_the_configured_address() {
    let p = profile_with(&format!("127.0.0.1:{EPHEMERAL}"), &[EPHEMERAL], None);
    let bound = bind_before_seal(&p).unwrap();
    let l = bound.tcp.expect("tcp listener bound");
    let addr = l.local_addr().unwrap();
    assert!(addr.ip().is_loopback(), "{addr}");
    let port = addr.port();
    assert_ne!(port, EPHEMERAL);
    // Already listening: a second bind on the same port is refused.
    assert!(TcpListener::bind(("127.0.0.1", port)).is_err());
}

#[test]
fn the_webhook_listener_is_bound_on_the_configured_address() {
    let p = profile_with("", &[], Some(("127.0.0.1", EPHEMERAL)));
    let bound = bind_before_seal(&p).unwrap();
    assert!(bound.tcp.is_none());
    // Held, not a temporary: the rebind check below needs it still listening.
    let l = bound.webhook.expect("webhook listener bound");
    let addr = l.local_addr().unwrap();
    assert!(addr.ip().is_loopback(), "{addr}");
    assert_ne!(addr.port(), EPHEMERAL);
    // Already listening: a second bind on the same port is refused.
    assert!(TcpListener::bind(addr).is_err());
}

#[test]
fn a_taken_tcp_port_fails_the_start_naming_the_address() {
    let squatter = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = squatter.local_addr().unwrap().port();
    let p = profile_with(&format!("127.0.0.1:{port}"), &[port], None);
    let err = bind_before_seal(&p)
        .err()
        .expect("bind must fail")
        .to_string();
    assert!(
        err.contains("cannot bind the agent's TCP listener") && err.contains(&port.to_string()),
        "{err}"
    );
}

#[test]
fn a_taken_webhook_port_fails_the_start_naming_the_address() {
    let squatter = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = squatter.local_addr().unwrap().port();
    let p = profile_with("", &[], Some(("127.0.0.1", port)));
    let err = bind_before_seal(&p)
        .err()
        .expect("bind must fail")
        .to_string();
    assert!(
        err.contains("cannot bind the agent's webhook listener") && err.contains(&port.to_string()),
        "{err}"
    );
}

#[test]
fn an_undeclared_tcp_port_keeps_the_entitlement_error() {
    // The gate fails before any bind, so no port is ever taken here.
    let p = profile_with(&format!("127.0.0.1:{EPHEMERAL}"), &[], None);
    let err = bind_before_seal(&p).err().expect("must fail").to_string();
    assert!(err.contains("TCP transport misconfigured"), "{err}");
}
