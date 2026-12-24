use super::*;
use tempfile::tempdir;

#[test]
fn require_running_fails_without_lock() {
    let home = tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("agents/nobody")).unwrap();
    let err = dial_method(
        home.path(),
        "nobody",
        "agent/card",
        Value::Null,
        DialMode::RequireRunning,
    )
    .unwrap_err();
    assert!(err.to_string().contains("not running"));
}

#[test]
fn auto_mode_falls_through_to_ephemeral_when_no_lock() {
    // Without a runtime binary on PATH the ephemeral spawn fails
    // with a recognizable error — that's what we assert, since this
    // is a pure unit test.
    let home = tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("agents/nobody")).unwrap();
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.set_var("MUR_AGENT_RUNTIME_BIN", "/does/not/exist");
    let err = dial_method(
        home.path(),
        "nobody",
        "agent/card",
        Value::Null,
        DialMode::Auto,
    )
    .unwrap_err();
    envg.unset_var("MUR_AGENT_RUNTIME_BIN");
    let msg = err.to_string();
    assert!(
        msg.contains("runtime binary not found")
            || msg.contains("spawn")
            || msg.contains("attestation"),
        "unexpected error: {msg}"
    );
}

#[test]
fn dial_gates_channel_delegate_on_stale_proto() {
    let tmp = tempfile::TempDir::new().unwrap();
    let adir = tmp.path().join("agents").join("rustsmith");
    std::fs::create_dir_all(&adir).unwrap();
    // Old lock: proto_version absent → 0 < channel/delegate's min (1).
    std::fs::write(
        adir.join("running.lock"),
        r#"{"schema":1,"uuid":"u",
          "name":"rustsmith","pid":1,"ppid":1,"started_at":"t",
          "binary_version":"old","transports":{"stdio":true,
          "unix_socket":"/nonexistent.sock"},"card_digest":"d","capabilities":[]}"#,
    )
    .unwrap();

    let err = dial_method(
        tmp.path(),
        "rustsmith",
        "channel/delegate",
        serde_json::json!({}),
        DialMode::RequireRunning,
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("stale runtime"), "got: {msg}");
    assert!(msg.contains("mur agent restart rustsmith"), "got: {msg}");
    // It must NOT have tried to connect to the (nonexistent) socket.
    assert!(
        !msg.contains("connect"),
        "gate should fire before dialing: {msg}"
    );
}

#[test]
fn dial_does_not_gate_ungated_method() {
    // message/send (min 0) on the same stale lock must NOT be proto-gated
    // (it will fail later for a different reason — socket — which is fine).
    let tmp = tempfile::TempDir::new().unwrap();
    let adir = tmp.path().join("agents").join("a");
    std::fs::create_dir_all(&adir).unwrap();
    std::fs::write(
        adir.join("running.lock"),
        r#"{"schema":1,"uuid":"u","name":"a",
          "pid":1,"ppid":1,"started_at":"t","binary_version":"old",
          "transports":{"stdio":true,"unix_socket":"/nonexistent.sock"},
          "card_digest":"d","capabilities":[]}"#,
    )
    .unwrap();
    let err = dial_method(
        tmp.path(),
        "a",
        "message/send",
        serde_json::json!({}),
        DialMode::RequireRunning,
    )
    .unwrap_err();
    assert!(
        !err.to_string().contains("stale runtime"),
        "must not gate message/send"
    );
}

// ---------------------------------------------------------------------------
// canonicalize_agent_name (#2208)
// ---------------------------------------------------------------------------

fn make_agent(home: &std::path::Path, dir: &str) {
    let d = home.join("agents").join(dir);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("profile.yaml"), format!("name: {dir}\n")).unwrap();
}

/// The regression: on a case-insensitive filesystem `agents/Mur/profile.yaml`
/// "exists" when the directory is `mur`, and the old exact-match probe handed
/// `Mur` back. The listing is the source of truth on every filesystem.
#[test]
fn canonicalize_returns_on_disk_spelling() {
    let home = tempdir().unwrap();
    make_agent(home.path(), "mur");
    assert_eq!(canonicalize_agent_name(home.path(), "Mur"), "mur");
    assert_eq!(canonicalize_agent_name(home.path(), "MUR"), "mur");
    assert_eq!(canonicalize_agent_name(home.path(), "mur"), "mur");
}

