//! Who may approve: the check `tool/hitl_respond` runs on every `allow`.
//!
//! The agent's socket is reachable by the agent and anything it spawns, so a
//! bare `allow: true` proves nothing. An allow is honoured only when the
//! kernel sandbox is enforcing (otherwise `secrets/` is readable and the token
//! proves nothing either) AND it carries the home's approval token
//! (`mur_common::hitl::approval_token`), which the runtime read before sealing.
//! A deny needs neither: refusing is always safe.

use subtle::ConstantTimeEq;

/// What the runtime holds for checking approvals, fixed at boot.
#[derive(Clone)]
pub struct ApprovalAuthority {
    token: Option<String>,
    sandbox_enforcing: bool,
}

/// Why an `allow` was not honoured. The text goes back to the sender verbatim,
/// so it names the fix and never echoes the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The kernel sandbox is not enforcing, so any secret the agent could be
    /// kept from is readable after all.
    SandboxNotEnforcing,
    /// The runtime could not load the token before sealing.
    NoToken,
    /// The allow came without a token, or with the wrong one.
    BadToken,
    /// The allow came from a CLI turn's MCP shim, relaying an elicitation
    /// answer. Nothing shows that answer to a human — a headless or
    /// auto-accepting MCP client produces it unattended — so it may deny but
    /// never allow (#2747).
    RelayedAllow,
}

impl Refusal {
    pub fn message(self) -> &'static str {
        match self {
            Self::SandboxNotEnforcing => {
                "this agent's sandbox is not enforcing, so no approval can be \
                 trusted on this boot; the call stays denied. Run \
                 `mur agent perm list-paths <agent>` to see the seal state"
            }
            Self::NoToken => {
                "this agent could not load the approval token when it started, \
                 so it cannot accept approvals; the call stays denied. Check \
                 the agent log, then restart the agent"
            }
            Self::BadToken => {
                "the approval did not carry this MUR home's approval token, so \
                 it was not accepted; the call stays denied. Approve from the \
                 Hub or `mur agent cli` running as the same user and MUR_HOME"
            }
            Self::RelayedAllow => {
                "an approval relayed by the MCP client cannot release a gated \
                 call, because nothing shows that prompt to a person; the call \
                 stays denied. Approve it from `mur agent cli` or the Hub, or \
                 with `mur agent hitl <agent> approve <id>` while it is parked"
            }
        }
    }
}

impl ApprovalAuthority {
    pub fn new(token: Option<String>, sandbox_enforcing: bool) -> Self {
        Self {
            token,
            sandbox_enforcing,
        }
    }

    /// Refuses every allow. Test and fallback default.
    pub fn deny_all() -> Self {
        Self::new(None, false)
    }

    /// Decide whether an answer may release the gate.
    pub fn check(&self, allow: bool, presented: Option<&str>) -> Result<(), Refusal> {
        self.check_from(allow, presented, false)
    }

    /// `check`, where `trusted_shim` says the request came over a connection
    /// that redeemed this turn's shim ticket for the approval's own task
    /// (`hitl::shim_ticket`). It no longer stands in for the token (#2747):
    /// the shim only relays what an MCP client answered, and nothing proves a
    /// person saw the question. It only picks the refusal that names why.
    pub fn check_from(
        &self,
        allow: bool,
        presented: Option<&str>,
        trusted_shim: bool,
    ) -> Result<(), Refusal> {
        if !allow {
            return Ok(());
        }
        if !self.sandbox_enforcing {
            return Err(Refusal::SandboxNotEnforcing);
        }
        self.token_matches(presented).map_err(|r| {
            if trusted_shim {
                Refusal::RelayedAllow
            } else {
                r
            }
        })
    }

    fn token_matches(&self, presented: Option<&str>) -> Result<(), Refusal> {
        let expected = self.token.as_deref().ok_or(Refusal::NoToken)?;
        let presented = presented.ok_or(Refusal::BadToken)?;
        // Length leaks nothing: every valid token is the same length.
        if bool::from(expected.as_bytes().ct_eq(presented.as_bytes())) {
            Ok(())
        } else {
            Err(Refusal::BadToken)
        }
    }
}

impl ApprovalAuthority {
    /// Whether the caller proved it is the owner, by the same rules an allow
    /// is held to. A deny passes `check_from` unauthenticated (it can only
    /// block), so this is what decides whether its asserted surface may be
    /// believed (#2637). A trusted shim is not the owner (#2747): its deny
    /// still blocks, but is recorded as a non-human answer.
    pub fn authenticates(&self, presented: Option<&str>) -> bool {
        self.check(true, presented).is_ok()
    }

