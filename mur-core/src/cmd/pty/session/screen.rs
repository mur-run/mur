//! The terminal a session's program believes it is attached to.

use super::prompt::{self, HostKeyWatch, Question};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Most recent output kept for `capture --raw`.
pub const RAW_CAP: usize = 1024 * 1024;
/// Rows above the cursor that can be the start of its line.
const WRAPPED_ROWS: u16 = 4;

pub struct Screen {
    size: (u16, u16),
    parser: vt100::Parser,
    queries: vte::Parser,
    raw: VecDeque<u8>,
    truncated: bool,
    host_key: HostKeyWatch,
}

/// A question some programs block on. A TUI asks where the cursor is before
/// it draws, and gives up or hangs without an answer.
#[derive(Clone, Copy)]
enum Query {
    Status,
    Cursor,
    Attributes,
}

struct Seen<'a> {
    query: Option<Query>,
    host_key: &'a mut HostKeyWatch,
}

impl vte::Perform for Seen<'_> {
    fn print(&mut self, c: char) {
        self.host_key.print(c);
    }

    fn csi_dispatch(&mut self, params: &vte::Params, inter: &[u8], ignore: bool, c: char) {
        let first = params.iter().next().and_then(|p| p.first()).copied();
        self.query = match (inter, c, first.unwrap_or(0)) {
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
            host_key: HostKeyWatch::default(),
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
            let mut seen = Seen {
                query: None,
                host_key: &mut self.host_key,
            };
            self.queries.advance(&mut seen, *b);
            let Some(query) = seen.query else { continue };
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

    /// The question on the terminal that only the user may answer, if any.
    pub fn question(&self) -> Option<Question> {
        if self.host_key.seen() {
            return Some(Question::HostKey);
        }
        let (before, after) = self.cursor_line();
        prompt::on_line(&before, &after)
    }

    /// The program was interrupted, so a question seen earlier is over.
    pub fn interrupted(&mut self) {
        self.host_key.clear();
    }

    /// The cursor's line, split at the cursor. Goes by filled rows, not by
    /// wrap markers: a remote `tmux` draws a wrapped line as separate ones.
    fn cursor_line(&self) -> (String, String) {
        let screen = self.parser.screen();
        let (row, col) = screen.cursor_position();
        let cols = self.size.1;
        let filled = |r: u16| {
            screen
                .cell(r, cols - 1)
                .is_some_and(|c| c.has_contents() || c.is_wide_continuation())
        };
        let mut first = row;
        while first > 0 && row - first < WRAPPED_ROWS && filled(first - 1) {
            first -= 1;
        }
        let text = |r: u16, from: u16, to: u16| -> String {
            (from..to)
                .filter_map(|c| screen.cell(r, c))
                .filter(|c| !c.is_wide_continuation())
                .map(|c| match c.has_contents() {
                    true => c.contents(),
                    false => " ".to_owned(),
                })
                .collect()
        };
        let mut before: String = (first..row).map(|r| text(r, 0, cols)).collect();
        before.push_str(&text(row, 0, col.min(cols)));
        (before, text(row, col, cols))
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

    const HOST: &str = "Are you sure you want to continue connecting (yes/no/[fingerprint])? ";

    fn asks(cols: u16, output: &str) -> Option<Question> {
        let mut s = Screen::new(10, cols);
        s.feed(output.as_bytes());
        s.question()
    }

    #[test]
    fn a_question_is_found_however_the_line_wraps() {
        for cols in 40..100 {
            assert_eq!(asks(cols, HOST), Some(Question::HostKey), "{cols}");
            let secret = "Enter passphrase for key '/home/deploy/.ssh/id_ed25519': ";
            assert_eq!(asks(cols, secret), Some(Question::Secret), "{cols}");
        }
        assert_eq!(asks(80, "請輸入密碼："), Some(Question::Secret));
    }

    /// As `tmux` draws it: each row placed on its own, never wrapped.
    #[test]
    fn a_question_redrawn_row_by_row_is_found_on_the_cursors_line() {
        let mut s = Screen::new(10, 40);
        for (i, row) in HOST.as_bytes().chunks(40).enumerate() {
            s.feed(format!("\x1b[{};1H", i + 1).as_bytes());
            s.feed(row);
        }
        s.interrupted();
        assert_eq!(s.question(), Some(Question::HostKey));
    }

    #[test]
    fn a_host_key_question_outlives_later_output_until_interrupted() {
        let mut s = Screen::new(10, 80);
        // An escape sequence inside it, split between two reads.
        s.feed(b"Are you sure you want to continue\x1b[");
        s.feed(b"1m connecting (yes/no)? ");
        s.feed("\r\nbackground job done\r\n".repeat(100).as_bytes());
        assert_eq!(s.question(), Some(Question::HostKey));
        s.interrupted();
        assert_eq!(s.question(), None);
    }

    #[test]
    fn a_secret_question_ends_when_the_cursor_leaves_its_line() {
        assert_eq!(asks(80, "Password: \r\n$ "), None);
        // `less` and `vim` with a `:` line below a text about passwords.
        assert_eq!(asks(80, "the password\x1b[10;1H:"), None);
        // A full row above belongs to the line, a shorter one does not.
        assert_eq!(
            asks(40, &format!("password{}ok?", "x".repeat(32))),
            Some(Question::Secret)
        );
        assert_eq!(
            asks(40, &format!("password{}\r\nok?", "x".repeat(31))),
            None
        );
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
