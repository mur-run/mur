//! Pure Channel types — no I/O; store logic lives in the `mur-channel` crate.
//!
//! Durable on-disk formats:
//!   - `~/.mur/channels/<id>/events.jsonl` — append-only event log
//!   - `~/.mur/channels/<id>/channel.yaml` — manifest (cached view of log state)
//!
//! # Schema versioning
//!
//! [`CHANNEL_SCHEMA_VERSION`] guards both the event log rows and the manifest.
//! Bump it ONLY when:
//!   1. A required field is renamed or removed, OR
//!   2. A field's semantic meaning changes, OR
//!   3. A new `EventKind` variant carries semantics that older readers must not
//!      silently skip (readers skip unknown/unparseable lines for robustness, so
//!      bump only when a silent skip would corrupt state rather than merely omit
//!      optional data).
//!
//! Adding a new optional field with `#[serde(default)]` does NOT require a bump.
//!
//! ## Backward reads
//! The event log must always remain fold-able from the beginning. When adding new
//! optional fields, annotate them with `#[serde(default)]` so older rows written
//! before the field existed still deserialize cleanly. Manifests follow the same
//! rule: older `channel.yaml` files must load without error.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Schema version for the manifest + event log; breaking changes bump this.
/// v2: `HitlResponse` events carry approval authority — a reader that silently
/// skips one could re-apply a gated effect (v3c).
/// v3: the log may carry a human-signed `owner-key-enrolled` record, the
/// channel's trust root — a reader that skips it would trust or distrust
/// human events wrongly (at-mention phase 2).
pub const CHANNEL_SCHEMA_VERSION: u32 = 3;

/// A2A v0.3 lifecycle vocabulary, serialized on the wire as kebab-case
/// (`input-required`, `canceled`, etc.).
///
/// ## Spelling note
/// `Canceled` (→ `"canceled"`) intentionally follows the A2A v0.3 spec spelling
/// and is a DISTINCT type from [`crate::a2a::TaskState`], which spells the
/// equivalent variant `Cancelled` (two l's). The two enums are bridged by an
/// explicit boundary mapping — not string equality — so the spelling difference
/// is deliberate, not a bug.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ChannelState {
    Submitted,
    Working,
    InputRequired,
    Completed,
    Failed,
    Canceled,
    Rejected,
    /// MUR extension (not in A2A v0.3): the channel has had no activity for an
    /// extended period and was system-marked stale.
    Stale,
}

/// Why a channel exists. Deliberately smaller than the ways a UI may render a
/// channel: Direct vs Group is derived from participants, and Companion/HITL
/// are event-derived states — none of them are purposes.
///
/// `Option<ChannelPurpose>` on `Channel`: `None` means "written before this
/// field existed" and MUST NOT be treated as an explicit `Conversation`.
/// Resolve it for display with `mur_channel::purpose::effective_purpose`;
/// correct it on disk only with `mur channel backfill-purpose`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ChannelPurpose {
    Conversation,
    FleetRun,
    WorkflowRun,
}

/// Who produced an event / is a participant. Named `ChannelActor` to avoid
/// colliding with the pre-existing `mur_common::actor::Actor`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ChannelActor {
    Human {
        name: String,
        /// The human owner's public key (multibase) when the event is signed
        /// with it (at-mention phase 2, D-4). Absent on every event written
        /// before phase 2, and omitted on the wire when `None`, so those
        /// events serialize — and therefore sign — byte-identically.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    Agent {
        id: String,
    },
    System,
}

impl ChannelActor {
    /// The local human owner, from `$USER`/`$USERNAME`, falling back to `you`.
    pub fn local_human() -> Self {
        let name = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "you".to_string());
        ChannelActor::Human { name, key: None }
    }

    /// [`Self::local_human`] carrying the human owner's public key, for an
    /// event signed with it (at-mention phase 2, D-4).
    pub fn local_human_with_key(key: impl Into<String>) -> Self {
        match Self::local_human() {
            ChannelActor::Human { name, .. } => ChannelActor::Human {
                name,
                key: Some(key.into()),
            },
            other => other,
        }
    }
}

