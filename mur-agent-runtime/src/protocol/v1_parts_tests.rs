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
        json!({ "raw": "AA==" }),
        json!({ "url": "https://x/y", "filename": "y", "metadata": { "k": 1 } }),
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

/// Non-image `raw` and every `url` read as the v0.3 `File` part, field for
/// field, not as `Data` that nothing downstream reads.
#[test]
fn raw_and_url_parts_read_as_file_parts() {
    let raw = part_from_v1(
        &json!({ "raw": "aGk=", "mediaType": "application/pdf", "filename": "a.pdf" }),
    );
    assert_eq!(
        raw,
        json!({ "kind": "file", "file": { "bytes": "aGk=", "mimeType": "application/pdf", "name": "a.pdf" } })
    );
    let url = part_from_v1(&json!({ "url": "https://x/y" }));
    assert_eq!(
        url,
        json!({ "kind": "file", "file": { "uri": "https://x/y" } })
    );
    for legacy in [raw, url] {
        let parsed: MessagePart = serde_json::from_value(legacy.clone()).unwrap();
        assert!(matches!(parsed, MessagePart::File { .. }), "{legacy}");
    }
}

/// A `File` the runtime builds goes out as a v1 part, never with `kind`.
#[test]
fn a_legacy_file_part_goes_out_in_the_v1_shape() {
    let part = MessagePart::file_bytes(Some("a.txt".into()), Some("text/plain".into()), b"hi");
    assert_eq!(
        part_to_v1(&serde_json::to_value(part).unwrap()),
        json!({ "raw": "aGk=", "mediaType": "text/plain", "filename": "a.txt" })
    );
}

/// The pre-`File` folding (`Data{raw|url}`) still goes out as v1, with the
/// octet-stream default when it names no media type.
#[test]
fn a_legacy_data_raw_part_still_goes_out_as_raw() {
    let legacy =
        json!({ "kind": "data", "mimeType": "application/pdf", "data": { "raw": "aGk=" } });
    assert_eq!(
        part_to_v1(&legacy),
        json!({ "raw": "aGk=", "mediaType": "application/pdf" })
    );
}

/// Non-object v1 metadata is dropped, not carried into a `File` part the
/// legacy type would reject.
#[test]
fn non_object_metadata_does_not_break_the_file_part() {
    for meta in [json!(null), json!(1), json!("s"), json!([1])] {
        let legacy = part_from_v1(&json!({ "url": "https://x/y", "metadata": meta }));
        assert!(legacy.get("metadata").is_none(), "{legacy}");
        let parsed: MessagePart = serde_json::from_value(legacy.clone()).unwrap();
        assert!(matches!(parsed, MessagePart::File { .. }), "{legacy}");
    }
}

#[test]
fn media_types_default_by_kind() {
    let raw = part_from_v1(&json!({ "raw": "AA==" }));
    assert!(raw["file"].get("mimeType").is_none(), "{raw}");
    let url = part_from_v1(&json!({ "url": "u" }));
    assert!(url["file"].get("mimeType").is_none(), "{url}");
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
