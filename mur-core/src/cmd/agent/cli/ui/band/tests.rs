#[cfg(test)]
mod block_boundary_tests {
    use super::super::next_block_end;

    #[test]
    fn commits_one_complete_paragraph_at_a_time() {
        let s = "first para\n\nsecond para\n\nthird";
        let n = next_block_end(s);
        assert_eq!(&s[..n], "first para\n\n");
        // The next call, on the remainder, takes exactly the next block.
        let rest = &s[n..];
        let m = next_block_end(rest);
        assert_eq!(&rest[..m], "second para\n\n");
        // A trailing block with no blank line after it is never committable —
        // it may still grow.
        assert_eq!(next_block_end(&rest[m..]), 0);
    }

    #[test]
    fn a_blank_line_inside_a_fence_is_not_a_boundary() {
        // Committing here would strand an unterminated ``` in scrollback and
        // re-render the fence body once it closes.
        let s = "```rust\nlet a = 1;\n\nlet b = 2;\n```\n\ntail";
        let n = next_block_end(s);
        assert_eq!(&s[..n], "```rust\nlet a = 1;\n\nlet b = 2;\n```\n\n");
        assert_eq!(next_block_end("```\nunclosed\n\nstill inside\n"), 0);
    }

    #[test]
    fn nothing_to_commit_yet() {
        assert_eq!(next_block_end(""), 0);
        assert_eq!(next_block_end("one line, still streaming"), 0);
    }
}

#[cfg(test)]
mod wide_char_tests {
    use super::super::blank_wide_char_continuations;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::{Paragraph, Widget, Wrap};

    #[test]
    fn cjk_continuation_cells_are_blanked() {
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        Paragraph::new("有既有workflow")
            .wrap(Wrap { trim: false })
            .render(area, &mut buf);
        // ratatui fills wide-char continuation cells with a space.
        assert_eq!(buf[(1, 0)].symbol(), " ");
        blank_wide_char_continuations(&mut buf);
        // After the fix: each CJK glyph is followed by an empty (skipped) cell,
        // so the backend prints "有既有" with no interleaved spaces.
        assert_eq!(buf[(0, 0)].symbol(), "有");
        assert_eq!(buf[(1, 0)].symbol(), "");
        assert_eq!(buf[(2, 0)].symbol(), "既");
        assert_eq!(buf[(3, 0)].symbol(), "");
        assert_eq!(buf[(4, 0)].symbol(), "有");
        assert_eq!(buf[(5, 0)].symbol(), "");
        // ASCII run is untouched.
        assert_eq!(buf[(6, 0)].symbol(), "w");
        assert_eq!(buf[(7, 0)].symbol(), "o");
    }
}

#[cfg(test)]
mod scroll_marker_tests {
    use super::super::scroll_marker;

    #[test]
    fn silence_when_everything_fits() {
        assert_eq!(scroll_marker(0, 0), None);
    }

    #[test]
    fn following_the_tail_points_up() {
        assert_eq!(scroll_marker(25, 0).as_deref(), Some(" ↑ 25 more · PgUp "));
    }

    #[test]
    fn scrolled_back_points_the_way_home() {
        assert_eq!(
            scroll_marker(25, 10).as_deref(),
            Some(" ↑ 15 · PgDn to follow ")
        );
    }
}

#[cfg(test)]
mod transcript_chrome_tests {
    use super::super::render_transcript;
    use crate::cmd::agent::cli::app::App;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn painted() -> String {
        let mut app = App::test_fixture_unpersisted();
        let mut term = Terminal::new(TestBackend::new(60, 10)).unwrap();
        term.draw(|f| {
            let area = f.area();
            render_transcript(f, &mut app, area);
        })
        .unwrap();
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<Vec<_>>()
            .chunks(60)
            .map(|row| row.concat())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The agent name is already in the status-bar badge. A full-width rule
    /// spent restating it is the clearest kind of cell that has not earned its
    /// place.
    #[test]
    fn the_transcript_border_carries_no_title() {
        let out = painted();
        assert!(!out.contains("chat ·"), "title is back:\n{out}");
    }

    /// No rule at all. The composer's own titled top border marks the seam
    /// beneath this block, and the top rule only ever hosted the scroll
    /// marker — one line too many on a screen already ruled between speakers.
    #[test]
    fn no_edge_is_drawn() {
        let out = painted();
        let ruled: Vec<usize> = out
            .lines()
            .enumerate()
            .filter(|(_, l)| l.chars().filter(|c| *c == '─').count() > 10)
            .map(|(i, _)| i)
            .collect();
        assert!(
            ruled.is_empty(),
            "expected no rule, got rows {ruled:?}\n{out}"
        );
    }
}

/// The live band grows upward: what no longer fits is pushed into scrollback
/// (directly above the band, still on screen), never hidden behind a marker.
#[cfg(test)]
mod band_growth_tests {
    use super::super::super::render;
    use super::super::{flush_finished, render_transcript};
    use crate::cmd::agent::cli::app::{App, ChatMsg, RenderMode, Role};
    use crate::cmd::agent::cli::complete::{Candidate, CompletionState};
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::{Terminal, TerminalOptions, Viewport};

