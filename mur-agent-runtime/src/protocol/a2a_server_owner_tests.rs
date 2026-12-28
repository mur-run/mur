//! #2488: owner methods are served to stdio, or to a caller with a proof
//! keyed by the home token and bound to this agent — never to a peer that
//! merely passed `accepts_from`, and not to the agent's own lineage either.

use super::*;
use crate::hitl::authority::ApprovalAuthority;
use mur_common::owner_call::proof::{FUTURE_SKEW_SECS, proof};
use mur_common::owner_call::{PARAM, Stamp, mint, now_secs};

/// `params` with a fresh proof for `(token, agent, method)` over them.
fn signed(token: &str, agent: &str, method: &str, params: Value) -> Value {
    let mut p = params.clone();
    p[PARAM] = json!(mint(token, agent, method, &params));
    p
}

const TOKEN: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const AGENT: &str = "alice";

/// Echoes its params, so a test can see what the handler received.
struct Echo;

#[async_trait]
impl MethodHandler for Echo {
    async fn handle(&self, p: Option<Value>, _c: &RequestContext) -> Result<Value, HandlerError> {
        Ok(p.unwrap_or(Value::Null))
    }
}

fn dispatcher(authority: ApprovalAuthority) -> Dispatcher {
    let mut d = Dispatcher::new().with_owner_gate(AGENT, authority);
    for m in [
        "secret/set",
        "tasks/cancel",
        "tasks/get",
        "message/send",
        "channel/delegate",
    ] {
        d.register(m, Box::new(Echo));
    }
    d
}

fn sealed() -> ApprovalAuthority {
    ApprovalAuthority::new(Some(TOKEN.into()), true)
}

async fn call(
    d: &Dispatcher,
    method: &str,
    params: Value,
    ctx: &RequestContext,
) -> JsonRpcResponse {
    let req = JsonRpcRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(1)),
        method: method.into(),
        params: Some(params),
        a2a_version: None,
    };
    d.dispatch(req, ctx).await.unwrap()
}

fn denied(r: &JsonRpcResponse) -> bool {
    r.result.is_none() && r.error.as_ref().is_some_and(|e| e.code == -32011)
}

#[tokio::test]
async fn a_peer_without_proof_cannot_operate_the_agent() {
    let d = dispatcher(sealed());
    // A peer socket connection, and the agent's own lineage: neither is the owner.
    let lineage = RequestContext::none().with_runs_tools(true);
    for ctx in [RequestContext::none(), lineage] {
        for m in ["secret/set", "tasks/cancel"] {
            let r = call(&d, m, json!({"name": "K", "value": "v"}), &ctx).await;
            assert!(denied(&r), "{m}: {r:?}");
        }
    }
}

#[tokio::test]
async fn conversation_methods_stay_open_to_peers() {
    let d = dispatcher(sealed());
    let r = call(&d, "message/send", json!({"x": 1}), &RequestContext::none()).await;
    assert_eq!(r.result, Some(json!({"x": 1})));
}

#[tokio::test]
async fn a_valid_proof_is_admitted_and_stripped_before_the_handler() {
    let d = dispatcher(sealed());
    let p = signed(TOKEN, AGENT, "secret/set", json!({"name": "K"}));
    let r = call(&d, "secret/set", p, &RequestContext::none()).await;
    assert_eq!(r.result, Some(json!({"name": "K"})), "{r:?}");
}

/// #2498: a captured `secret/set` proof cannot be re-aimed at another value.
#[tokio::test]
async fn a_proof_replayed_with_different_params_is_refused() {
    let d = dispatcher(sealed());
    let mut p = signed(
        TOKEN,
        AGENT,
        "secret/set",
        json!({"name": "K", "value": "v"}),
    );
    p["value"] = json!("attacker");
    let r = call(&d, "secret/set", p, &RequestContext::none()).await;
    assert!(denied(&r), "{r:?}");
    assert!(
        r.error
            .unwrap()
            .message
            .contains("does not match this call")
    );
}

/// #2498: the same proof, unchanged, is good for one call only.
#[tokio::test]
async fn a_proof_used_once_is_refused_the_second_time() {
    let d = dispatcher(sealed());
    let p = signed(TOKEN, AGENT, "tasks/cancel", json!({"id": "t"}));
    let first = call(&d, "tasks/cancel", p.clone(), &RequestContext::none()).await;
    assert_eq!(first.result, Some(json!({"id": "t"})), "{first:?}");
    let again = call(&d, "tasks/cancel", p, &RequestContext::none()).await;
    assert!(denied(&again), "{again:?}");
    assert!(again.error.unwrap().message.contains("already used"));
}

