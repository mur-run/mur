//! Which `HitlResponse.surface` values are a human answering (spec §7).
//!
//! An allowlist, not a deny list: a new machine surface (`reviewer`,
//! `shadow`, anything later) is excluded by default instead of by someone
//! remembering to add it. `auto` (a CLI session lane) and `unknown` (a writer
//! that named no surface) are not human.

/// Surfaces where a person pressed the key.
///
/// `mcp` is deliberately absent (#2638): an MCP client's elicitation answer
/// cannot be shown to come from a person. A headless backend (`claude -p`)
/// answers `cancel` without asking anyone, and nothing stops another client
/// from auto-accepting. So an `mcp` answer is recorded but never settles the
/// gate, is never remembered, and never replays.
pub const HUMAN_SURFACES: &[&str] = &[CLI_SURFACE, HUB_SURFACE, IOS_SURFACE];

/// The surface tests write. Accepted only where the caller opts in under
/// its own `#[cfg(test)]`: `cfg(test)` here would apply to this crate's
/// tests only, never to a dependent crate's.
pub const TEST_SURFACE: &str = "test";

/// The surface for an answer no person gave at the moment of asking: a
/// session lane / "don't ask again" grant replaying an earlier answer. Never
/// human, so it is never replayed again in its own right.
pub const AUTO_SURFACE: &str = "auto";

/// The Hub desktop app, when a person pressed Allow / Deny on a card.
pub const HUB_SURFACE: &str = "hub";

/// A terminal: murmur, `mur agent hitl`, `mur channel`, a review session.
pub const CLI_SURFACE: &str = "cli";

/// An MCP client's elicitation answer, relayed by the runtime's shim. Not a
/// human surface: see [`HUMAN_SURFACES`].
pub const MCP_SURFACE: &str = "mcp";

/// The iOS companion app, when a person approved or rejected on the phone.
pub const IOS_SURFACE: &str = "ios";

/// A standing policy grant settling a call without asking. Never human.
pub const POLICY_SURFACE: &str = "policy";

/// The reviewer model releasing a call (spec §9). Never human, so a
/// reviewer release is never replayed as a remembered decision. Nothing
/// writes it while the reviewer is shadow-only.
pub const REVIEWER_SURFACE: &str = "reviewer";

/// The responder named no surface. Recorded, never guessed, never human.
pub const UNKNOWN_SURFACE: &str = "unknown";

use crate::channel::ChannelActor;

pub fn is_human_surface(surface: &str) -> bool {
    HUMAN_SURFACES.contains(&surface)
}

/// Whether a response settles the request it names: a human answer, or the
/// gate's own `auto` / `policy` record of an automatic grant. `reviewer`,
/// `shadow`, `unknown` and anything else are ignored by the gate (which keeps
/// waiting), so a display must not call the request answered either.
///
/// `auto` / `policy` count only when `actor` is [`ChannelActor::System`]: the
/// gate writes that record itself and settles the call without waiting. The
/// gate's wait loop ignores those surfaces from anyone, so the same surface
/// under another actor is a response the gate never honours, and the request
/// it names is still open. A human surface counts only under
/// [`ChannelActor::Human`]: the wait loop's authority check rejects every
/// other actor, `System` included. An `Agent` actor never closes a request:
/// it cannot stand in for a human by claiming a human surface.
///
/// `actor` is the writer's own claim, so this is a display-side inference for
/// pure readers (index, `pending`, fleet rail, follow), not an authorization
/// check; the gate verifies signatures itself.
pub fn closes_request(actor: &ChannelActor, surface: &str) -> bool {
    match actor {
        // An agent never answers a human prompt, whatever surface it claims.
        ChannelActor::Agent { .. } => false,
        ChannelActor::Human { .. } => is_human_surface(surface),
        // The gate's own automatic grant; it never writes a human surface.
        ChannelActor::System => surface == AUTO_SURFACE || surface == POLICY_SURFACE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_surfaces_are_an_allowlist() {
        for s in ["cli", "hub", "ios"] {
            assert!(is_human_surface(s), "{s}");
        }
        for s in [
            "reviewer", "shadow", "auto", "policy", "unknown", "", "CLI", "test", "mcp",
        ] {
            assert!(!is_human_surface(s), "{s}");
        }
        assert!(!is_human_surface(AUTO_SURFACE));
        assert!(is_human_surface(HUB_SURFACE));
        assert!(is_human_surface(CLI_SURFACE));
        assert!(!is_human_surface(MCP_SURFACE));
        assert!(is_human_surface(IOS_SURFACE));
        assert!(!is_human_surface(POLICY_SURFACE));
        assert!(!is_human_surface(UNKNOWN_SURFACE));
        assert!(!is_human_surface(REVIEWER_SURFACE));
    }

    fn human() -> ChannelActor {
        ChannelActor::Human {
            name: "you".into(),
            key: None,
        }
    }

    fn agent() -> ChannelActor {
        ChannelActor::Agent { id: "qa".into() }
    }

    #[test]
    fn closes_request_branches_on_actor() {
        const CASES: &[(&str, bool, bool, bool)] = &[
            // surface, system, human, agent
            ("cli", false, true, false),
            ("hub", false, true, false),
            ("ios", false, true, false),
            ("mcp", false, false, false),
            ("auto", true, false, false),
            ("policy", true, false, false),
            ("reviewer", false, false, false),
            ("shadow", false, false, false),
            ("unknown", false, false, false),
            ("", false, false, false),
            ("CLI", false, false, false),
        ];
        let keyed = ChannelActor::Human {
            name: "you".into(),
            key: Some("k".into()),
        };
        for (s, sys, hum, ag) in CASES {
            assert_eq!(closes_request(&ChannelActor::System, s), *sys, "system {s}");
            assert_eq!(closes_request(&human(), s), *hum, "human {s}");
            assert_eq!(closes_request(&keyed, s), *hum, "keyed human {s}");
            assert_eq!(closes_request(&agent(), s), *ag, "agent {s}");
        }
    }
}