    fn option(display: &str) -> Candidate {
        Candidate {
            display: display.into(),
            insert: display.into(),
            desc: String::new(),
            has_children: false,
        }
    }

    /// A finished exchange with three suggested replies pending — the shape
    /// from the report: the reply the operator must read to choose.
    fn app_with_open_chooser() -> App {
        let mut app = App::test_fixture_unpersisted();
        app.render_mode = RenderMode::Inline;
        let long = (1..=8)
            .map(|i| format!("earlier line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.messages.push(ChatMsg::for_test(Role::Agent, &long));
        app.messages
            .push(ChatMsg::for_test(Role::User, "先建 Messaging API channel"));
        app.messages.push(ChatMsg::for_test(
            Role::Agent,
            "Messaging API 建好以後跟我說",
        ));
        app.completion = Some(CompletionState {
            items: vec![option("建好了"), option("卡住了"), option("接著建")],
            selected: 0,
            spaced: true,
            current: None,
        });
        app
    }

    /// The chooser takes rows from the band; before, the band answered by
    /// hiding rows above ("↑ 7 more · PgUp") — the reply behind the chooser
    /// read as lost. Now the overflow is flushed up into scrollback, where it
    /// stays readable while the operator picks.
    #[test]
    fn an_open_chooser_pushes_the_reply_up_instead_of_hiding_it() {
        let mut app = app_with_open_chooser();
        let mut term = Terminal::with_options(
            TestBackend::new(100, 60),
            TerminalOptions {
                viewport: Viewport::Inline(20),
            },
        )
        .unwrap();
        flush_finished(&mut term, &mut app, 20).unwrap();
        term.draw(|f| render(f, &mut app)).unwrap();
        let d = term.backend().to_string();
        assert!(!d.contains("PgUp"), "rows hidden behind the chooser:\n{d}");
        assert!(
            d.contains("earlier line 1"),
            "flushed reply not on screen:\n{d}"
        );
        assert!(
            d.contains("建好以後跟我說"),
            "latest reply not on screen:\n{d}"
        );
    }

    /// Many short earlier turns plus a long last reply on a short screen: the
    /// old flush walked messages oldest-first with no floor, so once every
    /// earlier turn was flushed it kept eating into the LAST settled reply —
    /// the one the chooser is asking the operator to act on — pushing its
    /// tail into native scrollback with no on-screen trace and no "PgUp"
    /// marker either (the band's own marker only tracks its own hidden rows,
    /// not what left via `insert_before`). `flush_finished` now stops one
    /// message short of the last settled reply whenever an earlier message
    /// remains to sacrifice instead, so that reply is never the one that
    /// disappears.
    #[test]
    fn flush_never_sacrifices_the_last_settled_reply_when_an_older_one_can_go_instead() {
        let mut app = App::test_fixture_unpersisted();
        app.render_mode = RenderMode::Inline;
        for i in 1..=6 {
            app.messages
                .push(ChatMsg::for_test(Role::User, &format!("q{i}")));
            app.messages.push(ChatMsg::for_test(
                Role::Agent,
                &format!("earlier answer {i}"),
            ));
        }
        let long_last = (1..=15)
            .map(|i| format!("final reply line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.messages
            .push(ChatMsg::for_test(Role::User, "one more thing"));
        app.messages
            .push(ChatMsg::for_test(Role::Agent, &long_last));

        let mut term = Terminal::with_options(
            TestBackend::new(100, 60),
            TerminalOptions {
                viewport: Viewport::Inline(10),
            },
        )
        .unwrap();
        flush_finished(&mut term, &mut app, 10).unwrap();
        term.draw(|f| render(f, &mut app)).unwrap();
        let d = term.backend().to_string();
        assert!(
            d.contains("final reply line 1") || d.contains("final reply line 15"),
            "the last settled reply was pushed off-screen instead of an earlier one:\n{d}"
        );
    }

    /// The exception the comment on `protect_last` calls out: when the last
    /// settled reply is the *only* settled message left (`start == settled -
    /// 1`), there is nothing older to sacrifice instead, so it must be the
    /// one that flushes rather than sit frozen in the band, truncated behind
    /// a chooser it can never grow past. The old `settled > start` guard
    /// misread this exact case as "protect it" and refused to flush at all,
    /// which is what made a single long reply vanish behind the chooser
    /// instead of scrolling into view above it.
    #[test]
    fn the_sole_remaining_settled_reply_flushes_when_nothing_else_can_go() {
        let mut app = App::test_fixture_unpersisted();
        app.render_mode = RenderMode::Inline;
        let long_last = (1..=15)
            .map(|i| format!("only reply line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.messages
            .push(ChatMsg::for_test(Role::User, "one thing"));
        app.messages
            .push(ChatMsg::for_test(Role::Agent, &long_last));
        // Simulate the real trigger: the question already left for
        // scrollback in an earlier flush, so the only settled message left
        // unflushed is the reply itself (`start == settled - 1`).
        app.flushed_upto = 1;
        app.completion = Some(CompletionState {
            items: vec![option("ok"), option("not yet")],
            selected: 0,
            spaced: true,
            current: None,
        });

        let mut term = Terminal::with_options(
            TestBackend::new(100, 20),
            TerminalOptions {
                viewport: Viewport::Inline(10),
            },
        )
        .unwrap();
        flush_finished(&mut term, &mut app, 10).unwrap();
        term.draw(|f| render(f, &mut app)).unwrap();
        let d = term.backend().to_string();
        assert!(
            d.contains("only reply line 1"),
            "the sole settled reply never flushed into scrollback:\n{d}"
        );
        assert!(
            !d.contains("PgUp"),
            "reply hidden behind the chooser instead of flushed:\n{d}"
        );
    }

    /// The band's top rule was one more line on a screen full of them. It
    /// only ever carried the scroll marker, which now paints on the first
    /// row by itself when — and only when — rows are hidden.
    #[test]
    fn no_rule_above_the_band_and_the_marker_still_shows_when_needed() {
        let mut app = App::test_fixture_unpersisted();
        app.messages.push(ChatMsg::for_test(Role::User, "hi"));
        app.messages.push(ChatMsg::for_test(Role::Agent, "hello"));
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| render_transcript(f, &mut app, Rect::new(0, 0, 100, 30)))
            .unwrap();
        let d = term.backend().to_string();
        assert!(!d.contains('─'), "a rule above the band:\n{d}");
        assert!(!d.contains("PgUp"), "marker with nothing hidden:\n{d}");

        // Control: squeeze the same transcript so rows really are hidden.
        app.flushed_upto = 0;
        let mut term = Terminal::new(TestBackend::new(100, 3)).unwrap();
        term.draw(|f| render_transcript(f, &mut app, Rect::new(0, 0, 100, 3)))
            .unwrap();
        let d = term.backend().to_string();
        assert!(d.contains("more · PgUp"), "hidden rows unmarked:\n{d}");
    }
}

/// Spec decisions 4 and 5: no rule between turns, one rule above the
/// composer.
#[cfg(test)]
mod layout_guard_tests {
    use super::super::super::super::app::{App, ChatMsg, Role};
    use super::super::super::super::theme::{ANSI, CLAY, LIGHT, MUR};
    use super::super::super::render;
    use super::super::render_transcript;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::{Terminal, TerminalOptions, Viewport};

    /// The role label already says the speaker changed; a rule under it was
    /// one more line on a screen full of them. No skin draws one.
    #[test]
    fn no_rule_between_turns_under_any_skin() {
        for (name, theme) in [
            ("ansi", &ANSI),
            ("light", &LIGHT),
            ("mur", &MUR),
            ("clay", &CLAY),
        ] {
            let mut app = App::test_fixture_unpersisted();
            app.theme = theme;
            app.messages.push(ChatMsg::for_test(Role::User, "hi"));
            app.messages.push(ChatMsg::for_test(Role::Agent, "hello"));
            let mut term = Terminal::new(TestBackend::new(80, 30)).unwrap();
            term.draw(|f| render_transcript(f, &mut app, Rect::new(0, 0, 80, 30)))
                .unwrap();
            let d = term.backend().to_string();
            let ruled = d
                .lines()
                .filter(|l| l.chars().filter(|c| *c == '─').count() > 10)
                .count();
            assert_eq!(ruled, 0, "{name} drew a rule between turns:\n{d}");
        }
    }

    /// One rule above the input row, and the status bar directly under it —
    /// the composer's bottom border marked the same seam the status bar does.
    #[test]
    fn composer_has_one_rule_and_the_status_bar_sits_under_the_input() {
        let mut app = App::test_fixture_unpersisted();
        app.messages.push(ChatMsg::for_test(Role::User, "hi"));
        let mut term = Terminal::with_options(
            TestBackend::new(80, 20),
            TerminalOptions {
                viewport: Viewport::Inline(20),
            },
        )
        .unwrap();
        term.draw(|f| render(f, &mut app)).unwrap();
        let d = term.backend().to_string();
        let rows: Vec<&str> = d.lines().map(|l| l.trim_matches('"')).collect();
        let status = rows[rows.len() - 1];
        let pad_below = rows[rows.len() - 2];
        let input = rows[rows.len() - 3];
        let rule = rows[rows.len() - 4];
        assert!(status.contains("ready"), "status bar not last:\n{d}");
        assert!(
            pad_below.trim().is_empty(),
            "one blank row between the input text and the status bar:\n{d}"
        );
        assert!(
            input.contains("Type a message"),
            "input row not two above the status bar:\n{d}"
        );
        assert!(
            rule.contains("message —"),
            "composer rule must sit directly above the input text:\n{d}"
        );
    }
}

/// Paragraph spacing survives both paint paths: a blank line is one row in
/// the band and one row in scrollback.
#[cfg(test)]
mod paragraph_spacing_tests {
    use super::super::super::super::app::{App, ChatMsg, RenderMode, Role};
    use super::super::super::render;
    use super::super::{flush_finished, render_transcript};
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::{Terminal, TerminalOptions, Viewport};

    fn rows(term: &Terminal<TestBackend>) -> Vec<String> {
        let buf = term.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf.cell((x, y)).unwrap().symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    fn blanks_between(rows: &[String], a: &str, b: &str) -> usize {
        let ia = rows
            .iter()
            .position(|r| r.contains(a))
            .unwrap_or_else(|| panic!("{a}: {rows:?}"));
        let ib = rows
            .iter()
            .position(|r| r.contains(b))
            .unwrap_or_else(|| panic!("{b}: {rows:?}"));
        rows[ia + 1..ib].iter().filter(|r| r.is_empty()).count()
    }

    /// The band: a finished reply's blank line used to paint as two rows,
    /// because the indent turned it into a whitespace-only line and
    /// `Wrap { trim: false }` gives those two rows.
    #[test]
    fn a_blank_line_is_one_row_in_the_band() {
        let mut app = App::test_fixture_unpersisted();
        app.messages
            .push(ChatMsg::for_test(Role::Agent, "first\n\nsecond"));
        let mut term = Terminal::new(TestBackend::new(60, 12)).unwrap();
        term.draw(|f| render_transcript(f, &mut app, Rect::new(0, 0, 60, 12)))
            .unwrap();
        let r = rows(&term);
        assert_eq!(blanks_between(&r, "first", "second"), 1, "{r:?}");
    }

    /// Scrollback: paragraphs a streaming reply spilled block by block kept
    /// no blank between them (each chunk's trailing blank was trimmed), while
    /// the live tail double-spaced them. One row, both places.
    #[test]
    fn spilled_paragraphs_keep_one_blank_between_them() {
        let mut app = App::test_fixture_unpersisted();
        app.render_mode = RenderMode::Inline;
        app.width = 80;
        app.messages.push(ChatMsg::for_test(Role::User, "hi"));
        app.streaming = true;
        let mut term = Terminal::with_options(
            TestBackend::new(80, 40),
            TerminalOptions {
                viewport: Viewport::Inline(12),
            },
        )
        .unwrap();
        for p in [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
        ] {
            app.append_delta(&format!("{p}\n\n"), false);
            flush_finished(&mut term, &mut app, 12).unwrap();
            term.draw(|f| render(f, &mut app)).unwrap();
        }
        let r = rows(&term);
        // Spilled into scrollback by the block-at-a-time path.
        assert_eq!(blanks_between(&r, "alpha", "bravo"), 1, "scrollback: {r:?}");
        assert_eq!(
            blanks_between(&r, "bravo", "charlie"),
            1,
            "scrollback: {r:?}"
        );
        // Still in the live band.
        assert_eq!(blanks_between(&r, "golf", "hotel"), 1, "band: {r:?}");
    }
}

/// A resize purges the screen and rewinds the flush cursor to 0, so the next
/// `flush_finished` re-prints the transcript. Both guards here keep that one
/// call bounded: it must not allocate one giant `insert_before` buffer, and it
/// must not replay an unbounded number of rows.
#[cfg(test)]
mod replay_bound_tests {
    use super::super::{EMIT_CHUNK_ROWS, REPLAY_ROWS_MAX, emit, flush_finished};
    use crate::cmd::agent::cli::app::{App, ChatMsg, RenderMode, Role};
    use ratatui::backend::TestBackend;
    use ratatui::text::Line;
    use ratatui::{Terminal, TerminalOptions, Viewport};

    /// `Terminal::insert_before(height, _)` allocates `Buffer::empty` of
    /// `width * height` cells UP FRONT, before its draw loop — so height is
    /// bounded by the content, not by the screen. A 20k-row flush on a wide
    /// pane was a ~100 MB allocation in a single call (and >65535 rows
    /// truncated the `usize` line count into `u16`). `emit` now chunks.
    #[test]
    fn emit_never_hands_insert_before_more_rows_than_the_chunk_cap() {
        let mut term = Terminal::with_options(
            TestBackend::new(80, 40),
            TerminalOptions {
                viewport: Viewport::Inline(10),
            },
        )
        .unwrap();
        // Well past the cap, and past u16 if it were ever summed into one call.
        let lines: Vec<Line<'static>> = (0..(EMIT_CHUNK_ROWS as usize * 4))
            .map(|i| Line::from(format!("row {i}")))
            .collect();
        // The bug was a panic/hang here, not a wrong string: a single
        // insert_before of this height. Chunked, it completes.
        emit(&mut term, lines, 1, 80).unwrap();
    }

    /// The replay ceiling. Before it, dragging a window on a long session
    /// re-wrapped and re-drew the entire transcript per resize event.
    #[test]
    fn a_rebuild_replay_stops_at_the_ceiling_and_says_so() {
        let mut app = App::test_fixture_unpersisted();
        app.render_mode = RenderMode::Inline;
        // Derived from the ceiling, not a magic number: every message below
        // wraps to at least one row plus a blank, so this transcript is always
        // more than REPLAY_ROWS_MAX rows and the trim always has work to do.
        let pairs = REPLAY_ROWS_MAX as usize / 2;
        for i in 0..pairs {
            app.messages
                .push(ChatMsg::for_test(Role::User, &format!("q{i}")));
            app.messages.push(ChatMsg::for_test(
                Role::Agent,
                &format!("answer {i} with a body long enough to wrap a little"),
            ));
        }
        // What a resize leaves behind: nothing flushed, everything to replay.
        app.flushed_upto = 0;
        app.flushed_bytes = 0;

        let mut term = Terminal::with_options(
            TestBackend::new(100, 40),
            TerminalOptions {
                viewport: Viewport::Inline(20),
            },
        )
        .unwrap();
        flush_finished(&mut term, &mut app, 20).unwrap();

        // The cursor still advances over everything the flush skipped — the
        // ceiling drops those messages from the REPLAY, it does not leave them
        // queued to replay again on the next resize. (The tail short of the
        // cursor is what the band itself is still painting.)
        let n = app.messages.len();
        assert!(
            app.flushed_upto >= n - 10,
            "flush cursor stalled at {} of {n} — skipped rows are still queued",
            app.flushed_upto
        );
        // Nothing was dropped from the transcript itself; only from the replay.
        assert_eq!(n, pairs * 2, "the ceiling must not touch app.messages");
        // And the work is bounded — measured in rows actually printed, not
        // wall-clock time. A timing gate read the machine's load as much as
        // the code (4–7s against a 5s gate on the same commit); the row count
        // is what the ceiling promises, and it is deterministic. Everything
        // `emit` prints lands in the backend's scrollback (which holds up to
        // u16::MAX rows — well above both the ceiling and this transcript's
        // unbounded replay), so its height is the replay size.
        let sb = term.backend().scrollback();
        let replayed = u32::from(sb.area.height);
        // +2: the "… N earlier messages not replayed" marker and its blank.
        assert!(
            replayed <= REPLAY_ROWS_MAX + 2,
            "replayed {replayed} rows — the ceiling ({REPLAY_ROWS_MAX}) is not bounding the work"
        );
        // And the trim happened visibly, not silently.
        let text: String = sb.content().iter().map(|c| c.symbol()).collect();
        assert!(
            text.contains("earlier messages not replayed"),
            "the replay was trimmed without the counted marker"
        );
    }
}

/// Reported: the chooser open under a long final reply, and the reply's head
/// hidden behind "↑ 5 more · PgUp". The cause was not the marker or the band
/// height — it was `flush_finished` needing TWO calls to converge, because
/// `protect_last` deferred the last settled message to the next call. The
/// frame drawn in between is what the operator photographed.
#[cfg(test)]
mod chooser_overflow_tests {
    use super::super::flush_finished;
    use crate::cmd::agent::cli::app::{App, ChatMsg, RenderMode, Role};
    use crate::cmd::agent::cli::complete::{Candidate, CompletionState};
    use crate::cmd::agent::cli::ui::render;
    use ratatui::backend::TestBackend;
    use ratatui::{Terminal, TerminalOptions, Viewport};

    fn option(display: &str) -> Candidate {
        Candidate {
            display: display.into(),
            insert: display.into(),
            desc: String::new(),
            has_children: false,
        }
    }

    /// Many short earlier turns, one long final reply, a chooser, a short
    /// viewport: every older message must go AND the protected reply must
    /// spill too, all within the single call the frame is drawn after.
    fn app_from_the_report() -> App {
        let mut app = App::test_fixture_unpersisted();
        app.render_mode = RenderMode::Inline;
        for i in 1..=6 {
            app.messages
                .push(ChatMsg::for_test(Role::User, &format!("q{i}")));
            app.messages.push(ChatMsg::for_test(
                Role::Agent,
                &format!("earlier answer {i}"),
            ));
        }
        let long_last = (1..=15)
            .map(|i| format!("final reply line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.messages
            .push(ChatMsg::for_test(Role::User, "one more thing"));
        app.messages
            .push(ChatMsg::for_test(Role::Agent, &long_last));
        app.completion = Some(CompletionState {
            items: vec![option("A"), option("B"), option("C")],
            selected: 0,
            spaced: true,
            current: None,
        });
        app
    }

    /// ONE call, then the draw — exactly the order `events.rs` uses. A second
    /// call would have passed all along; that gap was the bug.
    #[test]
    fn a_single_flush_leaves_no_rows_hidden_behind_the_chooser() {
        let mut app = app_from_the_report();
        let mut term = Terminal::with_options(
            TestBackend::new(100, 60),
            TerminalOptions {
                viewport: Viewport::Inline(10),
            },
        )
        .unwrap();
        flush_finished(&mut term, &mut app, 10).unwrap();
        term.draw(|f| render(f, &mut app)).unwrap();
        let d = term.backend().to_string();
        assert!(!d.contains("PgUp"), "rows hidden behind the chooser:\n{d}");
    }

    /// The protected reply may only be sacrificed once nothing older is left:
    /// the extra step must not fire while an earlier message could still go.
    #[test]
    fn the_extra_step_does_not_fire_while_an_older_message_remains() {
        let mut app = App::test_fixture_unpersisted();
        app.render_mode = RenderMode::Inline;
        app.messages.push(ChatMsg::for_test(Role::User, "q"));
        app.messages
            .push(ChatMsg::for_test(Role::Agent, "earlier answer"));
        app.messages.push(ChatMsg::for_test(Role::User, "one more"));
        app.messages
            .push(ChatMsg::for_test(Role::Agent, "the reply in question"));
        let mut term = Terminal::with_options(
            TestBackend::new(100, 60),
            TerminalOptions {
                viewport: Viewport::Inline(20),
            },
        )
        .unwrap();
        flush_finished(&mut term, &mut app, 20).unwrap();
        assert!(
            app.flushed_upto < app.messages.len(),
            "the last settled reply was flushed although it all fits"
        );
    }
}