/// #2498: a proof minted outside the window is refused, with the reason.
#[tokio::test]
async fn an_expired_proof_is_refused() {
    use mur_common::owner_call::proof::WINDOW_SECS;
    let d = dispatcher(sealed());
    let params = json!({"id": "t"});
    let old = Stamp {
        issued_at: now_secs() - WINDOW_SECS - 10,
        nonce: [9; 16],
    };
    let mut p = params.clone();
    p[PARAM] = json!(proof(TOKEN, AGENT, "tasks/cancel", &params, &old));
    let r = call(&d, "tasks/cancel", p, &RequestContext::none()).await;
    assert!(denied(&r), "{r:?}");
    assert!(r.error.unwrap().message.contains("expired"));
}

/// A `mur` or Hub from before #2498 gets told to update, not a bare mismatch.
#[tokio::test]
async fn a_v1_proof_is_refused_as_outdated() {
    let d = dispatcher(sealed());
    let r = call(
        &d,
        "tasks/cancel",
        json!({"id": "t", PARAM: "ab".repeat(32)}),
        &RequestContext::none(),
    )
    .await;
    assert!(denied(&r), "{r:?}");
    assert!(r.error.unwrap().message.contains("old v1 format"));
}

#[tokio::test]
async fn a_proof_for_another_agent_method_or_home_is_refused() {
    let d = dispatcher(sealed());
    let at = |token: &str, agent: &str, method: &str| {
        signed(token, agent, method, json!({}))[PARAM].clone()
    };
    for bad in [
        at(TOKEN, "bob", "secret/set"),
        at(TOKEN, AGENT, "tasks/cancel"),
        at("ff", AGENT, "secret/set"),
        json!(TOKEN),
        json!(""),
    ] {
        let r = call(
            &d,
            "secret/set",
            json!({ PARAM: bad }),
            &RequestContext::none(),
        )
        .await;
        assert!(denied(&r), "{bad:?}: {r:?}");
    }
}

#[tokio::test]
async fn stdio_is_the_owner_without_proof() {
    let d = dispatcher(sealed());
    let r = call(
        &d,
        "tasks/cancel",
        json!({"id": "t"}),
        &RequestContext::owner(),
    )
    .await;
    assert_eq!(r.result, Some(json!({"id": "t"})));
}

#[tokio::test]
async fn no_token_or_no_gate_fails_closed_with_a_reason() {
    let tokenless = dispatcher(ApprovalAuthority::new(None, true));
    let p = signed(TOKEN, AGENT, "secret/set", json!({}));
    let r = call(&tokenless, "secret/set", p.clone(), &RequestContext::none()).await;
    assert!(denied(&r));
    assert!(r.error.unwrap().message.contains("restart the agent"));

    let mut ungated = Dispatcher::new();
    ungated.register("secret/set", Box::new(Echo));
    assert!(denied(
        &call(&ungated, "secret/set", p, &RequestContext::none()).await
    ));
}

#[tokio::test]
async fn an_unsealed_boot_still_honours_the_owner() {
    // The seal guards approvals; owner controls must not lock the user out.
    let d = dispatcher(ApprovalAuthority::new(Some(TOKEN.into()), false));
    let p = signed(TOKEN, AGENT, "tasks/cancel", json!({}));
    assert!(
        call(&d, "tasks/cancel", p, &RequestContext::none())
            .await
            .result
            .is_some()
    );
}

#[tokio::test]
async fn a_stray_proof_never_reaches_a_peer_method_handler() {
    let d = dispatcher(sealed());
    let p = json!({"x": 1, PARAM: "anything"});
    let r = call(&d, "message/send", p, &RequestContext::none()).await;
    assert_eq!(r.result, Some(json!({"x": 1})));
}

fn peer(name: &str) -> RequestContext {
    RequestContext::none().with_peer_agent(Some(name.into()))
}

/// A fleet started by a sealed agent's `fleet_run` cannot read the token, yet
/// its kill-switch must stop the member turn it delegated (#2488 / #2491).
#[tokio::test]
async fn a_submitter_may_follow_and_stop_its_own_task() {
    let d = dispatcher(sealed());
    let r = call(
        &d,
        "channel/delegate",
        json!({"task_id": "ct-1"}),
        &peer("mur"),
    )
    .await;
    assert!(r.result.is_some(), "{r:?}");
    for m in ["tasks/get", "tasks/cancel"] {
        let r = call(&d, m, json!({"id": "ct-1"}), &peer("mur")).await;
        assert_eq!(r.result, Some(json!({"id": "ct-1"})), "{m}: {r:?}");
    }
}

#[tokio::test]
async fn a_sibling_cannot_stop_another_agents_task() {
    let d = dispatcher(sealed());
    call(&d, "message/send", json!({"task_id": "ct-1"}), &peer("mur")).await;
    let r = call(&d, "tasks/cancel", json!({"id": "ct-1"}), &peer("bob")).await;
    assert!(denied(&r), "{r:?}");
    // Nor a task that no one submitted over this dispatcher.
    let r = call(&d, "tasks/cancel", json!({"id": "ct-2"}), &peer("mur")).await;
    assert!(denied(&r), "{r:?}");
}

