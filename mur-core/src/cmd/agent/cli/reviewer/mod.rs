//! The CLI half of the HITL reviewer (spec `2026-10-20-hitl-reviewer-model-design`
//! §5.1, §5.1a): which turns the user typed, and the trusted copy of what
//! they typed.
//!
//! The reviewer may only compare a call against text the user entered at the
//! keyboard. The runtime's copy of the conversation passes through the agent
//! process, so it is agent-writable and never used here. Every turn the TUI
//! opens is tagged with a [`TurnOrigin`]; a turn with no origin, or a
//! `Generated` one, has no trusted messages and is reviewed by nobody.

mod client;
pub(crate) mod on;
mod shadow;

pub(crate) use client::{ReviewerModel, model_from_registry};
#[cfg(test)]
pub(crate) use shadow::ShadowPlan;
#[cfg(test)]
pub(crate) use shadow::ShadowSink;
pub(crate) use shadow::{run_shadow, shadow_plan};

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use mur_common::hitl::reviewer::config::{self, ReviewerConfig, ReviewerMode};

/// Who wrote a turn's opening text (spec §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOrigin {
    /// The user typed it and pressed Enter.
    Keystroke,
    /// Built by MUR or carrying agent-authored text: `/search --send`, the
    /// ssh and browser hand-backs, `/browser` instructions, a lost-turn
    /// resend. Any new turn-opening path starts here.
    Generated,
}

/// Per-TUI-session state of `mode: on`.
#[derive(Debug, Default)]
pub(crate) struct OnState {
    /// Gates already reviewed; a gate is reviewed once.
    done: HashSet<String>,
    /// Reviews in flight, for the status line.
    pub(crate) pending: usize,
    /// Model failures in a row. Losing it on exit only delays a trip.
    failures: u32,
    /// Gates the reviewer said did not match the request, by the model that
    /// said it.
    mismatches: HashMap<String, String>,
    tripped: bool,
}

impl OnState {
    pub(crate) fn note_mismatch(&mut self, hitl_id: &str, model: &str) {
        self.mismatches
            .insert(hitl_id.to_string(), model.to_string());
    }
}

/// Tasks that got a message mid-turn. The reviewer is not shown it, and it may
/// take the request back ("wait, keep it"), so nothing later in that turn is
/// released. Shared with reviews in flight, which look again before answering.
#[derive(Debug, Default, Clone)]
pub(crate) struct SteeredTurns(Arc<Mutex<HashSet<String>>>);

impl SteeredTurns {
    pub(crate) fn contains(&self, task_id: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(task_id)
    }

    fn insert(&self, task_id: &str) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(task_id.to_string());
    }
}

/// Per-TUI-session reviewer state. `Default` is the safe value: not enabled,
/// mode `off`, no origins recorded.
#[derive(Debug, Default)]
pub struct ReviewerSession {
    /// Set only by the interactive TUI entry ([`ReviewerSession::for_tui`]).
    /// Plain, piped and every other caller leave it `false` (spec §5.1a).
    pub enabled: bool,
    /// The mode that actually runs, after [`config::mode_in_force`].
    pub mode: ReviewerMode,
    pub config: Option<ReviewerConfig>,
    /// Set by [`ReviewerSession::for_tui`]: [`ReviewerSession::refresh`] reads
    /// the mode and model from disk again.
    follows_disk: bool,
    /// task_id -> who wrote that turn's opening text.
    origins: HashMap<String, TurnOrigin>,
    /// task_id -> the trusted messages of that turn, for `Keystroke` turns
    /// only: its own typed text, preceded by `first_typed` if that applied.
    typed: HashMap<String, Vec<String>>,
    /// The first message the user typed in this conversation, until the next
    /// turn of any origin takes it. Later turns do not get it: the reviewer is
    /// not shown the turns in between, and one may have taken the request back.
    first_typed: Option<String>,
    /// Turns something was sent into while they ran.
    steered: SteeredTurns,
    /// Agent-authored text went into the composer — a `suggest_replies` pick,
    /// the reply ghost, a proposal chip, a GUI panel insert, or a recalled
    /// line that opened a `Generated` turn — and the composer has not been
    /// empty since. While set, Enter opens a `Generated` turn (spec §5.1).
    composer_tainted: bool,
    /// Every line sent in this TUI, by origin, before and after MUR rewrote
    /// it (skill expansion, @-mention routing). A line put back into the
    /// composer from a record of an earlier send — Esc-Esc restore, ↑/↓
    /// history, Ctrl+R retry, the ssh hand-back — is the user's only if it is
    /// in `keystroke_sends` and not in `generated_sends`. Fail closed: a line
    /// from an earlier session's history is in neither. Not cleared by `/new`:
    /// the ↑/↓ history outlives it.
    keystroke_sends: HashSet<String>,
    generated_sends: HashSet<String>,
    /// The shadow runner's seams and the gates it already reviewed.
    pub(crate) shadow: shadow::ShadowState,
    pub(crate) on: OnState,
}

