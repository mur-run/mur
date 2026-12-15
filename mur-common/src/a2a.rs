//! A2A v0.3 protocol envelope types.
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String, // "user" | "agent" | "system"
    pub parts: Vec<MessagePart>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum MessagePart {
    Text {
        text: String,
    },
    Data {
        #[serde(rename = "mimeType")]
        mime_type: String,
        data: serde_json::Value,
    },
    /// A2A v0.3 `FilePart`: `{"kind":"file","file":{...}}`. The file is
    /// either inlined as base64 `bytes` or referenced by `uri`.
    File {
        file: FileContent,
        /// Optional part-level metadata (v0.3 `Part.metadata`, a JSON
        /// object). Carried verbatim so a peer's metadata survives a round
        /// trip; a non-object value (including an explicit `null`) is
        /// rejected at deserialize time — omit the key instead.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_object"
        )]
        metadata: Option<serde_json::Map<String, serde_json::Value>>,
    },
}

/// Only called when the `metadata` key is present (absent falls back to
/// `default`), so an explicit `null` reaches `Map::deserialize` and fails
/// instead of being read as `None`.
fn present_object<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, D::Error> {
    serde_json::Map::deserialize(d).map(Some)
}

/// Body of a [`MessagePart::File`]. Exactly one of `bytes` / `uri` is on the
/// wire. Deserialization rejects an object carrying both or neither, rather
/// than silently picking one and dropping the other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum FileContent {
    Bytes(FileWithBytes),
    Uri(FileWithUri),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileWithBytes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Standard base64 (RFC 4648, padded) of the file content.
    pub bytes: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileWithUri {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub uri: String,
}

impl<'de> Deserialize<'de> for FileContent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;

        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            name: Option<String>,
            #[serde(rename = "mimeType", default)]
            mime_type: Option<String>,
            // Outer `Option` = key present; inner = value. A plain
            // `Option<String>` reads an explicit `null` as absent, which
            // would let `{"bytes":"..","uri":null}` slip past the
            // exactly-one check and silently drop `uri`.
            #[serde(default, deserialize_with = "present")]
            bytes: Option<Option<String>>,
            #[serde(default, deserialize_with = "present")]
            uri: Option<Option<String>>,
        }

        fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
            Option::<String>::deserialize(d).map(Some)
        }

        let Raw {
            name,
            mime_type,
            bytes,
            uri,
        } = Raw::deserialize(deserializer)?;
        for (key, value) in [("bytes", &bytes), ("uri", &uri)] {
            if matches!(value, Some(None)) {
                return Err(D::Error::custom(format!(
                    "file part has `{key}: null`; omit the key instead"
                )));
            }
        }
        match (bytes.flatten(), uri.flatten()) {
            (Some(bytes), None) => Ok(FileContent::Bytes(FileWithBytes {
                name,
                mime_type,
                bytes,
            })),
            (None, Some(uri)) => Ok(FileContent::Uri(FileWithUri {
                name,
                mime_type,
                uri,
            })),
            (Some(_), Some(_)) => Err(D::Error::custom(
                "file part has both `bytes` and `uri`; A2A v0.3 allows exactly one",
            )),
            (None, None) => Err(D::Error::custom(
                "file part has neither `bytes` nor `uri`; A2A v0.3 requires exactly one",
            )),
        }
    }
}

impl MessagePart {
    /// Inline file part; `content` is base64-encoded here.
    pub fn file_bytes(name: Option<String>, mime_type: Option<String>, content: &[u8]) -> Self {
        use base64::Engine as _;
        MessagePart::File {
            file: FileContent::Bytes(FileWithBytes {
                name,
                mime_type,
                bytes: base64::engine::general_purpose::STANDARD.encode(content),
            }),
            metadata: None,
        }
    }
}

impl FileWithBytes {
    /// Decoded size without decoding, from the base64 length and padding.
    ///
    /// Only exact for well-formed, padded base64. It does not validate:
    /// malformed input (e.g. `"a"`) yields a meaningless size. Use it as a
    /// cheap pre-check for size limits, and still call [`Self::decode`] to
    /// validate before trusting the content.
    pub fn decoded_len(&self) -> usize {
        let b = self.bytes.as_bytes();
        let pad = b.iter().rev().take_while(|&&c| c == b'=').count().min(2);
        (b.len() / 4 * 3).saturating_sub(pad)
    }