#[test]
fn canonicalize_leaves_unknown_names_unchanged() {
    let home = tempdir().unwrap();
    assert_eq!(canonicalize_agent_name(home.path(), "Ghost"), "Ghost");
    make_agent(home.path(), "mur");
    assert_eq!(canonicalize_agent_name(home.path(), "Ghost"), "Ghost");
}

/// A directory without `profile.yaml` is not an agent.
#[test]
fn canonicalize_ignores_dirs_without_profile() {
    let home = tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("agents").join("mur")).unwrap();
    assert_eq!(canonicalize_agent_name(home.path(), "Mur"), "Mur");
}

/// Two case variants can only coexist on a case-sensitive filesystem. Exact
/// spelling wins; with none exact it is ambiguous and the input comes back.
#[test]
fn canonicalize_case_variants_exact_wins_else_ambiguous() {
    let home = tempdir().unwrap();
    make_agent(home.path(), "mur");
    let variant = home.path().join("agents").join("Mur");
    if variant.exists() {
        return; // case-insensitive filesystem: the scenario cannot exist
    }
    make_agent(home.path(), "Mur");
    assert_eq!(canonicalize_agent_name(home.path(), "mur"), "mur");
    assert_eq!(canonicalize_agent_name(home.path(), "Mur"), "Mur");
    assert_eq!(canonicalize_agent_name(home.path(), "MUR"), "MUR");
}

// ---------------------------------------------------------------------------
// match_agent_name: the pure selection both resolvers share (#2205 review)
// ---------------------------------------------------------------------------

fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn match_agent_name_exact_wins_over_case_variants() {
    let n = names(&["Reviewer", "reviewer"]);
    assert_eq!(
        match_agent_name(&n, "reviewer"),
        NameMatch::Found("reviewer".into())
    );
    assert_eq!(
        match_agent_name(&n, "Reviewer"),
        NameMatch::Found("Reviewer".into())
    );
}

#[test]
fn match_agent_name_single_fold_resolves() {
    let n = names(&["reviewer", "mur"]);
    assert_eq!(
        match_agent_name(&n, "REVIEWER"),
        NameMatch::Found("reviewer".into())
    );
}

/// The bug: with two case variants and no exact match the first `read_dir`
/// entry used to win. Both orders must report ambiguity.
#[test]
fn match_agent_name_several_folds_is_ambiguous_in_any_order() {
    for order in [["Reviewer", "reviewer"], ["reviewer", "Reviewer"]] {
        match match_agent_name(&names(&order), "REVIEWER") {
            NameMatch::Ambiguous(mut c) => {
                c.sort();
                assert_eq!(c, names(&["Reviewer", "reviewer"]));
            }
            other => panic!("expected Ambiguous, got {other:?}"),
        }
    }
}

#[test]
fn match_agent_name_missing() {
    assert_eq!(
        match_agent_name(&names(&["mur"]), "ghost"),
        NameMatch::Missing
    );
}

// ---------------------------------------------------------------------------
// Owner proof on owner methods (#2488)
// ---------------------------------------------------------------------------

/// A running agent `name` whose socket records the one request it gets and
/// answers it. Returns the captured request.
#[cfg(unix)]
fn capture_one(home: &std::path::Path, name: &str, method: &str) -> Value {
    capture(home, name, || {
        dial_method(home, name, method, Value::Null, DialMode::RequireRunning).unwrap();
    })
}

/// [`capture_one`] for any client: `act` is what sends the request.
#[cfg(unix)]
fn capture(home: &std::path::Path, name: &str, act: impl FnOnce()) -> Value {
    use std::io::{BufRead, BufReader, Write};
    let adir = home.join("agents").join(name);
    std::fs::create_dir_all(&adir).unwrap();
    std::fs::write(adir.join("profile.yaml"), format!("name: {name}\n")).unwrap();
    // sun_path is short on macOS; keep the socket path brief.
    let sdir = tempfile::Builder::new()
        .prefix("oc")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = sdir.path().join("s");
    let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let lock = serde_json::json!({
        "schema": 1, "uuid": "u", "name": name, "pid": std::process::id(), "ppid": 1,
        "started_at": "t", "binary_version": "v",
        "proto_version": mur_common::build::A2A_PROTO_VERSION,
        "transports": {"stdio": false, "unix_socket": sock.to_str().unwrap()},
        "card_digest": "d", "capabilities": []
    });
    std::fs::write(adir.join("running.lock"), lock.to_string()).unwrap();
    let srv = std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(s.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        let req: Value = serde_json::from_str(&line).unwrap();
        let resp = serde_json::json!({"jsonrpc": "2.0", "id": req["id"], "result": {}});
        (&s).write_all(format!("{resp}\n").as_bytes()).unwrap();
        req
    });
    act();
    let req = srv.join().unwrap();
    drop(sdir);
    req
}

