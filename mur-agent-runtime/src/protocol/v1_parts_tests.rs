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

/// A `Data` part whose JSON happens to hold `url` / `raw` keys is still a
/// v1 `data` part: nothing in it is dropped (review point 1).
#[test]
fn data_with_url_or_raw_keys_goes_out_as_data() {
    for data in [
        json!({ "url": "https://x/y", "title": "Example" }),
        json!({ "raw": "aGk=" }),
        json!({ "base64": "aGk=", "caption": "c" }),
    ] {
        let legacy = json!({ "kind": "data", "mimeType": "image/png", "data": data });
        assert_eq!(
            part_to_v1(&legacy),
            json!({ "data": data, "mediaType": "image/png" }),
            "{legacy}"
        );
    }
}

/// An image `raw` part keeps its filename and metadata through the image
/// `Data` shape (review point 2), and still renders as an image.
#[test]
fn an_image_part_keeps_filename_and_metadata() {
    let v1 = json!({ "raw": "aGk=", "mediaType": "image/png", "filename": "a.png", "metadata": { "k": 1 } });
    let legacy = part_from_v1(&v1);
    assert_eq!(legacy["data"]["metadata"], json!({ "k": 1 }));
    let parsed: MessagePart = serde_json::from_value(legacy).unwrap();
    assert_eq!(part_to_v1(&serde_json::to_value(parsed).unwrap()), v1);
}

/// Two content fields, or none, are left for the deserializer to refuse
/// instead of one being picked silently (review point 3).
#[test]
fn a_part_with_several_or_no_content_fields_is_refused() {
    for v1 in [
        json!({ "raw": "aGk=", "url": "https://x/y" }),
        json!({ "text": "hi", "data": { "k": 1 } }),
        json!({ "mediaType": "text/plain" }),
    ] {
        let legacy = part_from_v1(&v1);
        assert_eq!(legacy, v1);
        assert!(
            serde_json::from_value::<MessagePart>(legacy).is_err(),
            "{v1}"
        );
    }
}

/// Media types match without case and need a subtype (review point 4).
#[test]
fn image_detection_ignores_case_and_needs_a_subtype() {
    let upper = part_from_v1(&json!({ "raw": "aGk=", "mediaType": "Image/PNG" }));
    assert_eq!(
        upper,
        json!({ "kind": "data", "mimeType": "image/png", "data": { "base64": "aGk=" } })
    );
    let bare = part_from_v1(&json!({ "raw": "aGk=", "mediaType": "image/" }));
    assert_eq!(bare["kind"], "file", "{bare}");
    let parsed: MessagePart = serde_json::from_value(bare).unwrap();
    assert!(matches!(parsed, MessagePart::File { .. }));
}

/// Optional fields of the wrong type are dropped, never fail the message
/// (review point 5).
#[test]
fn wrongly_typed_optional_fields_are_dropped() {
    for v1 in [
        json!({ "raw": "AA==", "filename": 42 }),
        json!({ "url": "https://x/y", "mediaType": ["a"] }),
        json!({ "raw": "aGk=", "mediaType": "image/png", "filename": {}, "metadata": 1 }),
    ] {
        let legacy = part_from_v1(&v1);
        serde_json::from_value::<MessagePart>(legacy.clone())
            .unwrap_or_else(|e| panic!("refused {legacy}: {e}"));
        let body = legacy.get("file").unwrap_or(&legacy["data"]);
        for key in ["name", "filename", "mimeType"] {
            if key == "mimeType" && legacy["kind"] == "data" {
                continue; // the image's own media type, well-typed
            }
            assert!(body.get(key).is_none(), "{key} kept in {legacy}");
        }
        assert!(body.get("metadata").is_none(), "metadata kept in {legacy}");
        assert!(
            legacy.get("metadata").is_none(),
            "metadata kept in {legacy}"
        );
    }
}

/// An image-looking `Data` body with a wrongly typed optional field is
/// user JSON, not the image shape: it goes out as v1 `data` whole
/// (re-review point A).
#[test]
fn an_image_body_with_wrongly_typed_fields_goes_out_as_data() {
    for data in [
        json!({ "base64": "aGk=", "filename": 42, "metadata": ["important"] }),
        json!({ "base64": "aGk=", "filename": 42 }),
        json!({ "base64": "aGk=", "metadata": "x" }),
    ] {
        let legacy = json!({ "kind": "data", "mimeType": "image/png", "data": data });
        assert_eq!(
            part_to_v1(&legacy),
            json!({ "data": data, "mediaType": "image/png" })
        );
    }
}

/// Only the `type/subtype` is lowercased; parameter values keep their case,
/// and an empty subtype before parameters is not an image (re-review B).
#[test]
fn media_type_parameters_keep_their_case() {
    let legacy = part_from_v1(&json!({
        "raw": "aGk=", "mediaType": "Image/SVG+XML; profile=\"https://example.org/ProfileA\"",
    }));
    assert_eq!(
        legacy["mimeType"],
        "image/svg+xml; profile=\"https://example.org/ProfileA\""
    );
    let empty = part_from_v1(&json!({ "raw": "aGk=", "mediaType": "image/;foo=bar" }));
    assert_eq!(empty["kind"], "file", "{empty}");
    assert_eq!(empty["file"]["mimeType"], "image/;foo=bar");
}

/// The pre-#2875 `Data{url, filename}` shape is ordinary JSON now: it goes
/// out as v1 `data`, unchanged (re-review D).
#[test]
fn a_legacy_data_url_shape_goes_out_as_data() {
    let data = json!({ "url": "https://x/a.pdf", "filename": "a.pdf" });
    let legacy = json!({ "kind": "data", "mimeType": "application/pdf", "data": data });
    assert_eq!(
        part_to_v1(&legacy),
        json!({ "data": data, "mediaType": "application/pdf" })
    );
}

/// A url part with a filename comes back with it.
#[test]
fn a_url_part_keeps_its_filename() {
    let v1 = json!({ "url": "https://x/a.pdf", "filename": "a.pdf" });
    let parsed: MessagePart = serde_json::from_value(part_from_v1(&v1)).unwrap();
    assert_eq!(part_to_v1(&serde_json::to_value(parsed).unwrap()), v1);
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
