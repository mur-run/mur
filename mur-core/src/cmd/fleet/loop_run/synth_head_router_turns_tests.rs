//! What each way a router's turn can end means for the run: whole, cut off,
//! failed or cancelled. Split out of `synth_head_tests` to keep it under the
//! size limit, and its child so that CI's socket filter still selects it.

use super::*;

/// A fake agent that answers one request per turn: (thinking, streamed text,
/// the finished task).
pub(in crate::cmd::fleet::loop_run) fn serve_turns(
    sock: &Path,
    turns: Vec<(&'static str, &'static str, serde_json::Value)>,
) {
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};
    let listener = std::os::unix::net::UnixListener::bind(sock).unwrap();
    std::thread::spawn(move || {
        for (thinking, streamed, task) in turns {
            let (conn, _) = listener.accept().unwrap();
            let mut w = conn.try_clone().unwrap();
            let mut line = String::new();
            BufReader::new(conn).read_line(&mut line).unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            for (text, is_thinking) in [(thinking, true), (streamed, false)] {
                let delta = json!({
                    "jsonrpc": "2.0", "method": "message/delta",
                    "params": { "text": text, "thinking": is_thinking },
                });
                writeln!(w, "{delta}").unwrap();
            }
            let reply = json!({ "jsonrpc": "2.0", "id": req["id"], "result": task });
            writeln!(w, "{reply}").unwrap();
        }
    });
}

/// A synthesis the runtime marks as cut off must not end a marker run, not
/// even when it is long enough and the model had already written the marker.
#[test]
fn a_cut_off_synthesis_is_recorded_without_the_marker() {
    use crate::cmd::fleet::done_policy::RESEARCH_MARKER;
    use mur_agent_runtime::turn_ledger::{MIME, StopKind, TurnLedger};
    use serde_json::json;
    if std::env::var("MUR_TEST_SOCKETS").as_deref() != Ok("1") {
        eprintln!("skipping a_cut_off_synthesis_is_recorded: set MUR_TEST_SOCKETS=1");
        return;
    }
    let turn = |text: &str, stop: StopKind| {
        let ledger = TurnLedger {
            stop,
            ..Default::default()
        };
        let task = json!({
            "state": "completed",
            "usage": { "input_tokens": TURN_TOKENS, "output_tokens": TURN_TOKENS },
            "messages": [{ "role": "agent", "parts": [
                { "kind": "text", "text": format!("{text}\n{RESEARCH_MARKER}") },
                { "kind": "data", "mimeType": MIME, "data": ledger },
            ]}],
        });
        ("", "", task)
    };
    // (the router's turns, the recorded report, does it end the run?)
    let cases = [
        (vec![turn(REPORT, StopKind::EndTurn)], REPORT, true),
        (
            vec![turn(REPORT, StopKind::StreamInterrupted)],
            REPORT,
            false,
        ),
        // Cut off while it was listing the missing source.
        (
            vec![
                turn(UNSOURCED_REPORT, StopKind::EndTurn),
                turn(REPORT, StopKind::StreamInterrupted),
            ],
            UNSOURCED_REPORT,
            false,
        ),
    ];
    for (turns, report, ends) in cases {
        let what = format!("{turns:?}");
        let tokens = 2 * TURN_TOKENS * turns.len() as u64;
        let h = Home::new();
        // The first line has seq 0, which "after 0" does not cover.
        h.system_note("delegated").unwrap();
        let sock = h.path().join("r.sock");
        running_lock(h.path(), FLEET_ROUTER, &sock);
        serve_turns(&sock, turns);
        let synthesis = synth::synthesize_via_router(
            h.path(),
            &fleet(Some(FLEET_ROUTER)),
            "goal",
            RESEARCH_MARKER,
            "findings",
            &|| true,
            &|_| {},
        )
        .unwrap();
        let events = ChannelService::open(h.path())
            .unwrap()
            .load_events(CHANNEL)
            .unwrap();
        let text = events.last().unwrap().payload["text"].as_str().unwrap();
        assert!(text.starts_with(report), "{what}: {text}");
        let marked = text.lines().any(|line| line.trim() == RESEARCH_MARKER);
        assert_eq!(marked, ends, "{what}: {text}");
        assert_eq!(
            channel_has_marker(&events, RESEARCH_MARKER, 0),
            ends,
            "{what}: {text}"
        );
        assert_eq!(synthesis.usage.total(), tokens, "{what}");
    }
}