#[tokio::test]
async fn reusing_a_claimed_id_does_not_adopt_the_task() {
    let d = dispatcher(sealed());
    // The user's CLI (no peer agent) starts the turn first.
    call(
        &d,
        "message/send",
        json!({"task_id": "task-1"}),
        &RequestContext::none(),
    )
    .await;
    call(
        &d,
        "message/send",
        json!({"task_id": "task-1"}),
        &peer("bob"),
    )
    .await;
    let r = call(&d, "tasks/cancel", json!({"id": "task-1"}), &peer("bob")).await;
    assert!(denied(&r), "{r:?}");
}

#[tokio::test]
async fn a_submitter_gets_nothing_beyond_its_tasks() {
    let d = dispatcher(sealed());
    call(&d, "message/send", json!({"task_id": "ct-1"}), &peer("mur")).await;
    let r = call(&d, "secret/set", json!({"id": "ct-1"}), &peer("mur")).await;
    assert!(denied(&r), "{r:?}");
}

#[tokio::test]
async fn an_unknown_method_claims_nothing() {
    let d = dispatcher(sealed());
    // An unknown method is never dispatched, so it cannot claim an id.
    call(&d, "no/such", json!({"task_id": "ct-1"}), &peer("bob")).await;
    call(&d, "message/send", json!({"task_id": "ct-1"}), &peer("mur")).await;
    let r = call(&d, "tasks/cancel", json!({"id": "ct-1"}), &peer("mur")).await;
    assert!(r.result.is_some(), "{r:?}");
}

/// #2491 review: a submission its handler refuses must release the id, so
/// invalid calls can neither hold an id nor flood out a live turn's claim.
#[tokio::test]
async fn a_refused_submission_releases_its_claim() {
    let mut d = dispatcher(sealed());
    d.register("message/send", Box::new(Refuse));
    call(&d, "message/send", json!({"task_id": "ct-1"}), &peer("bob")).await;
    let r = call(&d, "tasks/cancel", json!({"id": "ct-1"}), &peer("bob")).await;
    assert!(denied(&r), "{r:?}");
    call(
        &d,
        "channel/delegate",
        json!({"task_id": "ct-1"}),
        &peer("mur"),
    )
    .await;
    let r = call(&d, "tasks/cancel", json!({"id": "ct-1"}), &peer("mur")).await;
    assert!(r.result.is_some(), "{r:?}");
}

struct Refuse;

#[async_trait]
impl MethodHandler for Refuse {
    async fn handle(&self, _p: Option<Value>, _c: &RequestContext) -> Result<Value, HandlerError> {
        Err(HandlerError::InvalidParams("missing message".into()))
    }
}

#[tokio::test]
async fn a_full_claim_table_answers_busy_not_denied() {
    let d = dispatcher(sealed());
    // Fill every slot with a claim whose submit call is still running.
    for i in 0..crate::protocol::task_submitters::MAX_ENTRIES {
        d.submitters.claim(&format!("ct-{i}"), Some("mur"));
    }
    let r = call(
        &d,
        "message/send",
        json!({"task_id": "one-more"}),
        &RequestContext::none(),
    )
    .await;
    let e = r.error.expect("a full table refuses the submission");
    assert_eq!(e.code, -32030, "{e:?}");
    assert!(e.message.starts_with("server busy:"), "{e:?}");
}

/// `params` carrying a proof minted at `stamp` over `signed_over`.
fn stamped(method: &str, signed_over: &Value, sent: Value, stamp: &Stamp) -> Value {
    let mut p = sent;
    p[PARAM] = json!(proof(TOKEN, AGENT, method, signed_over, stamp));
    p
}

/// #2498 S2(b): a forged proof is refused before its nonce is recorded, so
/// an attacker who guesses or sees a nonce cannot burn it ahead of the owner.
#[tokio::test]
async fn a_forged_proof_does_not_use_up_its_nonce() {
    let d = dispatcher(sealed());
    let params = json!({"id": "t"});
    let s = Stamp {
        issued_at: now_secs(),
        nonce: [4; 16],
    };
    let mut forged = stamped("tasks/cancel", &params, params.clone(), &s);
    let real = forged[PARAM].as_str().unwrap().to_string();
    // Same stamp, a MAC that is not the owner's.
    let (head, last) = real.split_at(real.len() - 1);
    let bad = format!("{head}{}", if last == "0" { "1" } else { "0" });
    forged[PARAM] = json!(bad);
    let r = call(&d, "tasks/cancel", forged, &RequestContext::none()).await;
    assert!(denied(&r), "{r:?}");
    assert!(r.error.unwrap().message.contains("does not match"));
    // The owner's call with that nonce still goes through.
    let owner = stamped("tasks/cancel", &params, params.clone(), &s);
    let r = call(&d, "tasks/cancel", owner, &RequestContext::none()).await;
    assert_eq!(r.result, Some(params), "{r:?}");
}

