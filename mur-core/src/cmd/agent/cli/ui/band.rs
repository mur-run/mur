//! The live transcript band: what is still painted in the viewport, and the
//! flush that pushes its overflow into the terminal's own scrollback.

use super::INPUT_H_MIN;
use super::message::{agent_body_lines, gap_row, push_agent_header, push_message, raw_body_lines};
use super::rail::fleet_rail_height;
use ratatui::Frame;
use ratatui::backend::Backend;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Padding, Paragraph, Widget, Wrap};

use super::super::app::{App, ChatMsg, Role};

mod handover_flush;
pub use handover_flush::flush_settled;
mod spill;
pub use spill::flush_finished;

#[cfg(test)]
mod cjk_tail_tests;
#[cfg(test)]
mod cjk_wrap_tests;
#[cfg(test)]
mod fence_head_tests;
#[cfg(test)]
mod ghost_tests;
#[cfg(test)]
mod reasoning_spill_tests;
#[cfg(test)]
mod scrub_tests;
#[cfg(test)]
mod settled_md_tests;
#[cfg(test)]
mod stack_tests;
#[cfg(test)]
mod table_hold_tests;
#[cfg(test)]
mod table_stream_tests;
#[cfg(test)]
mod table_tail_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tool_run_spill_tests;
mod welcome_head;
#[cfg(test)]
mod welcome_head_tests;

/// Rows left for the live transcript band inside `viewport_h` once the
/// composer, status line, chooser band and fleet rail have taken theirs. The
/// band draws no border of its own (see `render_transcript`), so this is the
/// exact row count it paints into.
pub(super) fn band_capacity(viewport_h: u16, input_h: u16, chooser_h: u16, rail_h: u16) -> u16 {
    viewport_h.saturating_sub(input_h + 1 + chooser_h + rail_h)
}

/// Rows the live transcript band may KEEP inside a viewport of `viewport_h`.
///
/// A grown composer is not counted: it is temporary, the operator is typing
/// rather than reading, and rows flushed to fit it would leave a hole above
/// the composer once it shrinks back. The chooser band IS counted, although
/// it is temporary too: the operator must read the reply to choose, and a
/// band that keeps rows it cannot show hides exactly that reply behind a
/// "↑ 7 more" marker. Flushed rows land directly above the band, still on
/// screen, so pushing the reply up costs a few blank rows after the pick
/// and hiding it costs the reply. The rail stays for the session and takes
/// its rows outright.
pub(super) fn band_inner_rows(app: &App, viewport_h: u16) -> u16 {
    // The proposal chip row is counted like the rail: while it is up, the
    // band paints one row less, and a kept row it cannot show is hidden text.
    // The approval panel likewise: the reasons for the call must be pushed
    // up into scrollback, not kept behind the panel. Same numbers the frame
    // paints with (`docked_rows`).
    let (chooser_h, panel_h, chip_h, _) =
        super::approval::docked_rows(app, viewport_h, INPUT_H_MIN);
    // The jobs row and the live region likewise, for as long as they show.
    let shell_h = super::live::live_height(app, viewport_h) + super::live::jobs_height(app);
    band_capacity(
        viewport_h,
        INPUT_H_MIN,
        chooser_h + panel_h,
        fleet_rail_height(app) + chip_h + shell_h,
    )
}

/// Index one past the last message that is settled AND therefore flushable:
/// everything before the still-streaming turn.
pub(super) fn settle_end(app: &App) -> usize {
    let total = app.messages.len();
    let ceiling = if app.streaming {
        total.saturating_sub(1)
    } else {
        total
    };
    let mut end = app.flushed_upto;
    while end < ceiling && !app.messages[end].streaming {
        end += 1;
    }
    end
}

