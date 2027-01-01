//! What the approval panel adds for a call about a terminal, and how it keeps
//! that on screen. The call can be folded; these rows cannot, because a person
//! who does not see them does not know what the answer allows.

use mur_common::hitl::forget;
use mur_common::hitl::intent::command;
use mur_common::hitl::shown;
use mur_common::pty_session::card::{Card, start_warning};
use mur_common::pty_session::terminals::Terminals;
use ratatui::text::Line;

use super::super::hitl::{HitlChoice, hitl_choices};
use super::{BODY_MIN_ROWS, fold, hanging_wrap};
use crate::cmd::agent::cli::dest::{Grant, grant_for};
use crate::cmd::agent::cli::stream::HitlRequest;
use crate::cmd::agent::cli::theme::Theme;
use crate::cmd::fleet::review::murmur::bridge::HitlOrigin;

/// Shown in place of the session answer while its limits are not on screen.
pub(crate) const SCOPE_HIDDEN: &str =
    "(window too small to show what this would allow; make it taller)";
/// [`SCOPE_HIDDEN`] in the one-row option list.
pub(super) const SCOPE_HIDDEN_WORD: &str = "(needs a taller window)";
/// The no-body hint for a call that carries a warning.
pub(super) const WARNING_HINT: &str = "⚠ Ctrl+O shows a warning about this call: read it first";

/// Leads the row with [`Notes::forget`]. It says only what the command does: a
/// safety rule or a failed check can still block the call without a question.
const FORGET_LEAD: &str = "to remove your earlier no: ";

/// The notes as text, for the panel and for the Ctrl+O view.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Notes {
    /// The decoded input. The call below repeats it in raw form, so it may fold.
    pub(crate) typed: Option<String>,
    pub(crate) opened_with: Option<String>,
    pub(crate) warning: Option<&'static str>,
    /// `2 = …`: everything the session answer covers.
    pub(crate) scope: Option<String>,
    /// The command that removes the earlier no, out of the reason for this one.
    /// The reason has it already, so it is drawn only when that is folded.
    pub(super) forget: Option<String>,
}

impl Notes {
    pub(crate) fn of(req: &HitlRequest, terminals: &Terminals, origin: HitlOrigin) -> Self {
        let card = Card::of(&req.tool_name, &req.tool_input, terminals);
        let warning = match &card {
            Some(card) => card.warning,
            None => command(&req.tool_name, Some(&req.tool_input)).and_then(start_warning),
        };
        let (typed, opened_with) = card.map(|c| (c.typed, c.opened_with)).unzip();
        Self {
            typed,
            opened_with,
            warning,
            scope: scope_text(req, origin),
            forget: req.call["prompt"]
                .as_str()
                .and_then(forget::command_in)
                .map(str::to_owned),
        }
    }

    /// Every note the call itself does not have, one per line, in the order the
    /// panel shows them.
    pub(crate) fn lines(&self) -> impl Iterator<Item = &str> {
        [
            self.typed.as_deref(),
            self.opened_with.as_deref(),
            self.warning,
            self.scope.as_deref(),
        ]
        .into_iter()
        .flatten()
    }
}

fn scope_text(req: &HitlRequest, origin: HitlOrigin) -> Option<String> {
    let row = hitl_choices(origin)
        .iter()
        .position(|c| *c == HitlChoice::Tool)?;
    match grant_for(&req.tool_name, Some(&req.tool_input), req.tier()) {
        Grant::PtySession(scope) => Some(format!("{} = {}", row + 1, scope.label())),
        _ => None,
    }
}

/// Does the session answer for `req` cover a terminal? Such an answer counts
/// only while its limits are on screen.
pub(crate) fn needs_scope(req: &HitlRequest, origin: HitlOrigin) -> bool {
    scope_text(req, origin).is_some()
}

/// Which call the panel showed the scope of: the id, and the hash of the call,
/// since a runtime that leaves the id out would make every gate look the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeShown(String, String);

impl ScopeShown {
    pub(crate) fn of(req: &HitlRequest) -> Self {
        Self(req.hitl_id.clone(), req.shown())
    }
}

/// The panel's body: rows that must be whole, and the call, which may fold.
pub(super) struct Body {
    pub(super) call: Vec<Line<'static>>,
    /// Where the input goes, and any warning.
    pub(super) pinned: Vec<Line<'static>>,
    pub(super) scope: Vec<Line<'static>>,
    /// Drawn only when the call, which has the same command, is folded.
    forget: Vec<Line<'static>>,
}

/// The rows to draw, and whether they include the scope.
pub(super) struct Drawn {
    pub(super) rows: Vec<Line<'static>>,
    pub(super) scope: bool,
}

impl Body {
    pub(super) fn new(
        notes: &Notes,
        mut call: Vec<Line<'static>>,
        theme: &'static Theme,
        cols: usize,
    ) -> Self {
        let row = |s: &str, style| hanging_wrap(&shown::escape(s), cols, style);
        if let Some(typed) = &notes.typed {
            call.splice(0..0, row(typed, theme.text));
        }
        let mut pinned = Vec::new();
        if let Some(opened) = &notes.opened_with {
            pinned.extend(row(opened, theme.muted));
        }
        if let Some(warning) = notes.warning {
            pinned.extend(row(warning, theme.warn));
        }
        let scope = notes.scope.as_deref();
        let forget = notes.forget.as_deref();
        Self {
            call,
            pinned,
            scope: scope.map(|s| row(s, theme.muted)).unwrap_or_default(),
            forget: forget
                .map(|c| row(&format!("{FORGET_LEAD}{c}"), theme.text))
                .unwrap_or_default(),
        }
    }

    pub(super) fn rows(&self) -> usize {
        self.call.len() + self.pinned.len() + self.scope.len()
    }

    /// Fewest rows that show every note whole and still some of the call.
    /// 0 when there are no notes: then the panel's usual limits apply.
    pub(super) fn wants(&self) -> usize {
        let notes = self.pinned.len() + self.scope.len() + self.forget.len();
        if notes == 0 {
            0
        } else {
            notes + self.call_min()
        }
    }

    fn call_min(&self) -> usize {
        self.call.len().min(usize::from(BODY_MIN_ROWS))
    }

    /// Fit into `room` rows by folding the call only. The scope is placed
    /// first and the forget command gets what is left, so where only one of
    /// them fits it is the scope. A scope too long for the room leaves its rows
    /// to the forget command. `None` when the other notes do not fit either.
    pub(super) fn draw(mut self, room: usize, theme: &'static Theme) -> Option<Drawn> {
        let min = self.pinned.len() + self.call_min();
        if min > room {
            return None;
        }
        let scope = !self.scope.is_empty() && min + self.scope.len() <= room;
        if scope {
            self.pinned.append(&mut self.scope);
        }
        let folded = self.call.len() + self.pinned.len() > room;
        if folded && self.pinned.len() + self.forget.len() + self.call_min() <= room {
            self.pinned.splice(0..0, self.forget);
        }
        let mut rows = fold(self.call, room - self.pinned.len(), theme);
        rows.append(&mut self.pinned);
        Some(Drawn { rows, scope })
    }
}

#[cfg(test)]
#[path = "approval_terminal_tests.rs"]
mod tests;
