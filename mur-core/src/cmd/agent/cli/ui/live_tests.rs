//! Guards for the live region and the jobs row (`ui/live.rs`).

use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::{JOBS_ROW_MAX, LIVE_MAX_ROWS, cut_to_width, jobs_height, live_height};
use crate::cmd::agent::cli::app::App;
use crate::cmd::agent::cli::shell::{Detached, JobOrigin, OwnedPid};
use crate::cmd::agent::cli::ui::render;

const W: u16 = 80;
const H: u16 = 30;

fn origin(app: &App, channel: Option<&str>) -> JobOrigin {
    JobOrigin {
        epoch: app.session_epoch,
        channel_id: channel.map(str::to_string),
        tag: "3".into(),
    }
}

/// A job on pid 0 ("no real process": `signal_group` refuses it).
fn add_job(app: &mut App, cmd: &str, started: Instant) -> u64 {
    let (cancel, _rx) = tokio::sync::oneshot::channel();
    let gen_id = app.shell.alloc_gen();
    let o = origin(app, None);
    let added = app.jobs.insert(
        Detached {
            gen_id,
            pid: OwnedPid::unowned(0),
            cancel,
        },
        cmd.into(),
        started,
        String::new(),
        o,
        None,
    );
    match added {
        Ok(id) => id,
        Err(_) => panic!("the job table is full"),
    }
}

fn screen(app: &mut App, w: u16, h: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| render(f, app)).unwrap();
    let buf = term.backend().buffer();
    (0..h)
        .map(|y| {
            (0..w)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn no_shell_no_rows() {
    let app = App::test_fixture_unpersisted();
    assert_eq!(live_height(&app, H), 0);
    assert_eq!(jobs_height(&app), 0);
}

#[test]
fn live_region_caps_at_max_rows() {
    let mut app = App::test_fixture_unpersisted();
    app.begin_shell("cargo test");
    let out: String = (1..=50).map(|i| format!("line {i}\n")).collect();
    app.append_shell_output(&out);
    if let Some(l) = app.live_shell.as_mut() {
        l.started = Instant::now() - Duration::from_millis(12_400);
    }
    assert_eq!(live_height(&app, H), LIVE_MAX_ROWS);
    let s = screen(&mut app, W, H);
    assert!(
        s.contains("$ cargo test · 12.4s · Ctrl+B background"),
        "{s}"
    );
    assert!(
        s.contains("line 50") && s.contains("line 44"),
        "newest lines: {s}"
    );
    assert!(
        !s.contains("line 43"),
        "only LIVE_MAX_ROWS - 1 output lines: {s}"
    );
}

#[test]
fn live_region_shrinks_on_tiny_viewports() {
    let mut app = App::test_fixture_unpersisted();
    app.begin_shell("yes");
    app.append_shell_output(&"y\n".repeat(50));
    let h = live_height(&app, 10);
    assert!(h <= 10 / 3, "{h}");
    // The composer and the status line still get their rows.
    let s = screen(&mut app, W, 10);
    assert!(s.lines().last().unwrap().contains("ready"), "{s}");
}

#[test]
fn jobs_row_folds_after_three() {
    let mut app = App::test_fixture_unpersisted();
    let now = Instant::now();
    for cmd in ["sleep 1", "sleep 2", "sleep 3", "sleep 4", "sleep 5"] {
        add_job(&mut app, cmd, now);
    }
    assert_eq!(jobs_height(&app), JOBS_ROW_MAX);
    let s = screen(&mut app, W, H);
    assert!(s.contains("sleep 1") && s.contains("sleep 2"), "{s}");
    assert!(!s.contains("sleep 3"), "third row is the fold: {s}");
    assert!(s.contains("+3 more — /jobs"), "{s}");
}

#[test]
fn jobs_row_line_format() {
    let mut app = App::test_fixture_unpersisted();
    let started = Instant::now() - Duration::from_secs(192);
    let a = add_job(&mut app, "cargo test", started);
    let b = add_job(&mut app, "sleep 60", started);
    app.jobs.request_kill(b).unwrap();
    let s = screen(&mut app, W, H);
    assert!(s.contains(&format!("[{a}] #3 ⠋ cargo test 3m12s")), "{s}");
    assert!(s.contains(&format!("[{b}] #3 stopping sleep 60")), "{s}");
    // Indented like the composer title, never flush at column 0.
    assert!(s.lines().any(|l| l.starts_with(&format!(" [{a}] "))), "{s}");
}

#[test]
fn a_long_command_is_cut_by_display_width() {
    assert_eq!(cut_to_width("short", 10), "short");
    assert_eq!(cut_to_width("abcdefghij", 5), "abcd…");
    // Wide glyphs: never split mid-character, never over the width.
    let cut = cut_to_width("編譯全部的測試", 6);
    assert_eq!(cut, "編譯…");
    assert!(unicode_width::UnicodeWidthStr::width(cut.as_str()) <= 6);
    let mut app = App::test_fixture_unpersisted();
    add_job(&mut app, &"x".repeat(200), Instant::now());
    let s = screen(&mut app, 40, H);
    assert!(
        s.lines().any(|l| l.contains('…') && l.contains("ms")),
        "{s}"
    );
}

#[test]
fn header_drops_ctrl_b_hint_for_argv_commands() {
    let mut app = App::test_fixture_unpersisted();
    app.begin_shell_card("/deep-research q");
    let s = screen(&mut app, W, H);
    assert!(s.contains("$ /deep-research q"), "{s}");
    assert!(!s.contains("Ctrl+B"), "{s}");
}

#[test]
fn queued_hint_shows_on_the_status_line() {
    use super::super::status::queued_hint;
    let mut app = App::test_fixture_unpersisted();
    assert_eq!(queued_hint(&app), None);
    let mine = origin(&app, None);
    app.jobs.enqueue(mine.clone(), "a".into());
    assert_eq!(
        queued_hint(&app).as_deref(),
        Some("📎 1 finished job output queued")
    );
    let s = screen(&mut app, 120, H);
    // The cell after the wide 📎 is its continuation, so match past it.
    let status = s.lines().last().unwrap();
    assert!(
        status.contains("📎") && status.contains("1 finished job output queued"),
        "{s}"
    );
    app.jobs.enqueue(mine, "b".into());
    assert_eq!(
        queued_hint(&app).as_deref(),
        Some("📎 2 finished job outputs queued")
    );

    let mut other = App::test_fixture_unpersisted();
    let elsewhere = JobOrigin {
        epoch: other.session_epoch + 1,
        channel_id: Some("someone-else".into()),
        tag: "9".into(),
    };
    other.jobs.enqueue(elsewhere, "c".into());
    assert_eq!(queued_hint(&other), None);
}

#[test]
fn band_capacity_counts_live_and_jobs_rows() {
    use super::super::band::band_inner_rows;
    let mut app = App::test_fixture_unpersisted();
    let before = band_inner_rows(&app, H);
    add_job(&mut app, "a", Instant::now());
    add_job(&mut app, "b", Instant::now());
    app.begin_shell("make");
    app.append_shell_output("1\n2\n3\n");
    let taken = live_height(&app, H) + jobs_height(&app);
    assert_eq!(taken, 4 + 2);
    assert_eq!(before - band_inner_rows(&app, H), taken);
}