/// Bytes of `messages[flushed_upto].text` already committed to scrollback —
/// or 0 when that bookkeeping no longer describes the message there.
///
/// It can stop describing it two ways: `finish_agent_turn` installs the
/// authoritative reply over the streamed text, and `fail_turn` drops the
/// streaming message outright. The committed text itself is kept, so the
/// check is exact, and a reply that only differs in whitespace (the runtime
/// joins its segments with blank lines the stream may not have carried) is
/// re-located instead of being printed a second time under its own head —
/// the "new table drawn over the old reply" ghost.
pub(super) fn effective_skip(app: &App) -> usize {
    if app.flushed_bytes == 0 {
        return 0;
    }
    let Some(m) = app.messages.get(app.flushed_upto) else {
        return 0;
    };
    if m.role != Role::Agent || m.step.is_some() {
        return 0;
    }
    if m.text.get(..app.flushed_bytes) == Some(app.flushed_text.as_str()) {
        return app.flushed_bytes;
    }
    relocate_prefix(&m.text, &app.flushed_text).unwrap_or(0)
}

/// Reasoning of a continued message (`skip > 0`) not yet in scrollback.
fn unflushed_thinking<'a>(app: &App, m: &'a ChatMsg, skip: usize) -> &'a str {
    let from = if skip == 0 { 0 } else { app.flushed_thinking };
    m.thinking.get(from..).unwrap_or("")
}

/// Byte offset in `text` just past the end of `prefix`, matching every
/// non-whitespace char in order and skipping whitespace on both sides — or
/// `None` when `text` does not start with `prefix` in that sense.
///
/// The offset lands on a block boundary: past any whitespace that follows the
/// match, so the remainder starts where the next block does.
pub(super) fn relocate_prefix(text: &str, prefix: &str) -> Option<usize> {
    let mut t = text.char_indices().peekable();
    for pc in prefix.chars().filter(|c| !c.is_whitespace()) {
        loop {
            let (_, tc) = t.next()?;
            if tc.is_whitespace() {
                continue;
            }
            if tc != pc {
                return None;
            }
            break;
        }
    }
    while let Some(&(_, c)) = t.peek() {
        if !c.is_whitespace() {
            break;
        }
        t.next();
    }
    Some(t.peek().map_or(text.len(), |&(i, _)| i))
}

/// Byte offset one past the FIRST complete markdown block in `rest` (0 when
/// there is none yet) — the next chunk of a streaming reply that can be
/// committed to scrollback.
///
/// A block ends at a blank line outside a fenced code block. Committing whole
/// blocks is what makes a chunk immutable: block-level markdown renders the
/// same alone as it does in context, so the renderer can never want to rewrite
/// a line that is already in scrollback and can no longer be redrawn.
pub(super) fn next_block_end(rest: &str) -> usize {
    let mut fence = super::fence::FenceState::default();
    let mut off = 0usize;
    for line in rest.split_inclusive('\n') {
        // `step` runs on every line, so the fence state stays in sync.
        if !fence.step(line) && !fence.inside() && line.trim().is_empty() {
            return off + line.len();
        }
        off += line.len();
    }
    0
}

/// Byte offset of the first block boundary in `text` strictly past `from`, or
/// `None` when no later block is complete yet.
///
/// Boundaries are walked from the start of `text`, never from `from`: a torn
/// spill can leave `from` inside a fence, and scanning from there would read
/// the closing fence as an opening one.
pub(super) fn next_boundary_after(text: &str, from: usize) -> Option<usize> {
    let mut off = 0usize;
    loop {
        let e = next_block_end(&text[off..]);
        if e == 0 {
            return None;
        }
        off += e;
        if off > from {
            return Some(off);
        }
    }
}

/// Whether `at` sits on a block boundary of `text` (0 always does).
pub(super) fn is_block_boundary(text: &str, at: usize) -> bool {
    at == 0 || next_boundary_after(text, at.saturating_sub(1)) == Some(at)
}