    /// Decode the content. Fails on malformed base64.
    pub fn decode(&self) -> Result<Vec<u8>, base64::DecodeError> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.decode(&self.bytes)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    Submitted,
    Working,
    Completed,
    Failed,
    Cancelled,
    /// Parked on a human approval; resumes to `Working` once answered. The
    /// runtime folds it to `working` on the legacy wire.
    #[serde(rename = "input-required")]
    InputRequired,
    /// Ended because a human denied an approval. The runtime folds it to
    /// `failed` on the legacy wire.
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub state: TaskState,
    pub messages: Vec<Message>,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "completedAt", skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<TaskError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<serde_json::Value>,
    /// Zero or more file artifacts produced by this task. Present when the
    /// task completed with an `output_artifact_path` — the consumer reads
    /// these files byte-by-byte instead of re-typing inline content through
    /// another LLM (#715 Part B).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<Vec<ArtifactInfo>>,
}

/// Metadata for an artifact produced by a task — a file the agent wrote to
/// a known path so callers can read it byte-by-byte instead of re-typing the
/// content through another LLM (issue #715 Part B).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactInfo {
    /// Absolute path the artifact was written to.
    pub path: String,
    /// MIME type (e.g. "text/markdown", "application/json").
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    /// SHA-256 hex digest of the file content, for integrity checking by the
    /// consumer before they use it. Always present when the runtime verified
    /// the file post-completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// File size in bytes.
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskError {
    pub code: String,
    pub message: String,
    pub recoverable: bool,
    /// Boxed so `TaskError` stays small as the `Err` of hot `Result`s:
    /// with serde_json's `preserve_order` (pulled in by lancedb ≥ 0.41)
    /// an inline `Value` pushes it past clippy's `result_large_err` limit.
    /// `Box` is transparent to serde, so the wire format is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Box<serde_json::Value>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String, // always "2.0"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<serde_json::Value>, // None = notification
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
    /// The A2A version the caller speaks, `Major.Minor`. Absent or empty is
    /// `0.3`. Read once by the dispatcher; see [`WireVersion`]. Not inside
    /// `params`: the owner proof is minted over `params`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub a2a_version: Option<String>,
}

/// Which A2A wire dialect a caller declared on the request envelope.
///
/// `Legacy` is `0.3` and is what a caller that declares nothing gets, so
/// nothing that works today changes. `V1` is `1.0`: A2A error codes and the
/// `error.data` `ErrorInfo` array.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WireVersion {
    #[default]
    Legacy,
    V1,
}

