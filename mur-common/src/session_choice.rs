//! Wire names for a client session's own `/model` and `/effort`.
//!
//! A murmur window names itself with [`SESSION_PARAM`] on `model/set`,
//! `effort/set` and `message/send`; the runtime keys the choice by it. Both
//! sides read these names, so they live below both.
//!
//! The reply says which meaning the runtime gave the call ([`SCOPE_KEY`]). A
//! runtime that predates sessions ignores [`SESSION_PARAM`], switches the
//! whole agent and sends no scope at all, so a caller that asked for a
//! session must read the reply before telling its user "this window".

/// The params key naming the caller's session.
pub const SESSION_PARAM: &str = "session_id";

/// `message/send` params key: what the caller believes the runtime holds for
/// its session, as `{ "model_ref": …, "effort": … }` (`null` = nothing
/// chosen). A runtime that holds something else refuses the turn before it
/// starts ([`MISMATCH_MARKER`]) instead of running it on the wrong setting —
/// the session may have been evicted, or an older resend may have landed
/// after a newer choice.
pub const EXPECT_PARAM: &str = "session_expect";

/// Key of the expected model ref inside [`EXPECT_PARAM`].
pub const EXPECT_MODEL: &str = "model_ref";

/// Key of the expected effort level inside [`EXPECT_PARAM`].
pub const EXPECT_EFFORT: &str = "effort";

/// Leads the error a runtime returns when [`EXPECT_PARAM`] does not match
/// what it holds. The caller resends its choice and replays the turn.
pub const MISMATCH_MARKER: &str = "session choice mismatch";

/// `model/set` / `effort/set` reply key: what the change applied to.
pub const SCOPE_KEY: &str = "scope";

/// [`SCOPE_KEY`] value: the caller's session only.
pub const SCOPE_SESSION: &str = "session";

/// [`SCOPE_KEY`] value: every session of the agent.
pub const SCOPE_AGENT: &str = "agent";

/// `effort/set` `level` that drops the caller's session effort. Not `null`:
/// a runtime that predates sessions ignores [`SESSION_PARAM`] and reads a
/// null level as "clear the whole agent's effort". This word is no effort
/// level, so such a runtime rejects it instead — whichever runtime a
/// `--clear` ends up reaching, that dial can never widen to every window.
/// (A turn's resend of a window with no effort still sends a null level;
/// this constant covers the typed clear only. That resend happens only after
/// the runtime answered [`MISMATCH_MARKER`], which only a runtime that reads
/// [`EXPECT_PARAM`] — and so has sessions — produces; a runtime that
/// predates sessions never reaches it.)
pub const CLEAR_LEVEL: &str = "default";

/// The `model/set` error text for a `model_ref` that is absent or not a
/// string. A runtime that predates sessions answers a model clear (a null
/// `model_ref`) with it, and murmur reads it back to tell that runtime from
/// a real failure — so both sides take it from here, and a reword on either
/// side cannot silently break the other.
pub const MISSING_MODEL_REF: &str = "missing 'model_ref' field";

/// Prefix of the error `Effort`'s `FromStr` returns for a word that is no
/// level, followed by the quoted word. A runtime that predates sessions
/// rejects [`CLEAR_LEVEL`] with exactly this.
pub const UNKNOWN_EFFORT_PREFIX: &str = "unknown effort";