/// Lines for one message, including the gap that precedes it.
///
/// One function for all three callers — the viewport, the scrollback emit, and
/// the row measurement that decides where to cut between them. They disagreed
/// in two ways that both showed:
///
/// * the viewport drew no gaps at all, so the same transcript was dense on
///   screen and spaced once it scrolled up — the reader's spatial map changed
///   with no action from the reader;
/// * the measurement summed message rows without the gap rows, so the band was
///   taller than the number the flush decision was made from.
///
/// Attributing each gap to the message it precedes is what lets one function
/// serve both: a measured block and a rendered block are the same rows.
pub(super) fn message_block(
    app: &App,
    idx: usize,
    m: &crate::cmd::agent::cli::app::ChatMsg,
    skip: usize,
    measured: bool,
) -> Vec<Line<'static>> {
    message_block_trimmed(app, idx, m, skip, measured, 0)
}

/// [`message_block`] with the streaming tail table shedding `trim` rows (see
/// `stream_body::body_lines`). Only the band paint passes a non-zero `trim`;
/// every measurement uses the full shape.
pub(super) fn message_block_trimmed(
    app: &App,
    idx: usize,
    m: &crate::cmd::agent::cli::app::ChatMsg,
    skip: usize,
    measured: bool,
    trim: u16,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    // Never before a continuation: `skip > 0` resumes a message whose head is
    // already committed above.
    // Two step cards in a row stack with no gap (spec §4): a page of tool
    // calls reads as one block, and the next turn's gap sets it apart.
    let prev = idx.checked_sub(1).and_then(|i| app.messages.get(i));
    let stacked = m.step.is_some() && prev.is_some_and(|p| p.step.is_some());
    if idx > 0 && skip == 0 && !stacked {
        lines.push(gap_row(app.theme, prev, m));
    }
    push_live_inner(&mut lines, app, m, skip, measured, trim);
    lines
}

/// Rows one message takes in the band, for the flush decision.
///
/// A streaming agent turn has two shapes: the raw text the band paints now,
/// and the markdown it settles into. Neither bounds the other — a table paints
/// raw at one row per line and may render wider or narrower — so the band must
/// fit both: the raw one so no row hides behind "↑ N more" while it streams,
/// the settled one so settling needs no second spill (a fixpoint reached a
/// frame late is one the operator sees broken). Measure both, keep the larger.
pub(super) fn live_rows(app: &App, idx: usize, m: &ChatMsg, skip: usize, width: u16) -> u16 {
    let theme = app.theme;
    let settled = band_rows(theme, message_block(app, idx, m, skip, true), width);
    if !(m.streaming && m.role == Role::Agent && m.step.is_none()) {
        return settled;
    }
    settled.max(band_rows(
        theme,
        message_block(app, idx, m, skip, false),
        width,
    ))
}

/// Lines the live band paints for one message, honoring a committed prefix on
/// the band's head message (its committed part is already in scrollback).
/// `as_settled` measures a streaming turn as the markdown it settles into.
pub(super) fn push_live_inner(
    lines: &mut Vec<Line<'static>>,
    app: &App,
    m: &ChatMsg,
    skip: usize,
    as_settled: bool,
    trim: u16,
) {
    let streaming_agent = m.streaming && m.role == Role::Agent && m.step.is_none();
    let trimming = trim > 0 && streaming_agent && !as_settled;
    if skip == 0 && !(as_settled && streaming_agent) && !trimming {
        push_message(
            lines,
            m,
            app.spinner,
            app.theme,
            app.cards_expanded,
            app.width,
            &app.agent_label,
        );
        return;
    }
    if skip == 0 {
        // Measuring a streaming turn (or painting one whose tail table must
        // shed rows): header + reasoning, then the body.
        push_agent_header(lines, m, app.spinner, app.theme, &app.agent_label);
    }
    // Continuation of a partially-committed agent turn: no header; only the
    // reasoning that arrived after the spill, then the body.
    super::message::push_thinking(lines, unflushed_thinking(app, m, skip), app.theme);
    let rest = m.text.get(skip..).unwrap_or("");
    let mut rest = rest;
    let latched = app.flushed_raw && !super::stream_body::is_cut(&m.text, skip);
    // A raw commit that stopped inside an HTML block leaves the rest of the
    // block raw even mid-stream: rendered alone it would lose the block and
    // style its text as headings (#2798 review).
    let in_html = skip > 0 && super::stream_body::in_html_block(&m.text, skip);
    if skip > 0 && latched && (!m.streaming || as_settled || in_html) {
        // Its head went up as raw lines from mid-block; rendering the rest of
        // THAT block as markdown would open it with a torn table. Only the
        // torn block stays raw — every block after it renders (#1649).
        let torn =
            super::stream_body::next_cut_after(&m.text, skip).map_or(rest.len(), |b| b - skip);
        lines.extend(raw_body_lines(&rest[..torn], app.body_cols()));
        rest = &rest[torn..];
        if rest.trim().is_empty() {
            return;
        }
    }
    if trimming {
        lines.extend(super::message::streaming_body_lines(
            rest,
            app.spinner,
            app.theme,
            app.width,
            trim,
        ));
        return;
    }
    lines.extend(agent_body_lines(
        rest,
        m.streaming && !as_settled,
        app.spinner,
        app.theme,
        None,
        app.width,
    ));
}

