//! What a signed-in phone may ask for.
//!
//! The daemon signs an owner's method as the owner's when it dials an agent
//! (`mur_common::owner_call::attach`). A method or a parameter the phone chose
//! would carry that authority, so its call is read into one of these and the
//! daemon writes the call to the agent itself.

use mur_common::a2a::{JsonRpcRequest, Message, MessagePart};
use mur_common::mobile::HITL_RESPOND_METHOD;
use serde_json::{Value, json};

#[derive(Debug)]
pub enum PhoneRequest {
    /// Say `text` to the agent, in `channel_id` or else its latest channel.
    Say {
        text: String,
        channel_id: Option<String>,
    },
    /// Answer an approval: the params for [`super::respond_hitl_from_params`].
    AnswerHitl(Value),
}

impl PhoneRequest {
    /// Read a call whose signature has been checked. The error is for the phone.
    pub fn parse(payload: &[u8]) -> Result<Self, &'static str> {
        let call: JsonRpcRequest =
            serde_json::from_slice(payload).map_err(|_| "unreadable request")?;
        let params = call.params.unwrap_or_default();
        match call.method.as_str() {
            "message/send" => Ok(Self::Say {
                text: spoken_text(&params),
                channel_id: params["channel_id"].as_str().map(str::to_string),
            }),
            HITL_RESPOND_METHOD => Ok(Self::AnswerHitl(params)),
            _ => Err("a phone cannot call this method"),
        }
    }
}

fn spoken_text(params: &Value) -> String {
    let parts = params["message"]["parts"].as_array();
    parts
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect()
}

/// `message/send` params that say `text` to `agent` as the user.
pub fn message_params(agent: &str, text: &str) -> Value {
    let message = Message {
        role: "user".to_string(),
        parts: vec![MessagePart::Text {
            text: text.to_string(),
        }],
    };
    json!({ "agent": agent, "message": message })
}
