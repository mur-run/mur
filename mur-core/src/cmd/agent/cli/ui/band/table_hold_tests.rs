//! A pipe table taller than the band used to reach scrollback as raw `|`
//! text: the spill committed its complete lines while it streamed, and a line
//! in scrollback cannot be redrawn. A table is now held in the band until it
//! closes (header pinned, oldest rows shed) and committed whole, rendered.

use super::super::render;
use super::flush_finished;
use crate::cmd::agent::cli::app::{App, RenderMode};
use ratatui::backend::TestBackend;
use ratatui::{Terminal, TerminalOptions, Viewport};
use unicode_width::UnicodeWidthStr;

const ROWS: u16 = 120;

fn reply(rows: usize) -> String {
    let mut s = String::from("Intro paragraph before the table.\n\n");
    s.push_str("| # | 做法 | 好處 |\n|---|---|---|\n");
    for i in 1..=rows {
        s.push_str(&format!("| R{i:02} | 方案 {i} | 說明 {i} |\n"));
    }
    s.push_str("\nClosing summary after the table.\n");
    s
}

pub(super) fn rows_of(buf: &ratatui::buffer::Buffer) -> Vec<String> {
    let w = usize::from(buf.area.width).max(1);
    buf.content
        .chunks(w)
        .map(|row| {
            let mut l = String::new();
            let mut i = 0;
            while i < row.len() {
                let sym = row[i].symbol();
                l.push_str(sym);
                i += if UnicodeWidthStr::width(sym) >= 2 {
                    2
                } else {
                    1
                };
            }
            l.trim_end().to_string()
        })
        .collect()
}

pub(super) struct Run {
    pub(super) term: Terminal<TestBackend>,
    pub(super) app: App,
    vh: u16,
}

impl Run {
    pub(super) fn new(cols: u16, vh: u16) -> Self {
        Self::with_rows(cols, vh, ROWS)
    }

    pub(super) fn with_rows(cols: u16, vh: u16, rows: u16) -> Self {
        // Render-only: nothing here reads the channel back (#2767).
        let mut app = App::test_fixture_unpersisted();
        app.render_mode = RenderMode::Inline;
        app.width = cols;
        let term = Terminal::with_options(
            TestBackend::new(cols, rows),
            TerminalOptions {
                viewport: Viewport::Inline(vh),
            },
        )
        .unwrap();
        app.begin_user_turn("compare");
        Run { term, app, vh }
    }

    pub(super) fn tick(&mut self) {
        flush_finished(&mut self.term, &mut self.app, self.vh).unwrap();
        self.term.draw(|f| render(f, &mut self.app)).unwrap();
    }

    pub(super) fn stream(&mut self, text: &str, chunk: usize) {
        let chars: Vec<char> = text.chars().collect();
        for c in chars.chunks(chunk) {
            self.app.append_delta(&c.iter().collect::<String>(), false);
            self.tick();
        }
    }

    pub(super) fn scrollback(&self) -> Vec<String> {
        rows_of(self.term.backend().scrollback())
    }

    pub(super) fn screen(&self) -> Vec<String> {
        rows_of(self.term.backend().buffer())
    }
}

#[test]
fn a_tall_table_reaches_scrollback_drawn_not_raw() {
    for (cols, vh, chunk) in [(80u16, 16u16, 5usize), (60, 12, 3), (100, 20, 40)] {
        let text = reply(25);
        let mut r = Run::new(cols, vh);
        r.stream(&text, chunk);
        r.app.finish_agent_turn(text.clone(), None);
        r.app.push_system("next note");
        for _ in 0..3 {
            r.tick();
        }
        let all = [r.scrollback(), r.screen()].concat().join("\n");
        assert!(
            !all.contains("|---|") && !all.contains("| R01"),
            "cols={cols} vh={vh} chunk={chunk}: raw table text leaked:\n{all}"
        );
        for m in ["Intro", "R01", "R13", "R25", "Closing"] {
            assert!(all.contains(m), "cols={cols} vh={vh}: missing {m}\n{all}");
        }
        assert!(all.contains('╭') && all.contains('╰'), "framed table");
    }
}

#[test]
fn prose_before_an_open_table_still_spills() {
    // A screen short enough that `insert_before` really scrolls.
    let mut r = Run::with_rows(80, 14, 40);
    let mut text = String::new();
    for i in 0..12 {
        text.push_str(&format!("Para P{i:02} line.\n\n"));
    }
    text.push_str("| k | v |\n|---|---|\n");
    for i in 0..15 {
        text.push_str(&format!("| T{i:02} | {i} |\n"));
    }
    let chars: Vec<char> = text.chars().collect();
    for c in chars.chunks(7) {
        r.app.append_delta(&c.iter().collect::<String>(), false);
        r.tick();
        let screen = r.screen().join("\n");
        assert!(!screen.contains("more · PgUp"), "rows hidden:\n{screen}");
    }
    let live = [r.scrollback(), r.screen()].concat().join("\n");
    assert!(live.contains("P00"), "reply head kept:\n{live}");
    assert!(live.contains("earlier rows"), "header pinned:\n{live}");
    r.app.finish_agent_turn(text.clone(), None);
    r.app.push_system("done");
    for _ in 0..3 {
        r.tick();
    }
    let all = [r.scrollback(), r.screen()].concat().join("\n");
    assert_eq!(all.matches("T00").count(), 1, "table drawn once:\n{all}");
    assert!(!all.contains("| T"), "never committed raw:\n{all}");
}

#[test]
fn an_open_table_taller_than_the_band_pins_its_header() {
    let mut r = Run::new(80, 14);
    let mut text = String::from("| Column | Value |\n|---|---|\n");
    for i in 0..30 {
        text.push_str(&format!("| T{i:02} | {i} |\n"));
    }
    r.stream(&text, 9);
    let screen = r.screen().join("\n");
    assert!(screen.contains("Column"), "header pinned:\n{screen}");
    assert!(screen.contains("T29"), "newest row shown:\n{screen}");
    assert!(screen.contains("earlier rows"), "elision marker:\n{screen}");
    assert!(!screen.contains("more · PgUp"), "nothing hidden:\n{screen}");
}

#[test]
fn a_cancelled_table_settles_drawn() {
    let mut r = Run::new(80, 14);
    let mut text = String::from("| Column | Value |\n|---|---|\n");
    for i in 0..30 {
        text.push_str(&format!("| T{i:02} | {i} |\n"));
    }
    r.stream(&text, 9);
    r.app.finish_partial();
    r.app.push_system("cancelled");
    for _ in 0..3 {
        r.tick();
    }
    let all = [r.scrollback(), r.screen()].concat().join("\n");
    assert!(!all.contains("|---|"), "no raw table:\n{all}");
    assert!(all.contains("T00") && all.contains("T29"), "{all}");
}
