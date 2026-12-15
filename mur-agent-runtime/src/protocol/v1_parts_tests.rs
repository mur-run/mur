use super::*;
use mur_common::a2a::{Message, MessagePart};

/// Each v1 kind folds into something the legacy deserializer reads, and
/// comes back out as the v1 part it was.
#[test]
fn every_v1_part_kind_survives_the_round_trip() {
    let cases = [
        json!({ "text": "hi" }),
        json!({ "raw": "aGk=", "mediaType": "image/png", "filename": "a.png" }),
        json!({ "raw": "aGk=", "mediaType": "application/pdf", "filename": "a.pdf" }),
        json!({ "url": "https://example.com/a.pdf", "mediaType": "application/pdf" }),
        json!({ "data": { "k": 1 }, "mediaType": "application/json" }),
    ];
    for v1 in cases {
        let legacy = part_from_v1(&v1);
        let parsed: MessagePart = serde_json::from_value(legacy.clone())
            .unwrap_or_else(|e| panic!("legacy reader refused {legacy}: {e}"));
        let back = part_to_v1(&serde_json::to_value(parsed).unwrap());
        assert_eq!(back, v1, "via {legacy}");
    }
}

#[test]
fn an_image_raw_part_is_the_image_shape_the_runtime_renders() {
    let legacy = part_from_v1(&json!({ "raw": "aGk=", "mediaType": "image/jpeg" }));
    assert_eq!(legacy["mimeType"], "image/jpeg");
    assert_eq!(legacy["data"]["base64"], "aGk=");
}

#[test]
fn media_types_default_by_kind() {
    assert_eq!(
        part_from_v1(&json!({ "raw": "AA==" }))["mimeType"],
        OCTET_STREAM
    );
    assert_eq!(
        part_from_v1(&json!({ "url": "u" }))["mimeType"],
        OCTET_STREAM
    );
    assert_eq!(
        part_from_v1(&json!({ "data": [1] }))["mimeType"],
        JSON_MEDIA_TYPE
    );
}

#[test]
fn a_legacy_part_passes_through_inbound() {
    let legacy = json!({ "kind": "data", "mimeType": "image/png", "data": { "base64": "x" } });
    assert_eq!(part_from_v1(&legacy), legacy);
}

#[test]
fn a_v1_message_reads_as_a_legacy_message() {
    let mut m = json!({
        "role": "ROLE_USER", "messageId": "m-1",
        "parts": [{ "text": "see" }, { "url": "https://x/y" }],
    });
    message_from_v1(&mut m);
    let msg: Message = serde_json::from_value(m).unwrap();
    assert_eq!(msg.role, "user");
    assert_eq!(msg.parts.len(), 2);
}

#[test]
fn a_legacy_message_goes_out_in_the_v1_shape() {
    let msg = Message {
        role: "agent".into(),
        parts: vec![MessagePart::Text {
            text: "done".into(),
        }],
    };
    let v = message_to_v1(&msg, "t1", "c1", 1);
    assert_eq!(
        v,
        json!({
            "messageId": "t1-m1", "contextId": "c1", "taskId": "t1",
            "role": "ROLE_AGENT", "parts": [{ "text": "done" }],
        })
    );
}
