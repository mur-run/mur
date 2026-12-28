//! An ssh sign approval from prompt to answer, through the real parts: the
//! gate `ssh_gate_boot::fill` installs and the dispatcher `build_dispatcher`
//! returns. The unit tests hand each handler its own `Parking`; this one
//! fails if the dispatcher's handlers stop using the runner's, which would
//! leave every other window's card open. `serve` passing that same `Parking`
//! to `fill` is not covered: it needs a whole running supervisor.

use super::*;
use crate::hitl::ssh::SSH_SIGN_TOOL;
use crate::protocol::a2a_server::RequestContext;
use crate::ssh_proxy::gate::{GateOutcome, GateSlot, SignAsk, SignGate};
use serde_json::{Value, json};
use std::time::Duration;

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
/// Long enough that a deferral can never be mistaken for a decision.
const GATE_WAIT_SECS: u32 = 30;
const WAIT: Duration = Duration::from_secs(10);

async fn call(d: &Dispatcher, method: &str, params: Value) -> Value {
    let req = serde_json::from_value(json!({
        "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
    }))
    .unwrap();
    let resp = d.dispatch(req, &RequestContext::owner()).await.unwrap();
    serde_json::to_value(resp).unwrap()
}

/// The owner's answer to the call in `prompt`, signed for `agent`.
async fn respond(d: &Dispatcher, agent: &str, prompt: &Value, allow: bool) -> Value {
    let method = mur_common::hitl::TOOL_HITL_RESPOND_METHOD;
    let shown = &prompt["params"]["calls"][0];
    let mut params = json!({
        "hitl_id": shown["hitl_id"], "allow": allow, "surface": "cli",
        mur_common::hitl::shown::PARAM: mur_common::hitl::shown::of_call(shown),
    });
    let proof = mur_common::owner_call::mint(TOKEN, agent, method, &params);
    params[mur_common::owner_call::PARAM] = json!(proof);
    call(d, method, params).await
}

/// `hitl/pending`: whether `hitl_id` still waits, and the answer kept for it.
async fn listed(d: &Dispatcher, hitl_id: &str) -> (bool, Option<bool>) {
    let v = call(d, mur_common::hitl::HITL_PENDING_METHOD, Value::Null).await;
    let find = |key: &str| {
        v["result"][key]
            .as_array()
            .unwrap_or_else(|| panic!("no `{key}` list in {v}"))
            .iter()
            .find(|c| c["hitl_id"] == hitl_id)
            .cloned()
    };
    let answer = find("answered").and_then(|a| a["allow"].as_bool());
    (find("pending").is_some(), answer)
}

#[tokio::test]
async fn the_first_answer_to_an_ssh_ask_settles_it_for_every_window() {
    for first in [true, false] {
        let tmp = tempfile::TempDir::new().unwrap();
        let inner = mur_common::agent::AgentProfile::default_for_tests();
        let profile = Arc::new(Profile {
            inner: inner.clone(),
            agent_home: tmp.path().join("agents").join(&inner.name),
            digest: String::new(),
            raw_yaml: String::new(),
            system_prompt: None,
        });
        let identity = Arc::new(AgentIdentity::generate());
        let approvals: crate::hitl::HitlApprovals = Default::default();
        let (notifier, mut prompts) = tokio::sync::mpsc::channel::<Value>(8);
        let runner = Arc::new(TaskRunner::new_stub_echo());

        let gate = Arc::new(GateSlot::default());
        ssh_gate_boot::fill(
            seal::SshGateSlot {
                slot: gate.clone(),
                audit_only: false,
            },
            ssh_gate_boot::Parts {
                mur_home: tmp.path(),
                profile: &inner,
                identity: &identity,
                approvals: approvals.clone(),
                notifier: notifier.clone(),
                parking: runner.parking(),
                wait_secs: GATE_WAIT_SECS,
            },
        );
        let d = build_dispatcher(
            &profile,
            &runner,
            tmp.path(),
            notifier,
            approvals,
            &identity,
            &inner.name,
            inner.identity.key_version,
            None,
            Arc::new(crate::skills::RuntimeSkills::build(vec![])),
            Arc::new(crate::secrets::SecretVault::new()),
            crate::hitl::authority::ApprovalAuthority::new(Some(TOKEN.into()), true),
            None,
        );

        let sign = tokio::spawn(async move {
            gate.decide(&SignAsk {
                key_fp: "SHA256:key".into(),
                key_label: None,
                host_key_fp: "SHA256:host".into(),
                host_label: None,
            })
            .await
        });
        let prompt = tokio::time::timeout(WAIT, prompts.recv())
            .await
            .expect("no prompt")
            .unwrap();
        assert_eq!(prompt["params"]["tool_name"], SSH_SIGN_TOOL);
        let id = prompt["params"]["hitl_id"].as_str().unwrap().to_string();
        assert_eq!(listed(&d, &id).await, (true, None), "every window waits");

        let ok = respond(&d, &inner.name, &prompt, first).await;
        assert!(ok["error"].is_null(), "{ok}");
        // The slower window says the opposite: told who won, changes nothing.
        let late = respond(&d, &inner.name, &prompt, !first).await;
        assert_eq!(late["error"]["code"], -32014, "{late}");
        let said = late["error"]["message"].as_str().unwrap();
        assert!(said.ends_with(crate::hitl::verdict_word(first)), "{said}");

        // What the other windows' watchers read.
        tokio::time::timeout(WAIT, async {
            loop {
                let (waits, answer) = listed(&d, &id).await;
                assert_eq!(answer, Some(first));
                if !waits {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the answered ask is still listed as waiting");

        match sign.await.unwrap() {
            GateOutcome::Allow { .. } => assert!(first, "a denied sign was allowed"),
            GateOutcome::Deny => assert!(!first, "an approved sign was denied"),
            other => panic!("unexpected outcome {other:?}"),
        }
    }
}
