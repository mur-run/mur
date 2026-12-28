//! #2498: an owner proof authorizes one exact call, once, for a short window.

use super::proof::{FUTURE_SKEW_SECS, WINDOW_SECS, canonical, proof};
use super::*;
use serde_json::json;

const T: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const NOW: u64 = 1_900_000_000;

fn stamp(issued_at: u64, n: u8) -> Stamp {
    Stamp {
        issued_at,
        nonce: [n; 16],
    }
}

fn set_k() -> Value {
    json!({ "name": "K", "value": "v" })
}

#[test]
fn a_proof_verifies_only_for_its_own_agent_method_and_home() {
    let p = proof(T, "alice", "secret/set", &set_k(), &stamp(NOW, 1));
    assert!(verify(T, "alice", "secret/set", &set_k(), &p, NOW).is_ok());
    for (token, agent, method) in [
        (T, "bob", "secret/set"),
        (T, "alice", "model/set"),
        ("ff", "alice", "secret/set"),
    ] {
        assert_eq!(
            verify(token, agent, method, &set_k(), &p, NOW),
            Err(Refusal::Mismatch),
            "{token} {agent} {method}"
        );
    }
    // No ambiguity at the separator: ("a", "b\0c") is not ("a\0b", "c").
    let s = stamp(NOW, 1);
    assert_ne!(
        proof(T, "a", "b\0c", &Value::Null, &s),
        proof(T, "a\0b", "c", &Value::Null, &s)
    );
}

#[test]
fn a_proof_replayed_with_different_params_is_refused() {
    let p = proof(T, "alice", "secret/set", &set_k(), &stamp(NOW, 1));
    for other in [
        json!({ "name": "K", "value": "attacker" }),
        json!({ "name": "OTHER", "value": "v" }),
        json!({ "name": "K", "value": "v", "extra": true }),
        json!({ "name": "K" }),
        json!({}),
    ] {
        assert_eq!(
            verify(T, "alice", "secret/set", &other, &p, NOW),
            Err(Refusal::Mismatch),
            "{other}"
        );
    }
}