    /// Check that `proof` shows this exact owner-method call on `agent` came
    /// from the user, recently (`mur_common::owner_call`). Single use is the
    /// caller's job: it must still run the stamp through its `SeenProofs`.
    /// Unlike an approval this does not require the seal: an unsealed boot
    /// has no peer boundary to protect, and refusing would lock the owner out
    /// of their own agent's controls.
    pub fn verify_owner(
        &self,
        agent: &str,
        method: &str,
        params: &serde_json::Value,
        proof: &str,
        now: u64,
    ) -> Result<mur_common::owner_call::Stamp, mur_common::owner_call::Refusal> {
        let token = self
            .token
            .as_deref()
            .ok_or(mur_common::owner_call::Refusal::NoToken)?;
        mur_common::owner_call::verify(token, agent, method, params, proof, now)
    }

    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }
}

impl std::fmt::Debug for ApprovalAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalAuthority")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("sandbox_enforcing", &self.sandbox_enforcing)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "aa11";

    #[test]
    fn a_deny_always_passes() {
        for a in [
            ApprovalAuthority::deny_all(),
            ApprovalAuthority::new(Some(T.into()), true),
        ] {
            assert_eq!(a.check(false, None), Ok(()));
            assert_eq!(a.check(false, Some("wrong")), Ok(()));
        }
    }

    #[test]
    fn an_allow_needs_the_token_and_a_sealed_sandbox() {
        let sealed = ApprovalAuthority::new(Some(T.into()), true);
        assert_eq!(sealed.check(true, Some(T)), Ok(()));
        assert_eq!(sealed.check(true, None), Err(Refusal::BadToken));
        assert_eq!(sealed.check(true, Some("")), Err(Refusal::BadToken));
        assert_eq!(sealed.check(true, Some("aa12")), Err(Refusal::BadToken));
        assert_eq!(sealed.check(true, Some("aa11aa11")), Err(Refusal::BadToken));

        let advisory = ApprovalAuthority::new(Some(T.into()), false);
        assert_eq!(
            advisory.check(true, Some(T)),
            Err(Refusal::SandboxNotEnforcing),
            "a correct token proves nothing when secrets/ is readable"
        );

        let tokenless = ApprovalAuthority::new(None, true);
        assert_eq!(tokenless.check(true, Some(T)), Err(Refusal::NoToken));
    }

    #[test]
    fn authenticates_matches_what_an_allow_must_prove() {
        let sealed = ApprovalAuthority::new(Some(T.into()), true);
        assert!(sealed.authenticates(Some(T)));
        assert!(!sealed.authenticates(None));
        assert!(!sealed.authenticates(Some("wrong")));
        let advisory = ApprovalAuthority::new(Some(T.into()), false);
        assert!(!advisory.authenticates(Some(T)));
    }

    #[test]
    fn debug_never_prints_the_token() {
        let s = format!("{:?}", ApprovalAuthority::new(Some(T.into()), true));
        assert!(!s.contains(T), "{s}");
    }

    #[test]
    fn a_trusted_shim_can_deny_but_never_allow_on_its_own() {
        // #2747: the shim relays an MCP client's answer, which no person may
        // have seen. It may block; only the token may release.
        let sealed = ApprovalAuthority::new(Some(T.into()), true);
        assert_eq!(sealed.check_from(false, None, true), Ok(()));
        assert_eq!(
            sealed.check_from(true, None, true),
            Err(Refusal::RelayedAllow)
        );
        assert_eq!(
            sealed.check_from(true, Some("wrong"), true),
            Err(Refusal::RelayedAllow)
        );
        assert_eq!(sealed.check_from(true, Some(T), true), Ok(()));
        assert_eq!(sealed.check_from(true, None, false), Err(Refusal::BadToken));
        let advisory = ApprovalAuthority::new(Some(T.into()), false);
        assert_eq!(
            advisory.check_from(true, None, true),
            Err(Refusal::SandboxNotEnforcing)
        );
        let tokenless = ApprovalAuthority::new(None, true);
        assert_eq!(
            tokenless.check_from(true, None, true),
            Err(Refusal::RelayedAllow)
        );
    }

    #[test]
    fn the_relayed_refusal_names_where_to_approve_instead() {
        let m = Refusal::RelayedAllow.message();
        assert!(m.contains("mur agent cli"), "{m}");
        assert!(m.contains("mur agent hitl"), "{m}");
    }
}