/// Wrapped (physical) row count of `lines` inside the band, measured exactly
/// the way `render_transcript` paints them (`Paragraph::line_count`, not
/// `lines.len()`), so flush decisions stay in lock-step with the band.
/// `outer_width` is the full pane width, before the border block trims it.
pub(super) fn band_rows(
    theme: &'static crate::cmd::agent::cli::theme::Theme,
    lines: Vec<Line<'static>>,
    outer_width: u16,
) -> u16 {
    if lines.is_empty() {
        return 0;
    }
    let block = Block::default().padding(Padding::horizontal(theme.inner_padding as u16));
    let inner_width = block.inner(Rect::new(0, 0, outer_width.max(1), 1)).width;
    let rows: u32 = lines
        .iter()
        .map(|l| super::band_window::rows(l, inner_width))
        .sum();
    rows.min(u32::from(u16::MAX)) as u16
}

/// Rows one `insert_before` call may carry. `Terminal::insert_before` starts
/// with `Buffer::empty(Rect { width, height })`, i.e. `width * height` `Cell`s
/// allocated up front (~40 bytes each), and only THEN loops drawing it a
/// screenful at a time — so the buffer is sized by the content, not by the
/// screen. A single 20k-row flush on a wide pane is therefore a ~100 MB
/// allocation in one go, and a >65535-row one truncates when `line_count`
/// (usize) is cast to the `u16` height. Chunking bounds both: the rows still
/// all reach scrollback, just several calls deep.
pub(super) const EMIT_CHUNK_ROWS: u16 = 512;

/// Physical rows one flush may re-print into scrollback in a single pass.
///
/// This is the resize budget. `rebuild_after_resize` purges the screen and
/// rewinds `flushed_upto` to 0, so the next flush replays everything that is
/// no longer in the band — on a long session, the entire transcript, re-wrapped
/// at the new width. Dragging a window emits a resize per pixel step, and each
/// one paid that cost again.
///
/// 20000 rows covers a deep scrollback — more than Terminal.app's 10000-line
/// default keeps reachable — and the replay is printed through `emit`, so the
/// ceiling bounds re-wrapping and write volume, never a single allocation.
/// Older messages are dropped from the replay (with a counted marker), never
/// from `app.messages` or the on-disk log.
pub(super) const REPLAY_ROWS_MAX: u32 = 20_000;

/// Wrapped row count of ONE logical line, measured exactly as `emit` renders
/// it. Lines wrap independently under `Wrap { trim: false }`, so per-line
/// counts sum to the paragraph's.
///
/// Wraps at the INNER width, like `band_rows`. ratatui 0.29's `line_count`
/// with a block only adds the block's vertical space — it wraps at the full
/// width it is given, ignoring horizontal padding — so passing the block
/// undercounted any line that crosses the padded edge, the `insert_before`
/// buffer came up a row short, and a reply's last row never reached
/// scrollback (#1643).
pub(super) fn line_rows(line: &Line<'static>, pad: u16, width: u16) -> u16 {
    let block = Block::default().padding(Padding::horizontal(pad));
    let inner = block.inner(Rect::new(0, 0, width.max(1), 1)).width;
    super::band_window::rows(line, inner).clamp(1, u32::from(u16::MAX)) as u16
}