impl ReviewerSession {
    /// The session for the interactive TUI: enabled, with the profile's
    /// reviewer block (else the global default) and its effective mode.
    /// Returns the reason the effective mode differs from the configured one,
    /// for the caller to show once.
    ///
    /// A profile that cannot be read leaves the reviewer `off`: the session
    /// then behaves exactly as it did before the reviewer existed.
    pub fn for_tui(
        home: &Path,
        agent: &str,
        global: &mur_common::config::Config,
    ) -> (Self, Option<String>) {
        let mut s = Self {
            enabled: true,
            follows_disk: true,
            ..Self::default()
        };
        let Ok((_, profile)) = crate::cmd::agent::load_profile_at(home, agent) else {
            return (s, None);
        };
        let cfg = config::resolved(&profile.hitl, global);
        let (mode, why) = config::mode_in_force(cfg.as_ref(), home);
        s.mode = mode;
        s.config = cfg;
        (s, why)
    }

    /// Read the mode and model again. Called before every gate, so a switch to
    /// `off` (in the Hub, or by editing the profile) stops an open chat from
    /// sending anything more to the model. Settings that cannot be read are
    /// `off`: they may say so.
    pub fn refresh(&mut self, home: &Path, agent: &str) {
        if !self.follows_disk {
            return;
        }
        let cfg = crate::cmd::agent::hitl_reviewer::configured(home, agent).unwrap_or_else(|e| {
            tracing::warn!("reviewer is off, its settings cannot be read: {e:#}");
            None
        });
        let model = |c: &Option<ReviewerConfig>| c.as_ref().and_then(|c| c.model.clone());
        if model(&cfg) != model(&self.config) {
            // What this session counted was about the other model. The signed
            // trips are read again for the new one.
            self.on.tripped = false;
            self.on.failures = 0;
            self.shadow.facts = Default::default();
        }
        self.mode = config::mode_in_force(cfg.as_ref(), home).0;
        self.config = cfg;
    }

    /// Record who opened `task_id`. Only a `Keystroke` turn keeps its text.
    pub fn note_turn(&mut self, task_id: &str, text: &str, origin: TurnOrigin) {
        self.origins.insert(task_id.to_string(), origin);
        let first = self.first_typed.take();
        if origin == TurnOrigin::Keystroke {
            if self.typed.is_empty() {
                self.first_typed = Some(text.to_string());
            }
            let mut msgs: Vec<String> = first.into_iter().filter(|f| f != text).collect();
            msgs.push(text.to_string());
            self.typed.insert(task_id.to_string(), msgs);
        }
    }

    /// Something was sent into the running turn `task_id`. The conversation's
    /// first message stops being trusted too: the user may just have taken it
    /// back, and the next turn would still show it to the reviewer.
    pub fn note_steer(&mut self, task_id: &str) {
        self.steered.insert(task_id);
        self.first_typed = None;
    }

