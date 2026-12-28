//! Owner-only socket methods, and the proof that a call comes from the owner.
//!
//! An agent's socket is reachable by every peer its `accepts_from` admits —
//! with the usual `['*']`, every other agent. Some methods there are the
//! owner's controls, not conversation: rewriting the vault, switching the
//! model, cancelling or steering a turn, forgetting HITL decisions. A peer
//! that may *talk* to an agent must not *operate* it.
//!
//! The runtime admits an owner method without proof only from stdio, whose
//! peer launched it. Every socket caller, the agent's own lineage included,
//! must present a proof derived from the home's approval token
//! ([`crate::hitl::approval_token`]): it lives in `secrets/`, which sealed
//! agents can neither read nor write, so the Hub and the CLI can prove they
//! are the user and an agent's `bash` cannot. The one exception is a task's
//! submitter, which may `tasks/get` / `tasks/cancel` the task it started.
//!
//! Lineage alone cannot say "the user": a process that daemonizes is
//! reparented to init and looks like it. The token can.
//!
//! The proof (v2, #2498) is an HMAC under the token, never the token itself,
//! over the target agent, the method, the exact params, and a fresh stamp —
//! see [`proof`] for the wire form. The dialer finds the socket through the
//! target's `running.lock`, which that agent may rewrite, so whatever is sent
//! may land on a socket the agent controls. What it captures there is useless
//! to it: bound to its own name, it is worthless on any other agent; bound to
//! the params, it cannot be re-aimed at another `secret/set` or `model/set`;
//! stamped, it expires after [`proof::WINDOW_SECS`]; and the runtime admits a
//! given nonce once ([`SeenProofs`]), so even an unchanged call cannot be
//! repeated. The one thing it can still do is forward the captured call
//! unchanged, once, within the window — exactly what the owner asked for.

use std::io;
use std::path::Path;

use serde_json::Value;

pub mod proof;
mod replay;

pub use proof::{Refusal, Stamp, mint, now_secs, verify};
pub use replay::SeenProofs;

/// The param that carries the proof. The runtime strips it before the
/// handler runs.
pub const PARAM: &str = "owner_proof";

/// Methods served only to the agent itself or its owner.
///
/// Not here, on purpose: peer-facing methods `accepts_from` already governs
/// (`message/send`, `agent/card`, `skills/get`, `channel/delegate`,
/// `channel/consult`); [`ANSWER_METHODS`], whose handlers check the proof
/// themselves; `shim/hello`, which has the shim ticket; and
/// `tools/*`, which is self-only — not even the owner runs an agent's tools
/// over its socket.
pub const OWNER_METHODS: &[&str] = &[
    "secret/set",
    "secret/delete",
    "model/set",
    "effort/set",
    "memory/reload",
    "tasks/get",
    "tasks/list",
    "tasks/cancel",
    crate::build::SUBSCRIBE_TO_TASK_METHOD,
    "turn/steer",
    "turn/background",
    crate::hitl::HITL_LIST_METHOD,
    crate::hitl::HITL_FORGET_METHOD,
    crate::hitl::HITL_PENDING_METHOD,
    "tool/test_hitl_request",
];

pub fn is_owner_method(method: &str) -> bool {
    OWNER_METHODS.contains(&method)
}

/// Methods that release or record an approval, and the one that reads the
/// full call an approval is about. They take the same proof, but
/// the runtime does not turn away a call without one: anyone may deny.
///
/// Signed only by [`attach_answer`], never by [`attach`]. The dialer runs
/// `attach` on every call, including the ones the daemon forwards from a
/// paired phone with whatever method the phone named. Signing these there
/// would turn any forwarded call into the owner's approval.
pub const ANSWER_METHODS: &[&str] = &[
    crate::hitl::TOOL_HITL_RESPOND_METHOD,
    crate::hitl::HITL_PARKED_CALL_METHOD,
    crate::egress_event::GRANT_METHOD,
    crate::hitl::HITL_SHADOW_VERDICT_METHOD,
    crate::hitl::HITL_SHADOW_SKIP_METHOD,
    crate::hitl::HITL_UNDO_METHOD,
    crate::hitl::HITL_REVIEWER_TRIP_METHOD,
];

pub fn is_answer_method(method: &str) -> bool {
    ANSWER_METHODS.contains(&method)
}

/// Put the owner proof on `params` when `method` is an owner method.
///
/// The proof covers `params` as they are at this call, so attach it last,
/// after every other field is set. Every other method is left alone, so the
/// proof never travels further than it must. When no token exists yet the
/// params go out bare and the runtime's refusal says why. `params` that are
/// not an object (`null`) become one.
pub fn attach(params: &mut Value, mur_home: &Path, agent: &str, method: &str) -> io::Result<()> {
    if !is_owner_method(method) {
        return Ok(());
    }
    sign(params, mur_home, agent, method)
}

/// Put the owner proof on the params of an answer the caller itself is giving
/// (see [`ANSWER_METHODS`]). Same rules as [`attach`]: call it last, with
/// `agent` spelled as on disk. Any other method is the caller's mistake.
pub fn attach_answer(
    params: &mut Value,
    mur_home: &Path,
    agent: &str,
    method: &str,
) -> io::Result<()> {
    if !is_answer_method(method) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{method} is not an approval answer"),
        ));
    }
    sign(params, mur_home, agent, method)
}

fn sign(params: &mut Value, mur_home: &Path, agent: &str, method: &str) -> io::Result<()> {
    let Some(token) = crate::hitl::approval_token::read(mur_home)? else {
        return Ok(());
    };
    if params.is_null() {
        *params = Value::Object(Default::default());
    }
    let Some(obj) = params.as_object_mut() else {
        return Ok(());
    };
    // The proof covers the params exactly as the runtime will see them once
    // it strips the proof: so never over a stale proof left in by a caller.
    obj.remove(PARAM);
    let p = mint(&token, agent, method, params);
    if let Some(obj) = params.as_object_mut() {
        obj.insert(PARAM.to_string(), Value::String(p));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