/// Which router turns end the run. Its thinking is no answer, and the finished
/// task's reply wins over the text that was streamed, which only stands in for
/// a reply the task does not carry. A turn that failed, was cancelled or was
/// cut short gave no whole answer, even if it had streamed DONE by then.
#[test]
fn only_a_whole_reply_is_the_routers_verdict() {
    use mur_agent_runtime::turn_ledger::{Action, MIME, Outcome, StopKind, TurnLedger, render};
    use serde_json::{Value, json};
    if std::env::var("MUR_TEST_SOCKETS").as_deref() != Ok("1") {
        eprintln!("skipping only_a_whole_reply_is_the_routers_verdict: set MUR_TEST_SOCKETS=1");
        return;
    }
    let ended = |state: &str, parts: Value| {
        let reply = json!({ "role": "agent", "parts": parts });
        json!({ "state": state, "messages": [reply] })
    };
    let said = |text: &str| ended("completed", json!([{ "kind": "text", "text": text }]));
    // A DONE as the runtime settles it: the card under the text, then the
    // ledger the card was made from.
    let settled = |outcome: Outcome, stop: StopKind| {
        let ledger = TurnLedger {
            actions: vec![Action {
                tool: "bash".into(),
                target: "make".into(),
                outcome,
                excerpt: None,
            }],
            stop,
            ..Default::default()
        };
        let card = render(&ledger);
        let task = ended(
            "completed",
            json!([
                { "kind": "text", "text": format!("DONE{card}") },
                { "kind": "data", "mimeType": MIME, "data": ledger },
            ]),
        );
        (card, task)
    };
    let (_, finished) = settled(Outcome::Ok, StopKind::EndTurn);
    let (job_card, job_running) = settled(Outcome::Running("j-1".into()), StopKind::EndTurn);
    let (_, tool_failed) = settled(Outcome::Failed("exit 1".into()), StopKind::EndTurn);
    let (_, tool_refused) = settled(Outcome::Denied("read".into()), StopKind::EndTurn);
    let (cut_card, cut_short) = settled(Outcome::Ok, StopKind::StreamInterrupted);
    let mut unknown_stop = finished.clone();
    unknown_stop["messages"][0]["parts"][1]["data"]["stop"] = json!("added_later");
    let mut odd_ledger = finished.clone();
    odd_ledger["messages"][0]["parts"][1]["data"]["output_tokens"] = json!("5");
    let mut no_stop = finished.clone();
    no_stop["messages"][0]["parts"][1]["data"] = json!({});
    // Without a ledger, the usage is what says that a reply was cut off.
    let mut truncated = said("DONE");
    truncated["usage"] = json!({ "truncated": true });
    // With one, the ledger decides: a model that was cut off, asked again and
    // then ended the turn itself has answered.
    let mut asked_again = finished.clone();
    asked_again["usage"] = json!({ "truncated": true });
    // Only the last message is the reply.
    let mut second_reply = cut_short.clone();
    let messages = second_reply["messages"].as_array_mut().unwrap();
    messages.push(finished["messages"][0].clone());
    let other_data = ended(
        "completed",
        json!([
            { "kind": "text", "text": "DONE" },
            { "kind": "data", "mimeType": "application/json", "data": { "stop": "sign" } },
        ]),
    );
    assert!(job_card.contains("to continue"), "fixture: {job_card}");
    // Only the ledger can tell this one apart, not the wording of the card.
    assert!(!cut_card.contains("continue"), "fixture: {cut_card}");

    // (thinking, streamed text, the finished task, is it done?)
    let cases = [
        ("DONE", "", said(""), false),
        ("Maybe CONTINUE?", "DONE", said("\n"), true),
        ("", "DONE", said("CONTINUE"), false),
        ("", "CONTINUE", said("DONE"), true),
        ("", "DONE", finished, true),
        ("", "DONE", job_running, false),
        ("", "DONE", tool_failed, false),
        ("", "DONE", tool_refused, false),
        ("", "DONE", cut_short, false),
        ("", "DONE", unknown_stop, false),
        ("", "DONE", odd_ledger, false),
        ("", "DONE", no_stop, false),
        ("", "DONE", truncated, false),
        ("", "DONE", other_data, true),
        ("", "DONE", asked_again, true),
        ("", "DONE", second_reply, true),
        ("", "DONE", ended("failed", json!([])), false),
        ("", "DONE", ended("cancelled", json!([])), false),
    ];
    let h = Home::new();
    let sock = h.path().join("r.sock");
    running_lock(h.path(), FLEET_ROUTER, &sock);
    let turns = cases.iter().cloned();
    serve_turns(&sock, turns.map(|(a, b, task, _)| (a, b, task)).collect());
    for case in cases {
        let done = synth::ask_router_done(h.path(), &fleet(Some(FLEET_ROUTER)), &[]).unwrap();
        assert_eq!(done, case.3, "{case:?}");
    }
}