/// The role a participant plays within a channel's lifecycle.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ParticipantRole {
    Owner,
    Router,
    Delegate,
    Observer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Participant {
    pub actor: ChannelActor,
    pub role: ParticipantRole,
    pub joined_at: DateTime<Utc>,
}

/// The intent a channel is working toward, with optional acceptance criteria.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Goal {
    #[serde(default)]
    pub statement: String,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
}

/// The durable manifest (a cache of state derivable from the event log).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Channel {
    pub v: u32,
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub goal: Goal,
    pub state: ChannelState,
    /// Why this channel exists. `None` = legacy manifest; see `ChannelPurpose`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<ChannelPurpose>,
    pub owner: ChannelActor,
    #[serde(default)]
    pub participants: Vec<Participant>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum EventKind {
    Message,
    Delegation,
    Handoff,
    ToolCall,
    ToolResult,
    StateChange,
    Artifact,
    HitlRequest,
    HitlResponse,
    Note,
    /// One agent asks another a question (channel consult). Signed by the
    /// asker; the payload is an [`AskPayload`] and `idempotency_key` equals
    /// its `nonce`. Not agent progress: readers that count agent output skip it.
    Ask,
    /// The answerer's reply to an [`EventKind::Ask`]; the payload is an
    /// [`AskReplyPayload`]. Not agent progress, a fleet reply, or a final answer.
    AskReply,
    /// Withdraws one earlier `Human` `Message` from conversation history; the
    /// payload is a [`RetractPayload`]. Readers that fold history skip the
    /// target and this line; audit readers keep both. Not agent progress.
    Retract,
    /// Enrolls the human owner's key for this channel; the payload is an
    /// [`OwnerKeyEnrolledPayload`] (at-mention phase 2, D-5). Not agent
    /// progress. Nothing writes it until phase 2 PR 2.
    OwnerKeyEnrolled,
}

impl EventKind {
    /// True for the consult kinds, which an agent writes beside its work
    /// rather than as part of it. Readers that treat any agent-authored event
    /// as progress, a reply, or a final answer must exclude these.
    pub fn is_consult(self) -> bool {
        matches!(self, EventKind::Ask | EventKind::AskReply)
    }
}

/// Payload of an [`EventKind::Ask`] event. Every field is inside the signed
/// input, so the answerer, the deadline and the nonce cannot be rewritten
/// without breaking the asker's signature.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AskPayload {
    /// The answering agent's name. Only that agent may answer.
    pub to: String,
    /// The question text the answerer sees.
    pub question: String,
    /// Unix-epoch milliseconds after which the answerer refuses the `Ask`.
    pub expires_at_ms: i64,
    /// Single-use id; the event's `idempotency_key` carries the same value.
    pub nonce: String,
}

/// Payload of an [`EventKind::AskReply`] event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AskReplyPayload {
    /// The `nonce` of the [`AskPayload`] this answers.
    pub nonce: String,
    /// The answer text.
    pub text: String,
}

/// The last pre-enrollment line of a channel (at-mention phase 2, D-6):
/// history up to and including `seq` stays trusted under the router's
/// signature. `line_hash` is `mur_channel::store::chain::line_hash` of the raw
/// line at `seq`, because v1-era events carry no `prev_hash` to hash.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HumanCut {
    pub seq: u64,
    pub line_hash: String,
}

/// Payload of an [`EventKind::OwnerKeyEnrolled`] event (at-mention phase 2,
/// D-5/D-6). Owner state lives only in this signed record, never in the
/// manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OwnerKeyEnrolledPayload {
    /// The human owner's public key (multibase).
    pub owner_key: String,
    pub key_version: u32,
    /// `None` for a channel created with an owner, so nothing predates it.
    pub human_cut: Option<HumanCut>,
}