#[cfg(unix)]
#[test]
fn owner_methods_carry_a_proof_bound_to_the_agent_and_never_the_token() {
    let home = tempdir().unwrap();
    let token = mur_common::hitl::approval_token::load_or_create(home.path()).unwrap();
    let req = capture_one(home.path(), "alice", "tasks/cancel");
    let sent = req["params"][mur_common::owner_call::PARAM]
        .as_str()
        .expect("owner proof attached");
    // The proof covers the params the runtime sees once it strips the proof.
    let mut bare = req["params"].clone();
    bare.as_object_mut()
        .unwrap()
        .remove(mur_common::owner_call::PARAM);
    assert!(
        mur_common::owner_call::verify(
            &token,
            "alice",
            "tasks/cancel",
            &bare,
            sent,
            mur_common::owner_call::now_secs()
        )
        .is_ok()
    );
    assert!(!req.to_string().contains(&token), "token must not travel");
}

#[cfg(unix)]
#[test]
fn peer_methods_carry_no_owner_proof() {
    let home = tempdir().unwrap();
    mur_common::hitl::approval_token::load_or_create(home.path()).unwrap();
    let req = capture_one(home.path(), "alice", "agent/card");
    assert!(
        req["params"].get(mur_common::owner_call::PARAM).is_none(),
        "{req}"
    );
}

/// #2498 B1: a runtime that predates the v2 owner proof cannot read it and
/// would answer "does not match this MUR home". The dial must stop first and
/// say "restart the agent" — this is the `mur fleet stop` cancel path.
#[test]
fn dial_gates_owner_methods_on_a_pre_v2_proof_runtime() {
    let tmp = tempfile::TempDir::new().unwrap();
    let adir = tmp.path().join("agents").join("rustsmith");
    std::fs::create_dir_all(&adir).unwrap();
    let old = mur_common::build::OWNER_PROOF_V2_MIN_PROTO - 1;
    let lock = serde_json::json!({
        "schema": 1, "uuid": "u", "name": "rustsmith", "pid": 1, "ppid": 1,
        "started_at": "t", "binary_version": "old", "proto_version": old,
        "transports": {"stdio": true, "unix_socket": "/nonexistent.sock"},
        "card_digest": "d", "capabilities": [],
    });
    std::fs::write(adir.join("running.lock"), lock.to_string()).unwrap();

    for method in ["tasks/cancel", "secret/set", "hitl/pending"] {
        let err = dial_method(
            tmp.path(),
            "rustsmith",
            method,
            serde_json::json!({"id": "t"}),
            DialMode::RequireRunning,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("stale runtime"), "{method}: {msg}");
        assert!(
            msg.contains("mur agent restart rustsmith"),
            "{method}: {msg}"
        );
        assert!(!msg.contains("connect"), "{method}: dialed anyway: {msg}");
    }
}

/// What `alice` got from one surface: the method, the params without the
/// proof, and that the proof holds and the token is nowhere in the request.
#[cfg(unix)]
fn answered(home: &std::path::Path, token: &str, act: impl FnOnce()) -> (String, Value) {
    let req = capture(home, "alice", act);
    assert!(!req.to_string().contains(token), "token must not travel");
    let method = req["method"].as_str().unwrap().to_string();
    let mut params = req["params"].clone();
    let proof = params
        .as_object_mut()
        .unwrap()
        .remove(mur_common::owner_call::PARAM)
        .unwrap_or_else(|| panic!("{method}: unsigned"));
    mur_common::owner_call::verify(
        token,
        "alice",
        &method,
        &params,
        proof.as_str().unwrap(),
        mur_common::owner_call::now_secs(),
    )
    .unwrap_or_else(|e| panic!("{method}: {e}"));
    (method, params)
}