/// Print `lines` into the terminal's scrollback above the inline viewport,
/// in chunks of at most `EMIT_CHUNK_ROWS` physical rows.
pub(super) fn emit<B: Backend>(
    terminal: &mut ratatui::Terminal<B>,
    lines: Vec<Line<'static>>,
    pad: u16,
    width: u16,
) -> std::io::Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let mut chunk: Vec<Line<'static>> = Vec::new();
    let mut rows: u16 = 0;
    for line in lines {
        let n = line_rows(&line, pad, width);
        // Flush the chunk BEFORE the line that would overflow it; a single
        // line taller than the cap still goes alone rather than being split
        // (splitting one logical line would need re-wrapping it by hand).
        if rows > 0 && rows.saturating_add(n) > EMIT_CHUNK_ROWS {
            emit_chunk(terminal, std::mem::take(&mut chunk), pad, rows)?;
            rows = 0;
        }
        rows = rows.saturating_add(n);
        chunk.push(line);
    }
    if !chunk.is_empty() {
        emit_chunk(terminal, chunk, pad, rows)?;
    }
    Ok(())
}

/// One `insert_before` call. Height must be the WRAPPED (physical) row count,
/// not the logical line count: `insert_before` renders into a buffer exactly
/// `height` rows tall, and `Wrap` soft-wraps any line wider than the pane into
/// extra rows. Using `lines.len()` clips every wrapped overflow row — a long
/// message loses its tail into the void (never reaches scrollback, so it can't
/// be scrolled back to). (`line_count` needs the `unstable-rendered-line-info`
/// ratatui feature.)
fn emit_chunk<B: Backend>(
    terminal: &mut ratatui::Terminal<B>,
    lines: Vec<Line<'static>>,
    pad: u16,
    rows: u16,
) -> std::io::Result<()> {
    let text = Text::from(lines);
    let block = || Block::default().padding(Padding::horizontal(pad));
    terminal.insert_before(rows.max(1), |buf| {
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(block())
            .render(buf.area, buf);
        crate::cmd::agent::cli::scrub::scrub_buffer(buf);
        blank_wide_char_continuations(buf);
    })
}

/// Work around a ratatui 0.29 bug: `Terminal::insert_before` flushes the whole
/// buffer through `draw_lines`, which (unlike the normal diff-based flush) does
/// NOT skip the trailing continuation cell of a wide (CJK) grapheme. That cell
/// holds a space, so every wide char prints as "char " — spacing out CJK text
/// in scrollback. Blank the continuation cell's symbol so the backend prints
/// nothing there; the cursor has already advanced two columns for the wide
/// char, so the next glyph lands correctly. (Live-viewport draws use the diff
/// path and are unaffected.)
pub(super) fn blank_wide_char_continuations(buf: &mut ratatui::buffer::Buffer) {
    use unicode_width::UnicodeWidthStr;
    let area = buf.area;
    for y in area.top()..area.bottom() {
        let mut x = area.left();
        while x + 1 < area.right() {
            if buf[(x, y)].symbol().width() >= 2 {
                buf[(x + 1, y)].set_symbol("");
                x += 2;
            } else {
                x += 1;
            }
        }
    }
}