/// Why a [`EventKind::Retract`] was written. Closed vocabulary.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RetractReason {
    /// The user cancelled the turn before it produced anything.
    Cancelled,
}

/// Payload of an [`EventKind::Retract`] event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RetractPayload {
    /// `seq` of the withdrawn event.
    pub target_seq: u64,
    pub reason: RetractReason,
}

/// The `idempotency_key` of the retract of `target_seq`, so a retried append
/// is a no-op.
pub fn retract_idempotency_key(target_seq: u64) -> String {
    format!("retract:{target_seq}")
}

/// Key inside an `Agent` `Note` payload that records the runtime refusing a
/// retract (the cancelled turn had already run tools, so the model keeps the
/// message). A `Note`, not a new `EventKind`, so older readers still parse
/// the line. History readers honour it: the target stays visible, matching
/// what the model sees.
pub const RETRACT_REFUSED_PAYLOAD_KEY: &str = "retract_refused";

/// Body of a [`RETRACT_REFUSED_PAYLOAD_KEY`] note.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct RetractRefusal {
    /// `seq` of the message the retract tried to withdraw.
    pub target_seq: u64,
}

impl RetractRefusal {
    /// The note payload; `text` is for tails (`mur channel follow`).
    pub fn to_payload(self) -> serde_json::Value {
        serde_json::json!({
            RETRACT_REFUSED_PAYLOAD_KEY: self,
            "text": format!(
                "kept message #{}: the cancelled turn had already run tools",
                self.target_seq
            ),
        })
    }

    /// `None` = not a refusal note (or a malformed one).
    pub fn from_payload(payload: &serde_json::Value) -> Option<Self> {
        serde_json::from_value(payload.get(RETRACT_REFUSED_PAYLOAD_KEY)?.clone()).ok()
    }
}

/// The `idempotency_key` of the refusal of `target_seq`'s retract, so a
/// refusal re-observed on a later turn appends nothing.
pub fn retract_refused_idempotency_key(target_seq: u64) -> String {
    format!("retract-refused:{target_seq}")
}

/// The stop word of a turn that failed, in its `turn ended:` marker.
pub const TURN_STOP_FAILED: &str = "failed";
/// The stop word of a turn that was cancelled, in its `turn ended:` marker.
pub const TURN_STOP_CANCELLED: &str = "cancelled";
/// What a failed or cancelled turn's marker tells the user to do next.
pub const TURN_ENDED_CONTINUE: &str =
    "the work above is kept; say `continue` to pick it up from here";

/// How the error text of a model/provider safety refusal starts. The runtime's
/// `LlmError::SafetyPolicyRejected` renders with it; ledgers and markers carry
/// errors as text, so this prefix is how a reader recognises a refusal.
pub const MODEL_REFUSED_PREFIX: &str = "safety policy rejected";
/// What to do about a refusal; it follows the error, which already says the
/// model declined. Never "continue", and never "reword" on its own: the
/// declined request stays in the history the next turn sends, and the same
/// model declines that too.
pub const MODEL_REFUSED_REMEDY: &str = "the declined request stays in this conversation, so this model is likely to decline whatever is sent here next; \
     start a new conversation and reword the request there, or switch models";

/// Is this error text a safety refusal by the model or its provider?
pub fn is_model_refusal(error: &str) -> bool {
    error.starts_with(MODEL_REFUSED_PREFIX)
}

/// A failed turn's error as its reader should see it. A refusal carries its
/// remedy, because the obvious next move, sending again, is the one that
/// cannot work; any other error is left as it is.
pub fn failure_with_advice(error: &str) -> std::borrow::Cow<'_, str> {
    if is_model_refusal(error) {
        format!("{error} — {MODEL_REFUSED_REMEDY}").into()
    } else {
        error.into()
    }
}