/// #2498 S2(d): a stamp further ahead than the skew allowance is refused.
#[tokio::test]
async fn a_proof_from_the_future_is_refused() {
    let d = dispatcher(sealed());
    let params = json!({"id": "t"});
    let s = Stamp {
        issued_at: now_secs() + FUTURE_SKEW_SECS + 30,
        nonce: [5; 16],
    };
    let p = stamped("tasks/cancel", &params, params.clone(), &s);
    let r = call(&d, "tasks/cancel", p, &RequestContext::none()).await;
    assert!(denied(&r), "{r:?}");
    assert!(r.error.unwrap().message.contains("expired"));
}

/// #2498 S2(d): the sender turns `null` params into `{}` before minting, and
/// the runtime signs what is left after stripping the proof — `{}`. The two
/// must agree; a proof over `null` itself does not stand in for `{}`.
#[tokio::test]
async fn null_params_are_signed_as_an_empty_object() {
    let d = dispatcher(sealed());
    let home = tempfile::tempdir().unwrap();
    let token = mur_common::hitl::approval_token::load_or_create(home.path()).unwrap();
    let mut d_home =
        Dispatcher::new().with_owner_gate(AGENT, ApprovalAuthority::new(Some(token), true));
    d_home.register("tasks/list", Box::new(Echo));
    let mut p = Value::Null;
    mur_common::owner_call::attach(&mut p, home.path(), AGENT, "tasks/list").unwrap();
    let r = call(&d_home, "tasks/list", p, &RequestContext::none()).await;
    assert_eq!(r.result, Some(json!({})), "{r:?}");

    let s = Stamp {
        issued_at: now_secs(),
        nonce: [6; 16],
    };
    let over_null = stamped("tasks/cancel", &Value::Null, json!({}), &s);
    let r = call(&d, "tasks/cancel", over_null, &RequestContext::none()).await;
    assert!(denied(&r), "{r:?}");
}

/// Reports the wire version its handler was given.
struct WireProbe;

#[async_trait]
impl MethodHandler for WireProbe {
    async fn handle(&self, _p: Option<Value>, c: &RequestContext) -> Result<Value, HandlerError> {
        Ok(json!(c.wire == WireVersion::V1))
    }
}

/// A2A v1 step 5 prerequisite: a handler can tell which wire version the
/// caller declared, so it can answer in that shape.
#[tokio::test]
async fn handlers_see_the_declared_wire_version() {
    let mut d = Dispatcher::new();
    d.register("probe", Box::new(WireProbe));
    for (declared, v1) in [(None, false), (Some("0.3"), false), (Some("1.0"), true)] {
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(1)),
            method: "probe".into(),
            params: None,
            a2a_version: declared.map(str::to_string),
        };
        let r = d.dispatch(req, &RequestContext::owner()).await.unwrap();
        assert_eq!(r.result, Some(json!(v1)), "declared {declared:?}");
    }
}

/// Reports what the dispatcher made of an answer's proof.
struct ProofProbe;

#[async_trait]
impl MethodHandler for ProofProbe {
    async fn handle(&self, p: Option<Value>, c: &RequestContext) -> Result<Value, HandlerError> {
        assert!(p.unwrap().get(PARAM).is_none(), "the proof is stripped");
        Ok(json!(format!("{:?}", c.answer_proof)))
    }
}

/// An approval answer always reaches its handler, which is told what its
/// proof was worth. No transport can vouch for one: not stdio, not a context
/// that already says `Valid`.
#[tokio::test]
async fn an_answer_reaches_its_handler_with_its_proof_judged() {
    for m in mur_common::owner_call::ANSWER_METHODS {
        let mut d = dispatcher(sealed());
        d.register(m, Box::new(ProofProbe));
        let good = signed(TOKEN, AGENT, m, json!({"hitl_id": "h"}));
        let ctx = RequestContext::none();
        for (params, want) in [
            (good.clone(), "Valid"),
            (good, "Refused(Replayed)"),
            (signed(TOKEN, "bob", m, json!({})), "Refused(Mismatch)"),
            (signed("ff", AGENT, m, json!({})), "Refused(Mismatch)"),
            (json!({"approval_token": TOKEN}), "Missing"),
        ] {
            let r = call(&d, m, params, &ctx).await;
            assert_eq!(r.result, Some(json!(want)), "{m}");
        }
        for ctx in [RequestContext::owner(), RequestContext::proven()] {
            let r = call(&d, m, json!({}), &ctx).await;
            assert_eq!(r.result, Some(json!("Missing")), "{m}");
        }
    }
}