/// Right-hand title for the transcript's top border, or `None` when nothing
/// is hidden.
///
/// A band that silently drops the rows above it is indistinguishable from one
/// that never had them — which is exactly how a reply behind the suggested-
/// reply chooser reads as lost. `max_scroll` is the number of rows above the
/// band; `scroll_back` is how many the operator has already walked up.
pub(super) fn scroll_marker(max_scroll: u16, scroll_back: u16) -> Option<String> {
    if max_scroll == 0 {
        return None;
    }
    Some(if scroll_back == 0 {
        format!(" ↑ {max_scroll} more · PgUp ")
    } else {
        format!(" ↑ {} · PgDn to follow ", max_scroll - scroll_back)
    })
}

/// Draws the *live* region only: everything at index `< app.flushed_upto` has
/// already been flushed into the terminal's own scrollback (see
/// `flush_finished`), so this is at most the one currently-streaming message
/// — auto-following its tail as it grows, the same way `tail -f` does, rather
/// than user-controlled paging (there's nothing left here to page through;
/// full history lives in native scrollback, or the Ctrl+O overlay's own
/// `scroll_back`-driven view of the complete `app.messages`).
pub(super) fn render_transcript(f: &mut Frame, app: &mut App, area: Rect) {
    let theme = app.theme;
    // No border at all.
    //
    // The name was already in the status-bar badge, so a titled frame spent a
    // full-width rule restating it, and the bottom rule marked the same seam
    // as the composer's own titled top border beneath it. The top rule went
    // last: it only ever hosted the scroll marker, and on a screen already
    // ruled between speakers and around the composer it read as one line too
    // many. The marker now paints itself on the band's first row, right-
    // aligned, when — and only when — rows are hidden above.
    let block = Block::default().padding(Padding::horizontal(theme.inner_padding as u16));
    let inner = block.inner(area);
    let inner_width = inner.width;

    let start = app.flushed_upto.min(app.messages.len());
    // The head message may be partially committed to scrollback already (a
    // streaming reply spills complete blocks); paint only what follows.
    let skip = effective_skip(app);
    let build = |trim: u16| {
        let mut lines: Vec<Line> = welcome_head::lines(app, start < app.messages.len());
        let last = app.messages.len().saturating_sub(1);
        for (n, m) in app.messages[start..].iter().enumerate() {
            lines.extend(message_block_trimmed(
                app,
                start + n,
                m,
                if n == 0 { skip } else { 0 },
                false,
                if start + n == last { trim } else { 0 },
            ));
        }
        lines
    };
    let mut lines = build(0);
    // A table still streaming cannot go to scrollback (it would land torn),
    // so when it outgrows the band, shed its oldest body rows instead and keep
    // the header on screen — never "↑ N more" hiding the column names. Only
    // while following the tail: an operator paging up wants the full rows.
    let overflow = band_rows(theme, lines.clone(), area.width).saturating_sub(inner.height);
    if overflow > 0 && app.scroll_back == 0 {
        lines = build(overflow);
    }

    // Same wrapped-row accounting as before (`line_count`, not `lines.len()`).
    // `scroll_back` counts lines up from the bottom (0 = follow the tail);
    // PageUp/PageDown and the chooser both rely on this so a long unflushed
    // reply stays reachable even while an option list is open.
    // Only the on-screen slice is wrapped by ratatui; heights come from a
    // per-line cache (see `band_window`).
    let visible = inner.height;
    app.scroll_page = visible.max(1);
    // #003: record the width the transcript was wrapped at, so a paste of text
    // copied back out of this pane can tell a painted wrap from a typed break.
    app.wrap_width = inner_width;
    let win = super::band_window::window(lines, inner_width, visible, &mut app.scroll_back);
    let max_scroll = (win.total.min(u32::from(u16::MAX)) as u16).saturating_sub(visible);
    let output = Paragraph::new(Text::from(win.lines)).wrap(Wrap { trim: false });

    let area = welcome_head::content_area(app, area, win.total);
    f.render_widget(output.block(block).scroll((win.scroll, 0)), area);
    if let Some(marker) = scroll_marker(max_scroll, app.scroll_back) {
        let row = Rect { height: 1, ..inner };
        f.render_widget(Line::styled(marker, theme.muted).right_aligned(), row);
    }
}