/// #2712: `turn ended: <stop> — <remedy>`, the reply slot of a turn that did
/// not complete. One builder for the runtime and murmur: a backgrounded
/// turn's reply may be written by either under the same idempotency key, and
/// the next turn only confirms it when the text matches the runtime's own.
pub fn turn_ended_marker(stop: &str, remedy: Option<&str>) -> String {
    match remedy {
        Some(r) => format!("turn ended: {stop} — {r}"),
        None => format!("turn ended: {stop}"),
    }
}

/// The remedy of a failed turn; `error` is the task error's message.
pub fn failed_turn_remedy(error: &str) -> String {
    let next = if is_model_refusal(error) {
        MODEL_REFUSED_REMEDY
    } else {
        TURN_ENDED_CONTINUE
    };
    format!("{error} — {next}")
}

/// The remedy of a cancelled turn.
pub fn cancelled_turn_remedy() -> String {
    format!("{TURN_STOP_CANCELLED} — {TURN_ENDED_CONTINUE}")
}

/// The whole marker of a failed turn.
pub fn failed_turn_marker(error: &str) -> String {
    turn_ended_marker(TURN_STOP_FAILED, Some(&failed_turn_remedy(error)))
}

/// The whole marker of a cancelled turn.
pub fn cancelled_turn_marker() -> String {
    turn_ended_marker(TURN_STOP_CANCELLED, Some(&cancelled_turn_remedy()))
}

/// #2712: key inside an `Agent` `Message` payload marking a reply written
/// for a turn that had been moved to the background — by the runtime, or by
/// murmur in its stead, in the same shape. The value is the turn's end state in the
/// `mur_job_status` vocabulary ([`BackgroundEnd`]). Additive: readers that do
/// not know it see an ordinary agent message.
pub const BACKGROUND_REPLY_PAYLOAD_KEY: &str = "background";

/// Key inside an `Agent` `Message` payload: the `seq` of the event the reply
/// answers (the turn's `context.channel_seq`). Additive: absent on lines from
/// older writers, and on a note that is not a turn's real end.
pub const REPLY_TO_SEQ_PAYLOAD_KEY: &str = "reply_to_seq";

/// The event an agent reply says it answers, if it says so.
pub fn reply_to_seq(payload: &serde_json::Value) -> Option<u64> {
    payload.get(REPLY_TO_SEQ_PAYLOAD_KEY)?.as_u64()
}

/// How a backgrounded turn ended (`mur_job_status` vocabulary).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BackgroundEnd {
    Done,
    Failed,
    Stopped,
    /// Written by a client that lost the turn's stream: its end is unknown,
    /// and the runtime may still write the real reply after this note. Never
    /// written by the runtime, which always knows how its turn ended.
    Abandoned,
}

impl BackgroundEnd {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Abandoned => "abandoned",
        }
    }

    /// `None` = not a runtime-written background reply.
    pub fn from_payload(payload: &serde_json::Value) -> Option<Self> {
        serde_json::from_value(payload.get(BACKGROUND_REPLY_PAYLOAD_KEY)?.clone()).ok()
    }
}

/// #2712: key in the `turn/background` answer, `true` when the runtime will
/// write the turn's reply into its channel itself. A runtime that predates
/// this (it parks approvals but writes nothing) omits it, so a client reads
/// absent as `false` and keeps the write.
pub const TURN_BACKGROUND_WRITES_REPLY_KEY: &str = "writes_reply";

/// The `idempotency_key` of the reply the runtime writes for backgrounded
/// turn `task_id`, so a retried append is a no-op.
pub fn background_reply_idempotency_key(task_id: &str) -> String {
    format!("bg-reply:{task_id}")
}

/// #2748 review: the key of the note murmur leaves when it lost a
/// backgrounded turn's stream and cannot know how the turn ended. Never the
/// reply's key: the runtime may still be running the turn, and a marker under
/// [`background_reply_idempotency_key`] would turn its real reply into a
/// duplicate and drop it.
pub fn background_lost_idempotency_key(task_id: &str) -> String {
    format!("bg-lost:{task_id}")
}

