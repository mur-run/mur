//! The terminal a session's program believes it is attached to.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Most recent output kept for `capture --raw`.
pub const RAW_CAP: usize = 1024 * 1024;

pub struct Screen {
    size: (u16, u16),
    parser: vt100::Parser,
    queries: vte::Parser,
    raw: VecDeque<u8>,
    truncated: bool,
}

/// A question some programs block on. A TUI asks where the cursor is before
/// it draws, and gives up or hangs without an answer.
#[derive(Clone, Copy)]
enum Query {
    Status,
    Cursor,
    Attributes,
}

#[derive(Default)]
struct Asked(Option<Query>);

impl vte::Perform for Asked {
    fn csi_dispatch(&mut self, params: &vte::Params, inter: &[u8], ignore: bool, c: char) {
        let first = params.iter().next().and_then(|p| p.first()).copied();
        self.0 = match (inter, c, first.unwrap_or(0)) {
            _ if ignore => None,
            ([], 'n', 5) => Some(Query::Status),
            ([], 'n', 6) => Some(Query::Cursor),
            ([], 'c', 0) => Some(Query::Attributes),
            _ => None,
        };
    }
}

impl Screen {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self {
            size: (rows, cols),
            parser: vt100::Parser::new(rows, cols, 0),
            queries: vte::Parser::new(),
            raw: VecDeque::new(),
            truncated: false,
        }
    }

    /// Take in program output. Returns what the terminal types back.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.raw.extend(bytes);
        let over = self.raw.len().saturating_sub(RAW_CAP);
        if over > 0 {
            self.raw.drain(..over);
            self.truncated = true;
        }
        let mut answers = Vec::new();
        let mut drawn = 0;
        for (i, b) in bytes.iter().enumerate() {
            let mut asked = Asked::default();
            self.queries.advance(&mut asked, *b);
            let Some(query) = asked.0 else { continue };
            // The cursor as of the question, not the end of the chunk.
            self.draw(&bytes[drawn..=i]);
            drawn = i + 1;
            match query {
                Query::Status => answers.extend(b"\x1b[0n"),
                Query::Cursor => {
                    let (row, col) = self.parser.screen().cursor_position();
                    answers.extend(format!("\x1b[{};{}R", row + 1, col + 1).into_bytes());
                }
                // "VT100 with advanced video", the plainest honest answer.
                Query::Attributes => answers.extend(b"\x1b[?1;2c"),
            }
        }
        self.draw(&bytes[drawn..]);
        answers
    }

    /// The bytes are whatever the program printed. If they trip a bug in the
    /// emulator, start from a blank screen rather than stop reading, which
    /// would block the program for good.
    fn draw(&mut self, bytes: &[u8]) {
        let parser = &mut self.parser;
        if catch_unwind(AssertUnwindSafe(|| parser.process(bytes))).is_err() {
            self.parser = vt100::Parser::new(self.size.0, self.size.1, 0);
        }
    }

    pub fn text(&self) -> String {
        self.parser.screen().contents()
    }

    pub fn application_cursor(&self) -> bool {
        self.parser.screen().application_cursor()
    }

    /// Recent output, and whether older output was dropped.
    pub fn raw(&mut self) -> (&[u8], bool) {
        (self.raw.make_contiguous(), self.truncated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_redraw_replaces_what_was_there() {
        let mut s = Screen::new(5, 20);
        s.feed(b"loading\x1b[2J\x1b[Hready");
        assert_eq!(s.text(), "ready");
        assert_eq!(s.raw().0, b"loading\x1b[2J\x1b[Hready");
    }

    #[test]
    fn queries_are_answered_as_of_when_they_were_asked() {
        let mut s = Screen::new(5, 20);
        assert_eq!(
            s.feed(b"ab\x1b[6ncd\x1b[5n\x1b[c"),
            b"\x1b[1;3R\x1b[0n\x1b[?1;2c"
        );
        // Split across reads, and a private-mode lookalike is not a query.
        assert_eq!(s.feed(b"\x1b["), b"");
        assert_eq!(s.feed(b"6n\x1b[?6n"), b"\x1b[1;5R");
    }

    #[test]
    fn raw_output_is_bounded_and_says_so() {
        let mut s = Screen::new(5, 20);
        s.feed(&vec![b'a'; RAW_CAP]);
        assert!(!s.raw().1);
        s.feed(b"b");
        let (bytes, truncated) = s.raw();
        assert!(truncated && bytes.len() == RAW_CAP && bytes.ends_with(b"ab"));
    }
}
