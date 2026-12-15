//! A2A v1 `Part` and `Message` in both directions.
//!
//! The runtime reads and writes the legacy (v0.3) shape: parts tagged on
//! `kind`, `Text{text}` and `Data{mimeType,data}`. A v1 `Part` has no `kind`;
//! it holds one of `text`, `raw` (base64 bytes), `url` or `data` (any JSON)
//! beside optional `mediaType`, `filename` and `metadata`. Inbound, every v1
//! part is rewritten so the legacy deserializer reads it; outbound, a legacy
//! part becomes the v1 part it came from. Spec: all three non-text kinds
//! migrate in one change.
//!
//! Folding rules (the legacy enum has two variants, so the non-text kinds
//! travel as `Data` with the v1 fields in its JSON):
//! - `raw` with an `image/*` media type becomes `Data{mimeType, data:{base64}}`,
//!   the shape the runtime already renders as an image.
//! - any other `raw` becomes `Data{mimeType, data:{raw, filename?}}`.
//! - `url` becomes `Data{mimeType, data:{url, filename?}}`.
//! - `data` becomes `Data{mimeType: mediaType or application/json, data}`.
//!
//! `mimeType` defaults to [`OCTET_STREAM`] when a raw or url part names none.

use serde_json::{Map, Value, json};

/// Media type of a v1 `data` part that names none.
pub const JSON_MEDIA_TYPE: &str = "application/json";
/// Media type of a v1 `raw` or `url` part that names none.
pub const OCTET_STREAM: &str = "application/octet-stream";

/// The legacy part a v1 part folds into. A part already in the legacy shape
/// (it has `kind`) passes through unchanged.
pub fn part_from_v1(part: &Value) -> Value {
    let Some(p) = part.as_object() else {
        return part.clone();
    };
    if p.contains_key("kind") {
        return part.clone();
    }
    let media = p.get("mediaType").and_then(Value::as_str);
    let filename = p.get("filename").cloned();
    let with_name = |mut data: Map<String, Value>| {
        if let Some(f) = filename.clone() {
            data.insert("filename".into(), f);
        }
        Value::Object(data)
    };
    if let Some(text) = p.get("text") {
        return json!({ "kind": "text", "text": text });
    }
    if let Some(raw) = p.get("raw") {
        let mime = media.unwrap_or(OCTET_STREAM);
        let data = if mime.starts_with("image/") {
            with_name(Map::from_iter([("base64".to_string(), raw.clone())]))
        } else {
            with_name(Map::from_iter([("raw".to_string(), raw.clone())]))
        };
        return json!({ "kind": "data", "mimeType": mime, "data": data });
    }
    if let Some(url) = p.get("url") {
        let data = with_name(Map::from_iter([("url".to_string(), url.clone())]));
        return json!({ "kind": "data", "mimeType": media.unwrap_or(OCTET_STREAM), "data": data });
    }
    if let Some(data) = p.get("data") {
        return json!({ "kind": "data", "mimeType": media.unwrap_or(JSON_MEDIA_TYPE), "data": data });
    }
    // No content field: leave it for the deserializer to refuse by name.
    part.clone()
}

/// The v1 part a legacy part came from: the inverse of [`part_from_v1`].
pub fn part_to_v1(part: &Value) -> Value {
    let Some(p) = part.as_object() else {
        return part.clone();
    };
    match p.get("kind").and_then(Value::as_str) {
        Some("text") => json!({ "text": p.get("text").cloned().unwrap_or(Value::Null) }),
        Some("data") => {
            let mime = p
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or(OCTET_STREAM);
            let data = p.get("data").cloned().unwrap_or(Value::Null);
            let name = data.get("filename").cloned();
            let mut out =
                if let Some(b64) = data.get("base64").filter(|_| mime.starts_with("image/")) {
                    json!({ "raw": b64 })
                } else if let Some(raw) = data.get("raw") {
                    json!({ "raw": raw })
                } else if let Some(url) = data.get("url") {
                    json!({ "url": url })
                } else {
                    json!({ "data": data })
                };
            out["mediaType"] = json!(mime);
            if let Some(n) = name.filter(|_| out.get("data").is_none()) {
                out["filename"] = n;
            }
            out
        }
        _ => part.clone(),
    }
}

/// A v1 role name for a legacy one: `user` → `ROLE_USER`, `agent` → `ROLE_AGENT`.
fn role_to_v1(role: &str) -> String {
    format!("ROLE_{}", role.to_ascii_uppercase())
}

/// Rewrite a v1 `Message` in place into the legacy shape the runner reads:
/// `ROLE_USER` → `user`, every part folded by [`part_from_v1`]. v1-only
/// message fields (`messageId`, `contextId`, ...) are left for serde to skip.
pub fn message_from_v1(msg: &mut Value) {
    let Some(m) = msg.as_object_mut() else {
        return;
    };
    if let Some(short) = m
        .get("role")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix("ROLE_"))
        .map(str::to_ascii_lowercase)
    {
        m.insert("role".into(), json!(short));
    }
    if let Some(parts) = m.get_mut("parts").and_then(Value::as_array_mut) {
        for part in parts.iter_mut() {
            *part = part_from_v1(part);
        }
    }
}

/// A legacy message as a v1 `Message` of task `task_id`. `message_id` is
/// derived from the task and the message's place in it, so the same history
/// always names its messages the same way.
pub fn message_to_v1(
    msg: &mur_common::a2a::Message,
    task_id: &str,
    context_id: &str,
    index: usize,
) -> Value {
    let parts: Vec<Value> = msg
        .parts
        .iter()
        .map(|p| part_to_v1(&serde_json::to_value(p).unwrap_or(Value::Null)))
        .collect();
    json!({
        "messageId": format!("{task_id}-m{index}"),
        "contextId": context_id,
        "taskId": task_id,
        "role": role_to_v1(&msg.role),
        "parts": parts,
    })
}

#[cfg(test)]
#[path = "v1_parts_tests.rs"]
mod tests;