/// The stop word of a backgrounded turn whose stream the client lost.
pub const TURN_STOP_STREAM_LOST: &str = "stream lost";

/// What murmur leaves in the channel for a backgrounded turn whose stream it
/// lost: the outcome is unknown, and a reply the agent still writes lands
/// after it.
pub fn stream_lost_marker(cause: &str) -> String {
    turn_ended_marker(
        TURN_STOP_STREAM_LOST,
        Some(&format!(
            "{cause} — if the agent still finishes this turn, its reply lands below"
        )),
    )
}

/// One append-only line in `~/.mur/channels/<id>/events.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelEvent {
    pub seq: u64,
    pub ts: DateTime<Utc>,
    pub actor: ChannelActor,
    pub kind: EventKind,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// Detached Ed25519 signature (multibase) by the channel's WRITER over the
    /// canonical sign-input `{v, channel_id, actor, kind, payload,
    /// idempotency_key}` — EXCLUDING the store-assigned `seq`/`ts` (see
    /// `mur-channel` `sign::sign_input`). `None` for legacy/unsigned events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sig: Option<String>,
    /// RESERVED — key version for the signing key (v3d).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_version: Option<u32>,
    /// Hex SHA-256 of the previous raw line in `events.jsonl` (or the genesis
    /// constant for the first line). Set only on sig-input v2 events, which
    /// sign over it; `None` for v1 (externally signed) and unsigned events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_hash: Option<String>,
}