    pub(crate) fn steered(&self) -> SteeredTurns {
        self.steered.clone()
    }

    /// Agent-authored `text` was just put into the composer.
    pub fn note_agent_text(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.composer_tainted = true;
        }
    }

    /// The composer is empty: whatever the user sends next, they typed.
    pub fn composer_emptied(&mut self) {
        self.composer_tainted = false;
    }

    /// Whether agent text is currently sitting in the composer.
    pub fn composer_is_tainted(&self) -> bool {
        self.composer_tainted
    }

    /// Mark the composer as holding agent text (conservative restore).
    pub fn taint_composer(&mut self) {
        self.composer_tainted = true;
    }

    /// `text` went back into the composer from a record of an earlier send.
    pub fn note_recalled(&mut self, text: &str) {
        if self.recalled_origin(text) == TurnOrigin::Generated {
            self.composer_tainted = true;
        }
    }

    /// Who wrote `text`, a line replayed from a record of an earlier send.
    pub fn recalled_origin(&self, text: &str) -> TurnOrigin {
        let t = text.trim();
        if self.keystroke_sends.contains(t) && !self.generated_sends.contains(t) {
            TurnOrigin::Keystroke
        } else {
            TurnOrigin::Generated
        }
    }

    /// `text` was sent (or is about to open a turn) with `origin`.
    pub fn note_send(&mut self, text: &str, origin: TurnOrigin) {
        let t = text.trim();
        if t.is_empty() {
            return;
        }
        match origin {
            TurnOrigin::Keystroke => self.keystroke_sends.insert(t.to_string()),
            TurnOrigin::Generated => self.generated_sends.insert(t.to_string()),
        };
    }

    /// Who wrote the composer's text, for a send by Enter. `Keystroke` only
    /// when the composer was empty at some point after the last agent text
    /// went in: editing the agent's words, even all but one character of
    /// them, leaves them the agent's. Does not consume anything — a send that
    /// is refused keeps its text, and its origin with it.
    pub fn send_origin(&self) -> TurnOrigin {
        if self.composer_tainted {
            TurnOrigin::Generated
        } else {
            TurnOrigin::Keystroke
        }
    }

    /// The origin recorded for `task_id`, if any.
    pub fn origin(&self, task_id: &str) -> Option<TurnOrigin> {
        self.origins.get(task_id).copied()
    }

    /// The trusted user messages for a call in `task_id`: the turn's own,
    /// preceded by the conversation's first typed message when that opened the
    /// turn right before this one. `None` unless the turn is a
    /// recorded `Keystroke` turn — no origin is the same as `Generated` — and
    /// nothing was sent into it since.
    pub fn trusted_messages(&self, task_id: &str) -> Option<Vec<String>> {
        if self.origin(task_id) != Some(TurnOrigin::Keystroke) || self.steered.contains(task_id) {
            return None;
        }
        self.typed.get(task_id).cloned()
    }

    /// The same turn replayed under a new task id (`retry_send`): the text
    /// did not change, so neither does its origin.
    pub fn rekey(&mut self, old: &str, new: &str) {
        if let Some(o) = self.origins.remove(old) {
            self.origins.insert(new.to_string(), o);
        }
        if self.steered.contains(old) {
            self.steered.insert(new);
        }
        if let Some(t) = self.typed.remove(old) {
            self.typed.insert(new.to_string(), t);
        }
    }

    /// A new conversation (`/new`, `/clear`, a channel switch): nothing typed
    /// before it is trusted for a call after it. `steered` stays: a review of
    /// the old conversation may still be running.
    pub fn reset_conversation(&mut self) {
        self.origins.clear();
        self.typed.clear();
        self.first_typed = None;
        self.composer_tainted = false;
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod shadow_tests;

#[cfg(test)]
mod on_tests;
