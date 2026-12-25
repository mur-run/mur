//! A turn that waits for an earlier one in its conversation says so instead
//! of `generating…`, from the runtime's `turn/queued` to the status row.

use super::render_status;
use crate::a2a_dial::{StepEvent, parse_turn_queued};
use crate::cmd::agent::cli::app::App;
use crate::cmd::agent::cli::stream::StreamMsg;
use crate::cmd::agent::cli::stream_handler::handle_stream;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::mpsc;

const WIDE: u16 = 140;
const NARROW: u16 = 60;

fn row(app: &App, width: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(width, 1)).unwrap();
    term.draw(|f| render_status(f, app, f.area())).unwrap();
    term.backend().to_string()
}

fn told(app: &mut App, task_id: &str, queued: bool) {
    let (tx, _rx) = mpsc::channel(4);
    let p = serde_json::json!({ "task_id": task_id, "queued": queued });
    let Some(StepEvent::Queued { task_id, queued }) = parse_turn_queued(&p) else {
        panic!("not parsed: {p}");
    };
    handle_stream(app, StreamMsg::Queued { task_id, queued }, &tx);
}

#[test]
fn a_queued_turn_is_not_shown_as_generating() {
    let mut app = App::test_fixture_unpersisted();
    let id = app.begin_turn();
    assert!(row(&app, WIDE).contains("generating"));

    told(&mut app, &id, true);
    for w in [WIDE, NARROW] {
        let r = row(&app, w);
        assert!(r.contains("queued") && !r.contains("generating"), "{r}");
    }

    told(&mut app, &id, false);
    let r = row(&app, WIDE);
    assert!(r.contains("generating") && !r.contains("queued"), "{r}");
}

#[test]
fn output_ends_the_wait_even_if_its_notice_was_lost() {
    let (tx, _rx) = mpsc::channel(4);
    let mut app = App::test_fixture_unpersisted();
    let id = app.begin_turn();
    told(&mut app, &id, true);
    let delta = StreamMsg::Delta {
        task_id: id,
        text: "hi".into(),
        thinking: false,
    };
    handle_stream(&mut app, delta, &tx);
    assert!(row(&app, WIDE).contains("generating"));
}

#[test]
fn another_turns_wait_is_not_this_ones() {
    let mut app = App::test_fixture_unpersisted();
    let old = app.begin_turn();
    told(&mut app, &old, true);
    app.begin_turn();
    assert!(
        row(&app, WIDE).contains("generating"),
        "a new turn resets it"
    );
    told(&mut app, &old, true);
    assert!(
        row(&app, WIDE).contains("generating"),
        "a late notice is dropped"
    );
}

/// The dial died while the turn was queued: the replay may not queue at all,
/// and then no notice would clear the old one.
#[tokio::test]
async fn a_replayed_send_starts_out_not_queued() {
    let (tx, _rx) = mpsc::channel(4);
    let mut app = App::test_fixture_unpersisted();
    let id = app.begin_turn();
    app.inflight_params = Some(serde_json::json!({ "task_id": id }));
    told(&mut app, &id, true);
    let died = StreamMsg::Err {
        task_id: id.clone(),
        error: "connection reset".into(),
    };
    handle_stream(&mut app, died, &tx);
    assert_ne!(app.current_task_id.as_ref(), Some(&id), "replayed");
    assert!(row(&app, WIDE).contains("generating"));
}

#[test]
fn a_malformed_notice_is_ignored() {
    assert!(parse_turn_queued(&serde_json::json!({ "task_id": "t" })).is_none());
    assert!(parse_turn_queued(&serde_json::json!({ "queued": true })).is_none());
}