impl ChannelEvent {
    /// True for a human-authored `Message`: something the user typed. Other
    /// human kinds (`OwnerKeyEnrolled`, `HitlResponse`, `Retract`) are control
    /// lines, so a history reader that replays or previews human turns takes
    /// only these (at-mention phase 2, C7).
    pub fn is_human_message(&self) -> bool {
        self.kind == EventKind::Message && matches!(self.actor, ChannelActor::Human { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_turn_is_not_told_to_continue() {
        let refused = failed_turn_remedy(&format!("{MODEL_REFUSED_PREFIX}: declined"));
        assert!(refused.contains(MODEL_REFUSED_REMEDY), "{refused}");
        assert!(!refused.contains(TURN_ENDED_CONTINUE), "{refused}");
        // Any other failure keeps the usual advice.
        assert!(failed_turn_remedy("timeout").contains(TURN_ENDED_CONTINUE));
    }

    #[test]
    fn only_a_refusal_gains_advice_where_the_bare_error_is_shown() {
        let refusal = format!("{MODEL_REFUSED_PREFIX}: declined");
        assert_eq!(
            failure_with_advice(&refusal),
            format!("{refusal} — {MODEL_REFUSED_REMEDY}")
        );
        assert_eq!(failure_with_advice("timeout"), "timeout");
    }

    /// The declined request is still in the history a reworded one is sent
    /// with, so rewording is only advised for a new conversation.
    #[test]
    fn the_refusal_remedy_does_not_advise_rewording_in_place() {
        let (first, rest) = MODEL_REFUSED_REMEDY
            .split_once("; ")
            .expect("a reason, then what to do");
        assert!(first.contains("stays in this conversation"), "{first}");
        assert!(rest.starts_with("start a new conversation"), "{rest}");
    }

    #[test]
    fn human_without_key_serializes_without_key_field() {
        let a = ChannelActor::Human {
            name: "david".into(),
            key: None,
        };
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            r#"{"kind":"human","name":"david"}"#
        );
        let back: ChannelActor =
            serde_json::from_str(r#"{"kind":"human","name":"david"}"#).unwrap();
        assert_eq!(back, a);
        let keyed = ChannelActor::Human {
            name: "david".into(),
            key: Some("zKey".into()),
        };
        assert_eq!(
            serde_json::to_string(&keyed).unwrap(),
            r#"{"kind":"human","name":"david","key":"zKey"}"#
        );
    }

    #[test]
    fn owner_key_enrolled_wire_spelling_is_kebab() {
        assert_eq!(
            serde_json::to_string(&EventKind::OwnerKeyEnrolled).unwrap(),
            r#""owner-key-enrolled""#
        );
        let p = OwnerKeyEnrolledPayload {
            owner_key: "zKey".into(),
            key_version: 1,
            human_cut: Some(HumanCut {
                seq: 4,
                line_hash: "ab".into(),
            }),
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["human_cut"]["seq"], 4);
        assert_eq!(
            serde_json::from_value::<OwnerKeyEnrolledPayload>(v).unwrap(),
            p
        );
    }

    #[test]
    fn local_human_with_key_keeps_the_local_name() {
        let ChannelActor::Human { name, .. } = ChannelActor::local_human() else {
            panic!("local_human is Human");
        };
        assert_eq!(
            ChannelActor::local_human_with_key("zKey"),
            ChannelActor::Human {
                name,
                key: Some("zKey".into())
            }
        );
    }

    #[test]
    fn channel_state_serializes_kebab() {
        let j = serde_json::to_string(&ChannelState::InputRequired).unwrap();
        assert_eq!(j, "\"input-required\"");
    }

    #[test]
    fn event_round_trips() {
        let ev = ChannelEvent {
            seq: 3,
            ts: Utc::now(),
            actor: ChannelActor::Agent { id: "qa".into() },
            kind: EventKind::Message,
            payload: serde_json::json!({ "text": "hello", "task_id": "t-1" }),
            idempotency_key: None,
            sig: None,
            key_version: None,
            prev_hash: None,
        };
        let line = serde_json::to_string(&ev).unwrap();
        let back: ChannelEvent = serde_json::from_str(&line).unwrap();
        assert_eq!(back.seq, 3);
        assert_eq!(back.actor, ChannelActor::Agent { id: "qa".into() });
        assert_eq!(back.payload["text"], "hello");
    }

    #[test]
    fn consult_kinds_round_trip_in_kebab_case() {
        for (kind, wire) in [
            (EventKind::Ask, "\"ask\""),
            (EventKind::AskReply, "\"ask-reply\""),
        ] {
            assert_eq!(serde_json::to_string(&kind).unwrap(), wire);
            assert_eq!(serde_json::from_str::<EventKind>(wire).unwrap(), kind);
            assert!(kind.is_consult());
        }
        assert!(!EventKind::Message.is_consult());
    }

    #[test]
    fn retract_round_trips_with_typed_payload() {
        assert_eq!(
            serde_json::to_string(&EventKind::Retract).unwrap(),
            "\"retract\""
        );
        assert!(!EventKind::Retract.is_consult());
        let p = RetractPayload {
            target_seq: 41,
            reason: RetractReason::Cancelled,
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(
            v,
            serde_json::json!({ "target_seq": 41, "reason": "cancelled" })
        );
        assert_eq!(serde_json::from_value::<RetractPayload>(v).unwrap(), p);
        assert_eq!(retract_idempotency_key(41), "retract:41");
    }

    #[test]
    fn ask_event_round_trips_with_typed_payload() {
        let ask = AskPayload {
            to: "tech-writer".into(),
            question: "what does R7 cover?".into(),
            expires_at_ms: 1_700_000_000_000,
            nonce: "n1".into(),
        };
        let ev = ChannelEvent {
            seq: 4,
            ts: Utc::now(),
            actor: ChannelActor::Agent { id: "pm".into() },
            kind: EventKind::Ask,
            payload: serde_json::to_value(&ask).unwrap(),
            idempotency_key: Some(ask.nonce.clone()),
            sig: None,
            key_version: None,
            prev_hash: None,
        };
        let back: ChannelEvent =
            serde_json::from_str(&serde_json::to_string(&ev).unwrap()).unwrap();
        assert_eq!(back.kind, EventKind::Ask);
        let got: AskPayload = serde_json::from_value(back.payload).unwrap();
        assert_eq!(got, ask);

        let reply = AskReplyPayload {
            nonce: "n1".into(),
            text: "seq reuse".into(),
        };
        let v = serde_json::to_value(&reply).unwrap();
        assert_eq!(serde_json::from_value::<AskReplyPayload>(v).unwrap(), reply);
    }

    #[test]
    fn system_actor_round_trips() {
        let a = ChannelActor::System;
        let j = serde_json::to_string(&a).unwrap();
        assert_eq!(j, "{\"kind\":\"system\"}");
        let back: ChannelActor = serde_json::from_str(&j).unwrap();
        assert_eq!(back, ChannelActor::System);
    }

    #[test]
    fn event_omits_sig_fields_when_absent_and_reads_old_rows() {
        // New events with sig=None must omit the field from JSON (no schema churn).
        let ev = ChannelEvent {
            seq: 0,
            ts: Utc::now(),
            actor: ChannelActor::System,
            kind: EventKind::Note,
            payload: serde_json::json!({}),
            idempotency_key: None,
            sig: None,
            key_version: None,
            prev_hash: None,
        };
        let line = serde_json::to_string(&ev).unwrap();
        assert!(!line.contains("sig"), "sig must be omitted when None");
        assert!(
            !line.contains("key_version"),
            "key_version must be omitted when None"
        );

        // Old rows without the fields must deserialize cleanly.
        let old = r#"{"seq":0,"ts":"2026-06-16T00:00:00Z","actor":{"kind":"system"},"kind":"note","payload":{}}"#;
        let back: ChannelEvent = serde_json::from_str(old).unwrap();
        assert_eq!(back.sig, None);
        assert_eq!(back.key_version, None);
    }

    #[test]
    fn legacy_manifest_without_purpose_deserializes_as_none() {
        // A manifest written before this field existed. Must still load.
        let json = r#"{
            "v": 2,
            "id": "019ed0af-5e38-7912-b554-dc335a8fc2db",
            "title": "chat with mur",
            "state": "working",
            "owner": {"kind": "human", "name": "david"},
            "participants": [],
            "created_at": "2026-08-01T10:00:00Z",
            "updated_at": "2026-08-01T10:00:00Z"
        }"#;
        let ch: Channel = serde_json::from_str(json).expect("legacy manifest must deserialize");
        assert_eq!(
            ch.purpose, None,
            "absent purpose must be None, not a default"
        );
    }

    #[test]
    fn purpose_round_trips_in_kebab_case() {
        let json = r#"{
            "v": 2,
            "id": "x",
            "title": "t",
            "state": "working",
            "owner": {"kind": "system"},
            "participants": [],
            "purpose": "fleet-run",
            "created_at": "2026-08-01T10:00:00Z",
            "updated_at": "2026-08-01T10:00:00Z"
        }"#;
        let ch: Channel = serde_json::from_str(json).unwrap();
        assert_eq!(ch.purpose, Some(ChannelPurpose::FleetRun));

        let back = serde_json::to_string(&ch).unwrap();
        assert!(back.contains(r#""purpose":"fleet-run""#), "got: {back}");
    }

    #[test]
    fn purpose_is_omitted_when_none() {
        let json = r#"{
            "v": 2, "id": "x", "title": "t", "state": "working",
            "owner": {"kind": "system"}, "participants": [],
            "created_at": "2026-08-01T10:00:00Z",
            "updated_at": "2026-08-01T10:00:00Z"
        }"#;
        let ch: Channel = serde_json::from_str(json).unwrap();
        let back = serde_json::to_string(&ch).unwrap();
        assert!(
            !back.contains("purpose"),
            "a None purpose must not be written back as null: {back}"
        );
    }
}
