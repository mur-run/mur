//! A2A v1 `Part` and `Message` in both directions.
//!
//! The runtime reads and writes the legacy (v0.3) shape: parts tagged on
//! `kind`, `Text{text}`, `Data{mimeType,data}` and `File{file,metadata?}`
//! (mur-run/mur#2848). A v1 `Part` has no `kind`; it holds exactly one of
//! `text`, `raw` (base64 bytes), `url` or `data` (any JSON) beside optional
//! `mediaType`, `filename` and `metadata`. Inbound, every v1 part is
//! rewritten so the legacy deserializer reads it; outbound, a legacy part
//! becomes the v1 part it came from.
//!
//! Folding rules:
//! - `raw` with an image media type (`image/<subtype>`, any case, optional
//!   `;` parameters) becomes `Data{mimeType, data:{base64, filename?,
//!   metadata?}}`, the shape the runtime already renders as an image. Only
//!   the `type/subtype` is lowercased, so the runtime's image check matches
//!   it; parameters keep their case.
//! - any other `raw` becomes `File{file:{bytes, mimeType?, name?}, metadata?}`.
//! - `url` becomes `File{file:{uri, mimeType?, name?}, metadata?}`.
//! - `data` becomes `Data{mimeType: mediaType or application/json, data}`.
//!
//! A part with no content field, or with more than one, is left as it is,
//! so the deserializer refuses it rather than this code guessing which
//! field the sender meant. Optional fields of the wrong JSON type
//! (`mediaType` / `filename` not a string, `metadata` not an object) are
//! dropped, never carried into a legacy part that would refuse them.
//!
//! What does not round-trip: an image media type comes back with its
//! `type/subtype` lowercased; `mediaType` / `filename` / `metadata` on a
//! `text` part are dropped (legacy `Text` has nowhere to hold them);
//! `filename` / `metadata` beside a `data` part's `data` are dropped
//! (legacy `Data` holds only `mimeType` and `data`); a `data` part with no
//! `mediaType` comes back with `application/json`.
//!
//! Outbound, a legacy `Data` part is a v1 `data` part unless it is exactly
//! the image shape above (an image media type and a body of a string
//! `base64`, an optional string `filename` and an optional object
//! `metadata`, nothing else); then it goes out as `raw`. Its JSON is never
//! searched for `raw` / `url` keys.

use serde_json::{Map, Value, json};

/// Media type of a v1 `data` part that names none.
pub const JSON_MEDIA_TYPE: &str = "application/json";

/// The v1 content fields; a part carries exactly one.
const CONTENT_KEYS: [&str; 4] = ["text", "raw", "url", "data"];
/// Keys of the image `Data` body this module builds, and nothing else.
const IMAGE_BODY_KEYS: [&str; 3] = ["base64", "filename", "metadata"];
const IMAGE_PREFIX: &str = "image/";

/// The `type/subtype` of a media type, before any `;` parameters.
fn essence(media: &str) -> &str {
    media.split(';').next().unwrap_or_default().trim()
}

/// `image/<subtype>`, compared without case (media types are
/// case-insensitive) and with a non-empty subtype. Parameters are ignored.
fn is_image(media: &str) -> bool {
    let head = essence(media);
    head.len() > IMAGE_PREFIX.len()
        && head.is_char_boundary(IMAGE_PREFIX.len())
        && head[..IMAGE_PREFIX.len()].eq_ignore_ascii_case(IMAGE_PREFIX)
}

/// `media` with its `type/subtype` lowercased and its parameters (whose
/// values can be case-sensitive) untouched.
fn lowercase_essence(media: &str) -> String {
    match media.split_once(';') {
        Some((_, params)) => format!("{};{params}", essence(media).to_ascii_lowercase()),
        None => essence(media).to_ascii_lowercase(),
    }
}

fn str_field<'a>(p: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    p.get(key).and_then(Value::as_str)
}

fn object_field<'a>(p: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    p.get(key).filter(|v| v.is_object())
}