#[test]
fn key_order_does_not_change_the_proof() {
    let a: Value = serde_json::from_str(r#"{"b":1,"a":{"y":[1,{"q":2,"p":3}],"x":"s"}}"#).unwrap();
    let b: Value = serde_json::from_str(r#"{"a":{"x":"s","y":[1,{"p":3,"q":2}]},"b":1}"#).unwrap();
    let (mut ca, mut cb) = (Vec::new(), Vec::new());
    canonical(&a, &mut ca);
    canonical(&b, &mut cb);
    assert_eq!(ca, cb);
    assert_eq!(
        String::from_utf8(ca).unwrap(),
        r#"{"a":{"x":"s","y":[1,{"p":3,"q":2}]},"b":1}"#
    );
    let p = proof(T, "alice", "model/set", &a, &stamp(NOW, 1));
    assert!(verify(T, "alice", "model/set", &b, &p, NOW).is_ok());
}

#[test]
fn a_proof_outside_its_window_is_refused() {
    let p = |at| proof(T, "alice", "secret/set", &set_k(), &stamp(at, 1));
    let v = |at, now| verify(T, "alice", "secret/set", &set_k(), &p(at), now);
    assert!(
        v(NOW, NOW + WINDOW_SECS).is_ok(),
        "last second of the window"
    );
    assert_eq!(v(NOW, NOW + WINDOW_SECS + 1), Err(Refusal::Stale));
    assert!(v(NOW + FUTURE_SKEW_SECS, NOW).is_ok(), "within skew");
    assert_eq!(v(NOW + FUTURE_SKEW_SECS + 1, NOW), Err(Refusal::Stale));
}

#[test]
fn a_forged_stamp_is_a_mismatch_not_stale() {
    // Re-stamping a captured proof to look fresh breaks its MAC.
    let p = proof(T, "alice", "secret/set", &set_k(), &stamp(NOW - 3600, 1));
    let mac = p.rsplit('.').next().unwrap();
    let forged = format!("v2.{NOW}.{}.{mac}", hex::encode([1u8; 16]));
    assert_eq!(
        verify(T, "alice", "secret/set", &set_k(), &forged, NOW),
        Err(Refusal::Mismatch)
    );
}

#[test]
fn a_proof_is_admitted_once() {
    let seen = SeenProofs::default();
    let p = proof(T, "alice", "secret/set", &set_k(), &stamp(NOW, 7));
    let s = verify(T, "alice", "secret/set", &set_k(), &p, NOW).unwrap();
    assert!(seen.admit(&s, NOW));
    let again = verify(T, "alice", "secret/set", &set_k(), &p, NOW + 1).unwrap();
    assert!(!seen.admit(&again, NOW + 1), "the same proof twice");
    // Another nonce is another call.
    assert!(seen.admit(&stamp(NOW, 8), NOW + 1));
}

#[test]
fn the_seen_set_forgets_only_what_is_already_stale() {
    let seen = SeenProofs::default();
    assert!(seen.admit(&stamp(NOW, 1), NOW));
    let horizon = WINDOW_SECS + FUTURE_SKEW_SECS;
    assert!(
        !seen.admit(&stamp(NOW, 1), NOW + horizon),
        "still remembered"
    );
    // Past the horizon verify already refuses it as stale; pruning is safe.
    assert!(seen.admit(&stamp(NOW + horizon + 1, 2), NOW + horizon + 1));
    assert_eq!(seen.len(), 1, "the old entry was pruned");
}

#[test]
fn malformed_and_v1_proofs_are_refused_with_their_reason() {
    let good = proof(T, "alice", "secret/set", &set_k(), &stamp(NOW, 1));
    let v1 = "ab".repeat(32);
    let v = |s: &str| verify(T, "alice", "secret/set", &set_k(), s, NOW);
    assert_eq!(v(&v1), Err(Refusal::Outdated));
    for bad in [
        "",
        "zz",
        &T[..62],
        &good[..good.len() - 2],
        &format!("{good}00"),
        &format!("{good}.x"),
        &good.replacen("v2.", "v3.", 1),
        &good.replacen("v2.", "v2.-", 1),
        &good.replacen("v2.", "v2.+", 1),
    ] {
        assert_eq!(v(bad), Err(Refusal::Malformed), "{bad:?}");
    }
}

#[test]
fn the_token_is_never_sent_and_the_proof_covers_the_sent_params() {
    let home = tempfile::tempdir().unwrap();
    let token = crate::hitl::approval_token::load_or_create(home.path()).unwrap();
    // A stale proof already in the params is replaced, not signed over.
    let mut p = json!({ "name": "K", "value": "v", PARAM: "old" });
    attach(&mut p, home.path(), "alice", "secret/set").unwrap();
    let sent = p[PARAM].as_str().unwrap().to_string();
    assert!(!p.to_string().contains(&token));
    p.as_object_mut().unwrap().remove(PARAM);
    assert_eq!(p, set_k());
    assert!(verify(&token, "alice", "secret/set", &p, &sent, now_secs()).is_ok());
}

#[test]
fn every_attach_mints_a_new_nonce() {
    let home = tempfile::tempdir().unwrap();
    crate::hitl::approval_token::load_or_create(home.path()).unwrap();
    let send = || {
        let mut p = json!({ "id": "t" });
        attach(&mut p, home.path(), "alice", "tasks/cancel").unwrap();
        p[PARAM].as_str().unwrap().to_string()
    };
    assert_ne!(send(), send());
}

#[test]
fn attach_touches_owner_methods_only() {
    let home = tempfile::tempdir().unwrap();
    crate::hitl::approval_token::load_or_create(home.path()).unwrap();
    for m in [
        "message/send",
        "agent/card",
        "channel/delegate",
        "tools/call",
    ] {
        let mut p = json!({});
        attach(&mut p, home.path(), "alice", m).unwrap();
        assert!(p.get(PARAM).is_none(), "{m}");
    }
    let mut null = Value::Null;
    attach(&mut null, home.path(), "alice", "memory/reload").unwrap();
    assert!(null[PARAM].is_string(), "null params become an object");
}

#[test]
fn no_token_yet_sends_the_call_bare() {
    let home = tempfile::tempdir().unwrap();
    let mut p = json!({});
    attach(&mut p, home.path(), "alice", "tasks/cancel").unwrap();
    assert_eq!(p, json!({}));
}

/// #2498 S2(a): the runtime verifies params it re-parsed from the wire, not
/// the sender's `Value`. Floats, escapes, non-BMP text and extreme integers
/// must survive serialize → parse with the same canonical bytes.
#[test]
fn a_proof_survives_the_wire_round_trip() {
    // serde_json's default (fast-path) float parser reads this back as
    // ...825e-75, changing the canonical bytes; only `float_roundtrip` (S1)
    // keeps it exact. This pins the resolved dependency graph's parse
    // behavior, not the `mur-common/Cargo.toml` line: `serde_jcs` also
    // enables the feature, so Cargo unifies it on even if ours is removed.
    const MISPARSED: f64 = 1.0715660391465826e-75;
    let back: f64 = serde_json::from_str(&serde_json::to_string(&MISPARSED).unwrap()).unwrap();
    assert_eq!(
        back.to_bits(),
        MISPARSED.to_bits(),
        "serde_json float_roundtrip is off"
    );
    let sent = json!({
        "floats": [0.1, 1e300, -0.0, 2.5e-308, 1.0, 123456.789, MISPARSED],
        "text": "😀 é \"q\" \\ \n \t \u{0001} \u{2028}",
        "ints": [u64::MAX, i64::MIN, 0, -1],
        "nested": [{"b": [1, {"z": null, "a": true}], "a": {}}, []],
        "z": "last", "a": "first",
    });
    let p = proof(T, "alice", "model/set", &sent, &stamp(NOW, 7));
    let wire = serde_json::to_string(&sent).unwrap();
    let received: Value = serde_json::from_str(&wire).unwrap();
    assert_eq!(
        verify(T, "alice", "model/set", &received, &p, NOW),
        Ok(stamp(NOW, 7))
    );
    // Same call written by another encoder: other key order, whitespace,
    // escaped unicode. The runtime still reads the same params.
    let other = r#"{ "a":"first","z":"last",
        "nested":[{"a":{},"b":[1,{"a":true,"z":null}]},[]],
        "ints":[18446744073709551615,-9223372036854775808,0,-1],
        "text":"\ud83d\ude00 \u00e9 \"q\" \\ \n \t \u0001 \u2028",
        "floats":[0.1,1e300,-0.0,2.5e-308,1.0,123456.789,1.0715660391465826e-75] }"#;
    let received: Value = serde_json::from_str(other).unwrap();
    assert_eq!(
        verify(T, "alice", "model/set", &received, &p, NOW),
        Ok(stamp(NOW, 7))
    );
}

/// #2498 S2(c): many callers racing one stamp — exactly one is admitted.
#[test]
fn concurrent_admits_of_one_stamp_admit_exactly_one() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};
    const N: usize = 32;
    let seen = SeenProofs::default();
    let gate = Barrier::new(N);
    let admitted = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..N {
            s.spawn(|| {
                gate.wait();
                if seen.admit(&stamp(NOW, 3), NOW) {
                    admitted.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    assert_eq!(admitted.load(Ordering::SeqCst), 1);
    assert_eq!(seen.len(), 1);
}

#[test]
fn an_answer_is_signed_only_on_request_and_never_carries_the_token() {
    let home = tempfile::tempdir().unwrap();
    let token = crate::hitl::approval_token::load_or_create(home.path()).unwrap();
    for method in super::ANSWER_METHODS {
        assert!(!super::is_owner_method(method), "{method}");
        let bare = serde_json::json!({ "hitl_id": "h1", "allow": true });
        let mut p = bare.clone();
        super::attach(&mut p, home.path(), "alice", method).unwrap();
        assert_eq!(p, bare, "{method}: a forwarded call must stay unsigned");

        super::attach_answer(&mut p, home.path(), "alice", method).unwrap();
        assert!(!p.to_string().contains(&token), "{method}");
        let proof = p.as_object_mut().unwrap().remove(super::PARAM).unwrap();
        let proof = proof.as_str().unwrap();
        let now = super::now_secs();
        let check = |agent: &str, params: &serde_json::Value| {
            super::verify(&token, agent, method, params, proof, now)
        };
        assert!(check("alice", &p).is_ok(), "{method}");
        assert!(check("bob", &p).is_err(), "{method}: another agent");
        p["hitl_id"] = serde_json::json!("h2");
        assert!(check("alice", &p).is_err(), "{method}: another call");
    }
    let e = super::attach_answer(
        &mut serde_json::json!({}),
        home.path(),
        "alice",
        "message/send",
    )
    .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
}
