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
mod shadow;

#[cfg(test)]
pub(crate) use client::ReviewerModel;
#[cfg(test)]
pub(crate) use shadow::ShadowSink;
pub(crate) use shadow::{should_shadow, spawn_shadow};

use std::collections::HashMap;
use std::path::Path;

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

/// Per-TUI-session reviewer state. `Default` is the safe value: not enabled,
/// mode `off`, no origins recorded.
#[derive(Debug, Default)]
pub struct ReviewerSession {
    /// Set only by the interactive TUI entry ([`ReviewerSession::for_tui`]).
    /// Plain, piped and every other caller leave it `false` (spec §5.1a).
    pub enabled: bool,
    /// The mode that actually runs, after [`config::effective_mode`].
    pub mode: ReviewerMode,
    pub config: Option<ReviewerConfig>,
    /// task_id -> who wrote that turn's opening text.
    origins: HashMap<String, TurnOrigin>,
    /// task_id -> the user's typed text, for `Keystroke` turns only.
    typed: HashMap<String, String>,
    /// The first message the user typed in this conversation.
    first_typed: Option<String>,
    /// Agent-authored text placed in the composer since the last send — a
    /// `suggest_replies` pick, the reply ghost, a proposal chip. A send that
    /// still contains any of it was not written by the user (spec §5.1).
    composer_agent_text: Vec<String>,
    /// The shadow runner's seams and the gates it already reviewed.
    pub(crate) shadow: shadow::ShadowState,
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
    ) -> (Self, Option<&'static str>) {
        let mut s = Self {
            enabled: true,
            ..Self::default()
        };
        let Ok((_, profile)) = crate::cmd::agent::load_profile_at(home, agent) else {
            return (s, None);
        };
        let cfg = config::resolved(&profile.hitl, global);
        let (mode, why) = config::effective_mode(cfg.as_ref());
        s.mode = mode;
        s.config = cfg;
        (s, why)
    }

    /// Record who opened `task_id`. Only a `Keystroke` turn keeps its text.
    pub fn note_turn(&mut self, task_id: &str, text: &str, origin: TurnOrigin) {
        self.origins.insert(task_id.to_string(), origin);
        if origin == TurnOrigin::Keystroke {
            self.typed.insert(task_id.to_string(), text.to_string());
            if self.first_typed.is_none() {
                self.first_typed = Some(text.to_string());
            }
        }
    }

    /// Agent-authored `text` was just put into the composer.
    pub fn note_agent_text(&mut self, text: &str) {
        let t = text.trim();
        if !t.is_empty() {
            self.composer_agent_text.push(t.to_string());
        }
    }

    /// Who wrote `sent`, the composer text about to open a turn the user
    /// sent by pressing Enter. `Generated` when it still carries any text the
    /// agent placed there since the last send; the user only appending to an
    /// agent's words does not make them the user's. Consumes the record.
    pub fn take_send_origin(&mut self, sent: &str) -> TurnOrigin {
        let agent = std::mem::take(&mut self.composer_agent_text);
        if agent.iter().any(|a| sent.contains(a.as_str())) {
            TurnOrigin::Generated
        } else {
            TurnOrigin::Keystroke
        }
    }

    /// The origin recorded for `task_id`, if any.
    pub fn origin(&self, task_id: &str) -> Option<TurnOrigin> {
        self.origins.get(task_id).copied()
    }

    /// The trusted user messages for a call in `task_id`: the conversation's
    /// first typed message, then the turn's own. `None` unless the turn is a
    /// recorded `Keystroke` turn — no origin is the same as `Generated`.
    pub fn trusted_messages(&self, task_id: &str) -> Option<Vec<String>> {
        if self.origin(task_id) != Some(TurnOrigin::Keystroke) {
            return None;
        }
        let own = self.typed.get(task_id)?;
        let mut out = Vec::with_capacity(2);
        if let Some(first) = &self.first_typed
            && first != own
        {
            out.push(first.clone());
        }
        out.push(own.clone());
        Some(out)
    }

    /// The same turn replayed under a new task id (`retry_send`): the text
    /// did not change, so neither does its origin.
    pub fn rekey(&mut self, old: &str, new: &str) {
        if let Some(o) = self.origins.remove(old) {
            self.origins.insert(new.to_string(), o);
        }
        if let Some(t) = self.typed.remove(old) {
            self.typed.insert(new.to_string(), t);
        }
    }

    /// A new conversation (`/new`, `/clear`, a channel switch): nothing typed
    /// before it is trusted for a call after it.
    pub fn reset_conversation(&mut self) {
        self.origins.clear();
        self.typed.clear();
        self.first_typed = None;
        self.composer_agent_text.clear();
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod shadow_tests;
