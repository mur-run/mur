//! A model refusal ends the call on the candidate that refused. It is never
//! put to the next candidate, not even under Background+Smart, where a
//! malformed reply is.

use std::collections::HashMap;

use mur_common::agent::AgentProfile;
use mur_common::config::{ModelSwitchConfig, SmartConfig};

use super::tests::{factory_for, retry0};
use super::*;
use crate::llm::BackgroundKind;

const CHEAP: &str = "cheap";
const PRIMARY: &str = "primary";

/// Smart routing with room to escalate once, `CHEAP` first.
fn smart_once(scripts: HashMap<String, Vec<Result<(), LlmError>>>) -> FallbackLlmClient {
    let cfg = ModelSwitchConfig {
        default: Some(PRIMARY.into()),
        smart: SmartConfig {
            enabled: true,
            cheap: Some(CHEAP.into()),
            max_escalations: 1,
        },
        ..Default::default()
    };
    FallbackLlmClient::new_routed(
        AgentProfile::default_for_tests(),
        cfg,
        factory_for(scripts),
        retry0(),
    )
}

fn background() -> LlmRequest {
    LlmRequest {
        intent: RequestIntent::Background(BackgroundKind::Companion),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_refusal_is_not_escalated_under_background_smart() {
    let mut scripts = HashMap::new();
    scripts.insert(
        CHEAP.to_string(),
        vec![Err(LlmError::SafetyPolicyRejected("declined".into()))],
    );
    scripts.insert(PRIMARY.to_string(), vec![Ok(())]);

    let err = smart_once(scripts)
        .generate(background())
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::SafetyPolicyRejected(_)), "{err}");
}

/// The same routing does escalate a malformed reply, so the test above is
/// about the refusal and not about a cascade that never fires.
#[tokio::test]
async fn the_same_routing_escalates_a_malformed_reply() {
    let mut scripts = HashMap::new();
    scripts.insert(
        CHEAP.to_string(),
        vec![Err(LlmError::InvalidResponse("empty".into()))],
    );
    scripts.insert(PRIMARY.to_string(), vec![Ok(())]);

    let reply = smart_once(scripts).generate(background()).await.unwrap();
    assert_eq!(reply.text, PRIMARY);
}
