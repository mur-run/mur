//! Which names surely hold a value from this line when a command runs.
//!
//! `$x rm -rf y; x=echo` runs `rm`: bash reads `x` before the line binds it.
//! So a value may stand for `$x` only behind a binding that surely ran, in
//! this shell: not one in a pipe, across a `||`, or in a block that may have
//! been skipped.

use std::collections::HashSet;

use super::{Block, SepKind};

#[derive(Clone, Default)]
struct Bound {
    /// Bound for the next command of this `&&` / `||` list.
    now: HashSet<String>,
    /// Bound when the list is over, whichever of its commands ran.
    after: HashSet<String>,
}

#[derive(Default)]
pub(super) struct Sure {
    names: Bound,
    /// The open blocks, each with what was bound where it began.
    outer: Vec<(Block, Bound)>,
}

impl Sure {
    /// The names bound for the next command.
    pub(super) fn now(&self) -> &HashSet<String> {
        &self.names.now
    }

    pub(super) fn open(&mut self, block: Block) {
        self.outer.push((block, self.names.clone()));
        // The block's own lists start from all that is bound here.
        self.names.after = self.names.now.clone();
    }

    /// `else` / `elif`: the branch above did not run.
    pub(super) fn other_branch(&mut self) {
        self.names.now = self
            .outer
            .last()
            .map_or_else(HashSet::new, |(_, names)| names.now.clone());
        self.names.after = self.names.now.clone();
    }

    /// What the block bound no longer counts: it may not have run. False
    /// when the innermost open block is of another kind; then nothing on the
    /// line counts as bound.
    pub(super) fn close(&mut self, block: Block) -> bool {
        match self.outer.pop() {
            Some((opened, names)) if opened == block => {
                self.names = names;
                true
            }
            _ => {
                *self = Self::default();
                false
            }
        }
    }

    /// A binding between the separators `before` and `then`. Bash rewrites
    /// `_` after every command, so that name never counts.
    pub(super) fn bind(&mut self, name: &str, before: SepKind, then: SepKind) {
        // Of the arms of a `case`, one runs.
        let in_case = self.outer.iter().any(|(b, _)| *b == Block::Case);
        if name == "_" || in_case || before >= SepKind::Or || then == SepKind::Pipe {
            return;
        }
        self.names.now.insert(name.to_string());
        if before == SepKind::Semi {
            self.names.after.insert(name.to_string());
        }
    }

    /// A `for` header binds its name for the whole body.
    pub(super) fn bind_loop(&mut self, name: &str) {
        self.bind(name, SepKind::Semi, SepKind::Semi);
    }

    /// The command that ended with `then` is over.
    pub(super) fn end(&mut self, then: SepKind) {
        if matches!(then, SepKind::Semi | SepKind::Or) {
            self.names.now = self.names.after.clone();
        }
    }
}
