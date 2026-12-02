//! The two rows stacked directly above the composer while `!cmd`s run: the
//! foreground live region (`$ cmd` header plus its newest output lines) and
//! the jobs row (one line per background job).
//!
//! Both take space only while they show, and `band::band_inner_rows` counts
//! them for exactly that reason: a band row kept behind them is hidden text.

use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::super::app::{App, SPINNER};
use super::super::jobs_cmd;

/// Live region rows, including its header.
pub const LIVE_MAX_ROWS: u16 = 8;
/// Jobs rows; past this the last row folds the rest into `+N more — /jobs`.
pub const JOBS_ROW_MAX: u16 = 3;
/// Left pad on each jobs row, matching the composer title's leading space
/// so `[6]` does not sit flush against the edge and read as clipped.
const JOBS_ROW_INDENT: &str = " ";
/// The live region never takes more than `1 / LIVE_VIEWPORT_DIV` of the
/// viewport, so the composer and status line keep their rows on a tiny one.
const LIVE_VIEWPORT_DIV: u16 = 3;
/// Marks a command or output line cut to the row's width.
const CUT_MARK: char = '…';

/// Rows the live region paints: none without a foreground `!cmd`, else its
/// header plus output lines, capped.
pub(super) fn live_height(app: &App, viewport_h: u16) -> u16 {
    let Some(live) = &app.live_shell else {
        return 0;
    };
    let lines = u16::try_from(live.text.lines().count()).unwrap_or(u16::MAX);
    lines
        .saturating_add(1)
        .min(LIVE_MAX_ROWS)
        .min(viewport_h / LIVE_VIEWPORT_DIV)
}

/// Rows the jobs row paints: one per job, capped at `JOBS_ROW_MAX`.
pub(super) fn jobs_height(app: &App) -> u16 {
    u16::try_from(app.jobs.len())
        .unwrap_or(u16::MAX)
        .min(JOBS_ROW_MAX)
}

/// `{spin} $ cmd · 12.4s · Ctrl+B background · Ctrl+C stop`, then the newest
/// output lines that fit. Output is not re-wrapped: one line, one row, cut
/// at the edge, so the height above is exactly what is painted.
pub(super) fn render_live(f: &mut Frame, app: &App, area: Rect, now: Instant) {
    let Some(live) = &app.live_shell else {
        return;
    };
    if area.height == 0 {
        return;
    }
    let theme = app.theme;
    let width = usize::from(area.width);
    let spin = SPINNER[app.spinner % SPINNER.len()];
    let ms = now.saturating_duration_since(live.started).as_millis();
    let elapsed = super::super::call_summary::fmt_duration(u64::try_from(ms).unwrap_or(u64::MAX));
    let keys = if live.detachable {
        " · Ctrl+B background · Ctrl+C stop"
    } else {
        " · Ctrl+C stop"
    };
    let tail = format!(" · {elapsed}{keys}");
    let lead = format!("{spin} $ ");
    let room = width.saturating_sub(lead.width() + tail.width());
    let mut lines = vec![Line::from(vec![
        Span::styled(lead, theme.accent),
        Span::styled(
            cut_to_width(&live.cmd, room),
            theme.accent_alt.add_modifier(Modifier::BOLD),
        ),
        Span::styled(tail, theme.muted),
    ])];
    let body = usize::from(area.height - 1);
    let out: Vec<&str> = live.text.lines().collect();
    let skip = out.len().saturating_sub(body);
    lines.extend(
        out[skip..]
            .iter()
            .map(|l| Line::styled(cut_to_width(l, width), theme.muted)),
    );
    f.render_widget(Paragraph::new(Text::from(lines)), area);
}

/// One row per job, `[2] #3 ⠋ cargo test 3m12s`; past `JOBS_ROW_MAX` jobs the
/// last row reads `+N more — /jobs` instead.
pub(super) fn render_jobs(f: &mut Frame, app: &App, area: Rect, now: Instant) {
    let rows = usize::from(area.height);
    if rows == 0 {
        return;
    }
    let theme = app.theme;
    let width = usize::from(area.width);
    let total = app.jobs.len();
    let shown = if total > rows { rows - 1 } else { total };
    let mut lines: Vec<Line> = app
        .jobs
        .iter()
        .take(shown)
        .map(|j| {
            let (head, elapsed) = jobs_cmd::row_parts(app, j, now);
            let head_style = if j.cancel.is_some() {
                theme.muted
            } else {
                theme.warn
            };
            let room =
                width.saturating_sub(JOBS_ROW_INDENT.width() + head.width() + elapsed.width() + 2);
            Line::from(vec![
                Span::raw(JOBS_ROW_INDENT),
                Span::styled(head, head_style),
                Span::raw(" "),
                Span::styled(cut_to_width(&j.cmd, room), theme.text),
                Span::styled(format!(" {elapsed}"), theme.muted),
            ])
        })
        .collect();
    if shown < total {
        lines.push(Line::styled(
            format!("{JOBS_ROW_INDENT}+{} more — /jobs", total - shown),
            theme.muted,
        ));
    }
    f.render_widget(Paragraph::new(Text::from(lines)), area);
}

/// `s` cut to at most `max` display columns, ending in `…` when cut. Cuts
/// fall on character boundaries, so a wide glyph is never split.
fn cut_to_width(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    let room = max.saturating_sub(CUT_MARK.width().unwrap_or(1));
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > room {
            break;
        }
        used += w;
        out.push(c);
    }
    if max > 0 {
        out.push(CUT_MARK);
    }
    out
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
