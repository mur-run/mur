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
//! Folding rules:
//! - `raw` with an `image/*` media type becomes `Data{mimeType, data:{base64}}`,
//!   the shape the runtime already renders as an image.
//! - any other `raw` becomes `File{file:{bytes, mimeType?, name?}}`.
//! - `url` becomes `File{file:{uri, mimeType?, name?}}`.
//! - `data` becomes `Data{mimeType: mediaType or application/json, data}`.
//!
//! A file part keeps `mediaType` absent when the v1 part names none (both
//! specs make it optional), so the round trip gives back the same part. The
//! v1 `metadata` object rides on the legacy `File` part's `metadata`.
//! Outbound, `Data{raw|url}` (the pre-`File` folding) still reads as the v1
//! part it stood for, with `mimeType` defaulting to [`OCTET_STREAM`].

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
        if let Some(mime) = media.filter(|m| m.starts_with("image/")) {
            let data = with_name(Map::from_iter([("base64".to_string(), raw.clone())]));
            return json!({ "kind": "data", "mimeType": mime, "data": data });
        }
        return file_from_v1(p, "bytes", raw);
    }
    if let Some(url) = p.get("url") {
        return file_from_v1(p, "uri", url);
    }
    if let Some(data) = p.get("data") {
        return json!({ "kind": "data", "mimeType": media.unwrap_or(JSON_MEDIA_TYPE), "data": data });
    }
    // No content field: leave it for the deserializer to refuse by name.
    part.clone()
}

/// A v1 `raw` / `url` part as a legacy `File` part whose body holds the
/// content under `key` (`bytes` / `uri`).
fn file_from_v1(p: &Map<String, Value>, key: &str, content: &Value) -> Value {
    let mut file = Map::from_iter([(key.to_string(), content.clone())]);
    for (v1, legacy) in [("mediaType", "mimeType"), ("filename", "name")] {
        if let Some(v) = p.get(v1) {
            file.insert(legacy.into(), v.clone());
        }
    }
    let mut out = json!({ "kind": "file", "file": file });
    // Only an object: the legacy `File` part rejects any other metadata
    // value, and one malformed field must not fail the whole message.
    if let Some(m) = p.get("metadata").filter(|m| m.is_object()) {
        out["metadata"] = m.clone();
    }
    out
}

/// A legacy `File` part as the v1 `raw` / `url` part it came from.
fn file_to_v1(p: &Map<String, Value>) -> Value {
    let Some(file) = p.get("file").and_then(Value::as_object) else {
        return Value::Object(p.clone());
    };
    let mut out = Map::new();
    for (legacy, v1) in [
        ("bytes", "raw"),
        ("uri", "url"),
        ("mimeType", "mediaType"),
        ("name", "filename"),
    ] {
        if let Some(v) = file.get(legacy) {
            out.insert(v1.into(), v.clone());
        }
    }
    if let Some(m) = p.get("metadata") {
        out.insert("metadata".into(), m.clone());
    }
    Value::Object(out)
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
        Some("file") => file_to_v1(p),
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
