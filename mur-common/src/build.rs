//! Compile-time build identity. `SHORT_SHA` is the git commit the binary was
//! built from (set by build.rs), or "unknown" for git-less builds (crates.io).
//! Used to detect when a running agent's binary differs from the installed one.

/// 12-char git sha of this build, or "unknown".
pub const SHORT_SHA: &str = env!("MUR_GIT_SHA");

/// A2A method-surface version. Bump ONLY on incompatible change to a dialed
/// method (added method, changed params/result contract). Carried in
/// `running.lock` AgentCard; dial refuses a method whose
/// `method_min_proto` exceeds the peer's advertised proto.
pub const A2A_PROTO_VERSION: u32 = 11;

/// The first proto whose runtimes emit `turn/heartbeat` (spec 2026-09-12
/// execution-limits §3.6). The dial gives such a peer a 90 s idle timeout.
pub const HEARTBEAT_MIN_PROTO: u32 = 2;

/// The first proto serving `hitl/list` and `hitl/forget` (#1806).
pub const HITL_MEMORY_MIN_PROTO: u32 = 3;

/// The first proto serving `hitl/pending` and honouring `wait_approval_secs`
/// on `message/send` (#2085).
pub const HITL_PARK_MIN_PROTO: u32 = 4;

/// The first proto serving `channel/consult` (channel consult, answerer side).
pub const CONSULT_MIN_PROTO: u32 = 5;

/// Name of the channel consult method, shared by its handler and its dialers.
pub const CHANNEL_CONSULT_METHOD: &str = "channel/consult";

/// The first proto serving `hitl/shadow_verdict` (reviewer spec §9).
pub const HITL_SHADOW_MIN_PROTO: u32 = 6;

/// The first proto whose runtimes accept the v2 owner proof (#2498). Every
/// owner method needs it: an older runtime cannot read a v2 proof and would
/// refuse the call as a home mismatch, so the dialer says "restart the
/// agent" before sending instead.
pub const OWNER_PROOF_V2_MIN_PROTO: u32 = 7;

/// The first proto serving `hitl/shadow_skip` and sending
/// `reviewer_ineligible` on a gated call (shadow-skip spec §7).
pub const HITL_SHADOW_SKIP_MIN_PROTO: u32 = 8;

/// The first proto serving the A2A v1 `SendStreamingMessage` (alignment
/// spec, decision A1).
pub const V1_STREAMING_MIN_PROTO: u32 = 9;

/// The first proto whose runtimes hold the replaced approval token and take a
/// proof on an approval answer. Everything signed with that token needs it: an
/// older runtime would refuse the call as a home mismatch.
pub const APPROVAL_TOKEN_V2_MIN_PROTO: u32 = 10;

/// The first proto serving `hitl/undo` and `hitl/reviewer_trip`, and taking a
/// `reviewer_verdict` on `tool/hitl_respond` (reviewer spec §6–§8). An older
/// runtime records a reviewer answer as an ordinary one, so the CLI never
/// offers it a release.
pub const HITL_RELEASE_MIN_PROTO: u32 = 11;

/// Name of the A2A v1 streaming send method, shared by its handler and its
/// dialers.
pub const SEND_STREAMING_MESSAGE_METHOD: &str = "SendStreamingMessage";

/// Name of the A2A v1 method that streams a running task's events to a
/// second connection. Served from `V1_STREAMING_MIN_PROTO`.
pub const SUBSCRIBE_TO_TASK_METHOD: &str = "SubscribeToTask";

