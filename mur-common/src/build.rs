//! Compile-time build identity. `SHORT_SHA` is the git commit the binary was
//! built from (set by build.rs), or "unknown" for git-less builds (crates.io).
//! Used to detect when a running agent's binary differs from the installed one.

/// 12-char git sha of this build, or "unknown".
pub const SHORT_SHA: &str = env!("MUR_GIT_SHA");

/// A2A method-surface version. Bump ONLY on incompatible change to a dialed
/// method (added method, changed params/result contract). Carried in
/// `running.lock` AgentCard; dial refuses a method whose
/// `method_min_proto` exceeds the peer's advertised proto.
pub const A2A_PROTO_VERSION: u32 = 6;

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

/// Minimum proto a peer must advertise to accept the dialed `method`. `0` means
/// always available (never gated). Add an entry per method introduced/changed.
pub fn method_min_proto(method: &str) -> u32 {
    match method {
        "channel/delegate" => 1,
        crate::hitl::HITL_LIST_METHOD | crate::hitl::HITL_FORGET_METHOD => HITL_MEMORY_MIN_PROTO,
        crate::hitl::HITL_PENDING_METHOD => HITL_PARK_MIN_PROTO,
        CHANNEL_CONSULT_METHOD => CONSULT_MIN_PROTO,
        crate::hitl::HITL_SHADOW_VERDICT_METHOD => HITL_SHADOW_MIN_PROTO,
        _ => 0,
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
        assert_eq!(method_min_proto("hitl/forget"), HITL_MEMORY_MIN_PROTO);
        const { assert!(A2A_PROTO_VERSION >= HITL_MEMORY_MIN_PROTO) };
        assert_eq!(method_min_proto("hitl/pending"), HITL_PARK_MIN_PROTO);
        const { assert!(A2A_PROTO_VERSION >= HITL_PARK_MIN_PROTO) };
        assert_eq!(method_min_proto(CHANNEL_CONSULT_METHOD), CONSULT_MIN_PROTO);
        const { assert!(A2A_PROTO_VERSION >= CONSULT_MIN_PROTO) };
        assert_eq!(
            method_min_proto(crate::hitl::HITL_SHADOW_VERDICT_METHOD),
            HITL_SHADOW_MIN_PROTO
        );
        const { assert!(A2A_PROTO_VERSION >= HITL_SHADOW_MIN_PROTO) };
        // The current proto is at least the highest gated method.
        const { assert!(A2A_PROTO_VERSION >= 1) };
    }
}