impl WireVersion {
    /// Parse the declared `a2a_version`. `Err` carries the rejected value, for
    /// a caller that asked for a version this runtime does not serve.
    pub fn parse(declared: Option<&str>) -> Result<Self, String> {
        match declared.map(str::trim) {
            None | Some("") | Some("0.3") => Ok(Self::Legacy),
            Some("1.0") => Ok(Self::V1),
            Some(other) => Err(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String, // "2.0"
    pub id: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::{
        FileContent, FileWithUri, JsonRpcRequest, Message, MessagePart, TaskError, WireVersion,
    };

    #[test]
    fn wire_version_absent_empty_and_0_3_are_legacy() {
        for declared in [None, Some(""), Some("  "), Some("0.3")] {
            assert_eq!(WireVersion::parse(declared), Ok(WireVersion::Legacy));
        }
    }

    #[test]
    fn wire_version_1_0_is_v1_and_anything_else_is_refused() {
        assert_eq!(WireVersion::parse(Some("1.0")), Ok(WireVersion::V1));
        assert_eq!(WireVersion::parse(Some("2.0")), Err("2.0".into()));
        assert_eq!(WireVersion::parse(Some("1.0.1")), Err("1.0.1".into()));
        assert_eq!(WireVersion::parse(Some("v1")), Err("v1".into()));
    }

    /// A request from a build that predates the field still decodes, and one
    /// that does not declare a version serialises exactly as before.
    #[test]
    fn a2a_version_is_optional_on_the_wire() {
        let old = r#"{"jsonrpc":"2.0","id":1,"method":"tasks/get"}"#;
        let req: JsonRpcRequest = serde_json::from_str(old).unwrap();
        assert!(req.a2a_version.is_none());
        assert_eq!(serde_json::to_string(&req).unwrap(), old);

        let new = r#"{"jsonrpc":"2.0","id":1,"method":"tasks/get","a2a_version":"1.0"}"#;
        let req: JsonRpcRequest = serde_json::from_str(new).unwrap();
        assert_eq!(req.a2a_version.as_deref(), Some("1.0"));
        assert_eq!(serde_json::to_string(&req).unwrap(), new);
    }

    /// The file part must match the A2A v0.3 wire shape exactly, so peers
    /// built on other A2A stacks can read it.
    #[test]
    fn file_part_bytes_wire_format() {
        let part =
            MessagePart::file_bytes(Some("a.txt".into()), Some("text/plain".into()), b"hello");
        let wire =
            r#"{"kind":"file","file":{"name":"a.txt","mimeType":"text/plain","bytes":"aGVsbG8="}}"#;
        assert_eq!(serde_json::to_string(&part).unwrap(), wire);
        let back: MessagePart = serde_json::from_str(wire).unwrap();
        let MessagePart::File {
            file: FileContent::Bytes(f),
            ..
        } = back
        else {
            panic!("expected bytes file part");
        };
        assert_eq!(f.decoded_len(), 5);
        assert_eq!(f.decode().unwrap(), b"hello");
    }

    #[test]
    fn file_part_uri_and_optional_fields() {
        let wire = r#"{"kind":"file","file":{"uri":"file:///x.png"}}"#;
        let part: MessagePart = serde_json::from_str(wire).unwrap();
        let MessagePart::File {
            file:
                FileContent::Uri(FileWithUri {
                    name,
                    mime_type,
                    uri,
                }),
            ..
        } = &part
        else {
            panic!("expected uri file part");
        };
        assert_eq!(
            (name, mime_type, uri.as_str()),
            (&None, &None, "file:///x.png")
        );
        assert_eq!(serde_json::to_string(&part).unwrap(), wire);
    }

    /// A file part with neither `bytes` nor `uri` is malformed, not empty.
    #[test]
    fn file_part_without_content_is_rejected() {
        let wire = r#"{"kind":"file","file":{"name":"a.txt"}}"#;
        assert!(serde_json::from_str::<MessagePart>(wire).is_err());
    }

    /// Both `bytes` and `uri` is ambiguous: reject it instead of silently
    /// keeping one and dropping the other.
    #[test]
    fn file_part_with_bytes_and_uri_is_rejected() {
        let wire = r#"{"kind":"file","file":{"bytes":"aGk=","uri":"https://e.x/f"}}"#;
        let err = serde_json::from_str::<MessagePart>(wire).unwrap_err();
        assert!(err.to_string().contains("both"), "{err}");
    }

    /// An explicit `null` is not "absent": it must not let a file part
    /// carry both keys and silently lose one of them.
    #[test]
    fn file_part_with_null_bytes_or_uri_is_rejected() {
        for wire in [
            r#"{"kind":"file","file":{"bytes":"aGk=","uri":null}}"#,
            r#"{"kind":"file","file":{"bytes":null,"uri":"https://e.x/f"}}"#,
            r#"{"kind":"file","file":{"bytes":null}}"#,
            r#"{"kind":"file","file":{"uri":null}}"#,
            r#"{"kind":"file","file":{"bytes":null,"uri":null}}"#,
        ] {
            let err = serde_json::from_str::<MessagePart>(wire).unwrap_err();
            assert!(err.to_string().contains("null"), "{wire}: {err}");
        }
    }

    /// A non-string `bytes`/`uri` is a type error, not a fallback.
    #[test]
    fn file_part_with_non_string_content_is_rejected() {
        for wire in [
            r#"{"kind":"file","file":{"bytes":42}}"#,
            r#"{"kind":"file","file":{"uri":["https://e.x/f"]}}"#,
        ] {
            assert!(serde_json::from_str::<MessagePart>(wire).is_err(), "{wire}");
        }
    }

    /// Part-level metadata from a peer survives a round trip, and is
    /// omitted from the wire when absent.
    #[test]
    fn file_part_metadata_round_trips() {
        let wire =
            r#"{"kind":"file","file":{"uri":"https://e.x/f"},"metadata":{"origin":"peer","n":2}}"#;
        let part: MessagePart = serde_json::from_str(wire).unwrap();
        let MessagePart::File { metadata, .. } = &part else {
            panic!("expected file part");
        };
        assert_eq!(
            metadata.clone().map(serde_json::Value::Object),
            Some(serde_json::json!({"origin": "peer", "n": 2}))
        );
        // Compare as values: serde_json does not preserve map key order.
        assert_eq!(
            serde_json::to_value(&part).unwrap(),
            serde_json::from_str::<serde_json::Value>(wire).unwrap()
        );

        let bare = MessagePart::file_bytes(None, None, b"x");
        assert!(!serde_json::to_string(&bare).unwrap().contains("metadata"));
    }

    /// An empty metadata object is kept as `{}`, not dropped to absent.
    #[test]
    fn file_part_empty_metadata_object_round_trips() {
        let wire = r#"{"kind":"file","file":{"uri":"https://e.x/f"},"metadata":{}}"#;
        let part: MessagePart = serde_json::from_str(wire).unwrap();
        let MessagePart::File { metadata, .. } = &part else {
            panic!("expected file part");
        };
        assert_eq!(metadata.as_ref().map(|m| m.len()), Some(0));
        assert_eq!(
            serde_json::to_value(&part).unwrap(),
            serde_json::from_str::<serde_json::Value>(wire).unwrap()
        );
    }

    /// v0.3 `Part.metadata` is an object; any other JSON value, including
    /// an explicit `null`, is rejected.
    #[test]
    fn file_part_non_object_metadata_is_rejected() {
        for meta in ["null", r#""s""#, "1", "true", "[1,2]"] {
            let wire =
                format!(r#"{{"kind":"file","file":{{"uri":"https://e.x/f"}},"metadata":{meta}}}"#);
            assert!(
                serde_json::from_str::<MessagePart>(&wire).is_err(),
                "{wire}"
            );
        }
    }

    /// `decoded_len` does not validate; `decode` is what rejects bad input.
    #[test]
    fn malformed_base64_is_caught_by_decode() {
        for bad in ["a", "!!!!", "aGVsbG8"] {
            let f = super::FileWithBytes {
                name: None,
                mime_type: None,
                bytes: bad.into(),
            };
            let _ = f.decoded_len(); // must not panic
            assert!(f.decode().is_err(), "{bad:?} should fail to decode");
        }
    }

    #[test]
    fn text_part_wire_format_unchanged() {
        let wire = r#"{"kind":"text","text":"hi"}"#;
        let part: MessagePart = serde_json::from_str(wire).unwrap();
        assert!(matches!(&part, MessagePart::Text { text } if text == "hi"));
        assert_eq!(serde_json::to_string(&part).unwrap(), wire);
    }

    #[test]
    fn data_part_wire_format_unchanged() {
        let wire = r#"{"kind":"data","mimeType":"application/json","data":{"a":1}}"#;
        let part: MessagePart = serde_json::from_str(wire).unwrap();
        assert!(
            matches!(&part, MessagePart::Data { mime_type, .. } if mime_type == "application/json")
        );
        assert_eq!(serde_json::to_string(&part).unwrap(), wire);
    }

    #[test]
    fn missing_or_unknown_kind_is_rejected() {
        for wire in [r#"{"text":"hi"}"#, r#"{"kind":"video","text":"hi"}"#] {
            assert!(
                serde_json::from_str::<MessagePart>(wire).is_err(),
                "{wire} should be rejected"
            );
        }
    }

    #[test]
    fn decoded_len_matches_padding() {
        for n in 0..8usize {
            let content = vec![7u8; n];
            let MessagePart::File {
                file: FileContent::Bytes(f),
                ..
            } = MessagePart::file_bytes(None, None, &content)
            else {
                unreachable!()
            };
            assert_eq!(f.decoded_len(), n, "len {n}");
        }
    }

    /// Existing text/data messages keep their wire format.
    #[test]
    fn mixed_message_round_trips() {
        let wire = r#"{"role":"user","parts":[{"kind":"text","text":"hi"},{"kind":"data","mimeType":"application/json","data":{"a":1}},{"kind":"file","file":{"uri":"https://e.x/f"}}]}"#;
        let msg: Message = serde_json::from_str(wire).unwrap();
        assert_eq!(msg.parts.len(), 3);
        assert_eq!(serde_json::to_string(&msg).unwrap(), wire);
    }

    /// Boxing `details` must not change the wire format: peers on older
    /// builds send and expect a bare JSON value here.
    #[test]
    fn task_error_details_wire_format_unchanged() {
        let wire = r#"{"code":"x","message":"m","recoverable":false,"details":{"k":[1,2]}}"#;
        let err: TaskError = serde_json::from_str(wire).unwrap();
        assert_eq!(
            err.details.as_deref(),
            Some(&serde_json::json!({"k": [1, 2]}))
        );
        assert_eq!(serde_json::to_string(&err).unwrap(), wire);

        let bare = r#"{"code":"x","message":"m","recoverable":true}"#;
        let err: TaskError = serde_json::from_str(bare).unwrap();
        assert!(err.details.is_none());
        assert_eq!(serde_json::to_string(&err).unwrap(), bare);
    }
}