/// Minimum proto a peer must advertise to accept the dialed `method`. `0` means
/// always available (never gated). Add an entry per method introduced/changed.
pub fn method_min_proto(method: &str) -> u32 {
    let introduced = match method {
        "channel/delegate" => 1,
        crate::hitl::HITL_LIST_METHOD | crate::hitl::HITL_FORGET_METHOD => HITL_MEMORY_MIN_PROTO,
        crate::hitl::HITL_PENDING_METHOD => HITL_PARK_MIN_PROTO,
        CHANNEL_CONSULT_METHOD => CONSULT_MIN_PROTO,
        crate::hitl::HITL_SHADOW_VERDICT_METHOD => HITL_SHADOW_MIN_PROTO,
        crate::hitl::HITL_SHADOW_SKIP_METHOD => HITL_SHADOW_SKIP_MIN_PROTO,
        crate::hitl::HITL_UNDO_METHOD | crate::hitl::HITL_REVIEWER_TRIP_METHOD => {
            HITL_RELEASE_MIN_PROTO
        }
        SEND_STREAMING_MESSAGE_METHOD | SUBSCRIBE_TO_TASK_METHOD => V1_STREAMING_MIN_PROTO,
        _ => 0,
    };
    if crate::owner_call::is_owner_method(method) || crate::owner_call::is_answer_method(method) {
        introduced.max(APPROVAL_TOKEN_V2_MIN_PROTO)
    } else {
        introduced
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_sha_is_set() {
        // Either a real 12-char hex sha, or the "unknown" fallback.
        assert!(
            SHORT_SHA == "unknown" || SHORT_SHA.len() == 12,
            "got {SHORT_SHA:?}"
        );
    }

    #[test]
    fn method_min_proto_gates_channel_delegate_only() {
        // channel/delegate requires the proto that introduced it.
        assert_eq!(method_min_proto("channel/delegate"), 1);
        // Always-available methods are ungated (min 0).
        assert_eq!(method_min_proto("message/send"), 0);
        assert_eq!(method_min_proto("agent/card"), 0);
        const { assert!(A2A_PROTO_VERSION >= HITL_MEMORY_MIN_PROTO) };
        const { assert!(A2A_PROTO_VERSION >= HITL_PARK_MIN_PROTO) };
        assert_eq!(method_min_proto(CHANNEL_CONSULT_METHOD), CONSULT_MIN_PROTO);
        const { assert!(A2A_PROTO_VERSION >= CONSULT_MIN_PROTO) };
        const { assert!(A2A_PROTO_VERSION >= HITL_SHADOW_MIN_PROTO) };
        const { assert!(A2A_PROTO_VERSION >= HITL_SHADOW_SKIP_MIN_PROTO) };
        assert_eq!(
            method_min_proto(SEND_STREAMING_MESSAGE_METHOD),
            V1_STREAMING_MIN_PROTO
        );
        const { assert!(A2A_PROTO_VERSION >= V1_STREAMING_MIN_PROTO) };
        assert_eq!(
            method_min_proto(crate::hitl::HITL_UNDO_METHOD),
            HITL_RELEASE_MIN_PROTO
        );
        const { assert!(A2A_PROTO_VERSION >= HITL_RELEASE_MIN_PROTO) };
        // The current proto is at least the highest gated method.
        const { assert!(A2A_PROTO_VERSION >= 1) };
    }

    /// Everything signed with the approval token needs a runtime that holds
    /// the replaced one, including methods an earlier proto introduced.
    #[test]
    fn every_signed_method_needs_the_replaced_token() {
        const { assert!(A2A_PROTO_VERSION >= APPROVAL_TOKEN_V2_MIN_PROTO) };
        const { assert!(APPROVAL_TOKEN_V2_MIN_PROTO > V1_STREAMING_MIN_PROTO) };
        const { assert!(APPROVAL_TOKEN_V2_MIN_PROTO > OWNER_PROOF_V2_MIN_PROTO) };
        use crate::owner_call::{ANSWER_METHODS, OWNER_METHODS};
        for m in OWNER_METHODS.iter().chain(ANSWER_METHODS) {
            assert!(method_min_proto(m) >= APPROVAL_TOKEN_V2_MIN_PROTO, "{m}");
        }
        // Peer-facing methods keep the proto that introduced them.
        assert_eq!(method_min_proto(CHANNEL_CONSULT_METHOD), CONSULT_MIN_PROTO);
        assert_eq!(method_min_proto("message/send"), 0);
    }
}