/// The legacy part a v1 part folds into. A part already in the legacy shape
/// (it has `kind`) passes through unchanged.
pub fn part_from_v1(part: &Value) -> Value {
    let Some(p) = part.as_object() else {
        return part.clone();
    };
    if p.contains_key("kind") {
        return part.clone();
    }
    let present: Vec<&str> = CONTENT_KEYS
        .into_iter()
        .filter(|k| p.contains_key(*k))
        .collect();
    let [content] = present.as_slice() else {
        // None or several: leave it for the deserializer to refuse.
        return part.clone();
    };
    let value = &p[*content];
    let media = str_field(p, "mediaType");
    match *content {
        "text" => json!({ "kind": "text", "text": value }),
        "raw" => match media.filter(|m| is_image(m)) {
            Some(mime) => image_from_v1(p, mime, value),
            None => file_from_v1(p, "bytes", value),
        },
        "url" => file_from_v1(p, "uri", value),
        _ => json!({ "kind": "data", "mimeType": media.unwrap_or(JSON_MEDIA_TYPE), "data": value }),
    }
}

/// A v1 image `raw` part as the legacy image `Data` part.
fn image_from_v1(p: &Map<String, Value>, mime: &str, raw: &Value) -> Value {
    let mut body = Map::from_iter([("base64".to_string(), raw.clone())]);
    if let Some(name) = str_field(p, "filename") {
        body.insert("filename".into(), json!(name));
    }
    if let Some(m) = object_field(p, "metadata") {
        body.insert("metadata".into(), m.clone());
    }
    json!({ "kind": "data", "mimeType": lowercase_essence(mime), "data": body })
}

/// A v1 `raw` / `url` part as a legacy `File` part whose body holds the
/// content under `key` (`bytes` / `uri`).
fn file_from_v1(p: &Map<String, Value>, key: &str, content: &Value) -> Value {
    let mut file = Map::from_iter([(key.to_string(), content.clone())]);
    for (v1, legacy) in [("mediaType", "mimeType"), ("filename", "name")] {
        if let Some(v) = str_field(p, v1) {
            file.insert(legacy.into(), json!(v));
        }
    }
    let mut out = json!({ "kind": "file", "file": file });
    if let Some(m) = object_field(p, "metadata") {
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

/// A legacy `Data` part as a v1 part: the image `raw` part when it is
/// exactly the image shape [`image_from_v1`] builds, else a `data` part
/// carrying the JSON untouched.
fn data_to_v1(p: &Map<String, Value>) -> Value {
    let mime = str_field(p, "mimeType");
    let data = p.get("data").cloned().unwrap_or(Value::Null);
    if let Some(image) = mime
        .filter(|m| is_image(m))
        .and_then(|m| image_to_v1(m, &data))
    {
        return image;
    }
    let mut out = json!({ "data": data });
    out["mediaType"] = json!(mime.unwrap_or(JSON_MEDIA_TYPE));
    out
}

fn image_to_v1(mime: &str, data: &Value) -> Option<Value> {
    let body = data.as_object()?;
    let b64 = body.get("base64").filter(|v| v.is_string())?;
    if body.keys().any(|k| !IMAGE_BODY_KEYS.contains(&k.as_str())) {
        return None;
    }
    // A wrongly typed optional field means this is not the image shape but
    // user JSON; send it as `data` rather than drop the field.
    let name = body.get("filename");
    let meta = body.get("metadata");
    if name.is_some_and(|v| !v.is_string()) || meta.is_some_and(|v| !v.is_object()) {
        return None;
    }
    let mut out = json!({ "raw": b64, "mediaType": mime });
    if let Some(name) = name {
        out["filename"] = name.clone();
    }
    if let Some(m) = meta {
        out["metadata"] = m.clone();
    }
    Some(out)
}

/// The v1 part a legacy part came from: the inverse of [`part_from_v1`].
pub fn part_to_v1(part: &Value) -> Value {
    let Some(p) = part.as_object() else {
        return part.clone();
    };
    match p.get("kind").and_then(Value::as_str) {
        Some("text") => json!({ "text": p.get("text").cloned().unwrap_or(Value::Null) }),
        Some("data") => data_to_v1(p),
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