/// Every way this crate answers an approval: signed, carrying what was shown,
/// never the token. The agent picks the socket these go to.
#[cfg(unix)]
#[test]
fn no_surface_sends_the_token_with_its_answer() {
    use crate::cmd::agent::cli::{bg_approve, browser_allow_cmd, stream};
    use mur_common::hitl::shown::{PARAM as SHOWN, of_call, of_parked};
    let home = tempdir().unwrap();
    let home = home.path();
    let token = mur_common::hitl::approval_token::load_or_create(home).unwrap();
    let call = serde_json::json!({
        "hitl_id": "h1", "tool_name": "bash", "tool_input": {"command": "ls"},
    });
    let rt = tokio::runtime::Runtime::new().unwrap();
    for allow in [true, false] {
        // The murmur modal and the auto lanes.
        let (m, p) = answered(home, &token, || {
            let req = stream::HitlRequest::from_params(call.clone()).remove(0);
            rt.block_on(stream::respond_hitl(
                home.to_path_buf(),
                // Typed in another case: signed for the name on disk.
                "Alice".into(),
                req.hitl_id,
                allow,
                "cli",
                req.shown,
            ))
            .unwrap();
        });
        assert_eq!(m, "tool/hitl_respond");
        assert_eq!((&p["allow"], &p["surface"]), (&allow.into(), &"cli".into()));
        assert_eq!(p[SHOWN], of_call(&call));

        // `mur fleet review`, both transports.
        let (m, p) = answered(home, &token, || {
            crate::cmd::fleet::review::driver::deliver_answer(home, "alice", &call, allow);
        });
        assert_eq!(
            (m.as_str(), &p[SHOWN]),
            ("tool/hitl_respond", &of_call(&call).into())
        );

        // `/approve` and `/deny`.
        let (m, p) = answered(home, &token, || {
            bg_approve::respond_for_test(home, "alice", "h1", ("bash", "bash: ls"), allow);
        });
        assert_eq!(m, "tool/hitl_respond");
        assert_eq!(p[SHOWN], of_parked("bash", "bash: ls"));
    }
    // `/browser allow`.
    let (m, p) = answered(home, &token, || {
        browser_allow_cmd::grant_live_for_test(home, "alice", "a.example.com");
    });
    assert_eq!(m, mur_common::egress_event::GRANT_METHOD);
    assert_eq!(p["host"], "a.example.com");
    // The shadow reviewer's records.
    for method in [
        mur_common::hitl::HITL_SHADOW_VERDICT_METHOD,
        mur_common::hitl::HITL_SHADOW_SKIP_METHOD,
    ] {
        let (m, _) = answered(home, &token, || {
            dial_answer(home, "alice", method, serde_json::json!({"hitl_id": "h1"})).unwrap();
        });
        assert_eq!(m, method);
    }
}

/// The daemon forwards whatever method a paired phone names through
/// `dial_method`. That must not come out as the owner's own approval.
#[cfg(unix)]
#[test]
fn a_forwarded_answer_stays_unsigned() {
    let home = tempdir().unwrap();
    let token = mur_common::hitl::approval_token::load_or_create(home.path()).unwrap();
    for method in mur_common::owner_call::ANSWER_METHODS {
        let req = capture_one(home.path(), "alice", method);
        assert!(
            req["params"].get(mur_common::owner_call::PARAM).is_none(),
            "{req}"
        );
        assert!(!req.to_string().contains(&token));
    }
}

#[test]
fn only_an_answer_goes_through_the_answer_door() {
    let home = tempdir().unwrap();
    let e = dial_answer(home.path(), "alice", "secret/set", Value::Null).unwrap_err();
    assert!(e.to_string().contains("not an approval answer"), "{e}");
}

/// An agent still running from before the token was replaced cannot check a
/// proof made with the new one, and would read an answer it does not
/// understand. The dial says "restart" instead of sending it.
#[test]
fn an_answer_to_an_agent_from_before_the_replaced_token_says_restart() {
    let tmp = tempdir().unwrap();
    let adir = tmp.path().join("agents").join("rustsmith");
    std::fs::create_dir_all(&adir).unwrap();
    let lock = serde_json::json!({
        "schema": 1, "uuid": "u", "name": "rustsmith", "pid": 1, "ppid": 1,
        "started_at": "t", "binary_version": "old",
        "proto_version": mur_common::build::APPROVAL_TOKEN_V2_MIN_PROTO - 1,
        "transports": {"stdio": true, "unix_socket": "/nonexistent.sock"},
        "card_digest": "d", "capabilities": [],
    });
    std::fs::write(adir.join("running.lock"), lock.to_string()).unwrap();
    for method in mur_common::owner_call::ANSWER_METHODS {
        let e = dial_answer(tmp.path(), "rustsmith", method, serde_json::json!({})).unwrap_err();
        assert!(e.to_string().contains("mur agent restart rustsmith"), "{e}");
    }
}