/// A report that is cut off every time ends the run early and says so. A router
/// turn that fails in between wrote no report: the count goes on.
#[tokio::test]
async fn a_run_whose_report_is_always_cut_off_stops_early() {
    if std::env::var("MUR_TEST_SOCKETS").as_deref() != Ok("1") {
        eprintln!("skipping a_run_whose_report_is_always_cut_off: set MUR_TEST_SOCKETS=1");
        return;
    }
    let failed = serde_json::json!({ "state": "failed" });
    let cut = serde_json::json!({
        "state": "completed", "usage": { "truncated": true },
        "messages": [{ "role": "agent", "parts": [{ "kind": "text", "text": REPORT }] }],
    });
    for (turns, want) in [([&cut, &cut, &cut], 2), ([&cut, &failed, &cut], 3)] {
        let h = Home::new();
        serve_fleet(h.path(), REPORT);
        let sock = h.path().join("cut.sock");
        serve_turns(&sock, turns.map(|t| ("", "", t.clone())).into());
        running_lock(h.path(), FLEET_ROUTER, &sock);
        let limit = Some("30s".to_string());
        let run = run_guarded(h.path(), "dev", None, limit, None, None, None, None);
        let (stop, iterations, _) = run.await.unwrap();
        assert_eq!((stop, iterations), (LoopStop::ReportCutOff, want));
    }
}

/// A failed tool takes a DONE back, not a report: a marker run ends on a whole
/// report whatever the rest of its ledger says, or if that cannot be read.
#[tokio::test]
async fn a_whole_report_ends_a_marker_run_despite_a_failed_tool() {
    use mur_agent_runtime::turn_ledger::{Action, MIME, Outcome, TurnLedger};
    if std::env::var("MUR_TEST_SOCKETS").as_deref() != Ok("1") {
        eprintln!("skipping a_whole_report_ends_a_marker_run: set MUR_TEST_SOCKETS=1");
        return;
    }
    let failed_tool = serde_json::json!(TurnLedger {
        actions: vec![Action {
            tool: "bash".into(),
            target: "make".into(),
            outcome: Outcome::Failed("exit 1".into()),
            excerpt: None,
        }],
        ..Default::default()
    });
    let mut unreadable = failed_tool.clone();
    unreadable["output_tokens"] = serde_json::json!("5");
    for data in [failed_tool, unreadable] {
        let h = Home::new();
        serve_fleet(h.path(), REPORT);
        let sock = h.path().join("report.sock");
        let report = serde_json::json!({
            "state": "completed",
            "messages": [{ "role": "agent", "parts": [
                { "kind": "text", "text": REPORT },
                { "kind": "data", "mimeType": MIME, "data": data },
            ]}],
        });
        serve_turns(&sock, vec![("", "", report)]);
        running_lock(h.path(), FLEET_ROUTER, &sock);
        let limit = Some("30s".to_string());
        let run = run_guarded(h.path(), "dev", None, limit, None, None, None, None);
        let (stop, iterations, _) = run.await.unwrap();
        assert_eq!((stop, iterations), (LoopStop::Converged, 1), "{data}");
    }
}
