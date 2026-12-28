//! Pause/resume design §5.2 at the loop level: a pause requested while a
//! member's turn is in flight ends `LoopStop::Paused`, leaves the claimed job
//! `Running`, charges the spend, does not count the iteration, and writes the
//! checkpoint before returning.
//!
//! Needs a fake member on a unix socket, so it is gated behind
//! `MUR_TEST_SOCKETS=1` like the other socket tests.

use super::*;
use mur_common::fleet::{Fleet, FleetLoop, FleetStep};

#[cfg(unix)]
#[tokio::test]
async fn a_pause_during_an_iteration_checkpoints_and_leaves_the_job_running() {
    if std::env::var("MUR_TEST_SOCKETS").as_deref() != Ok("1") {
        eprintln!("skipping a_pause_during_an_iteration: set MUR_TEST_SOCKETS=1");
        return;
    }
    // The loop signs its notes under `MUR_CHANNEL_REQUIRE_SIG`; a test that
    // sets it concurrently would refuse them. Hold the env lock, unset.
    let mut _env = mur_common::test_env::EnvGuard::hold();
    _env.unset_var("MUR_CHANNEL_REQUIRE_SIG");
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    const MARKER: &str = "RESEARCH_DONE";
    const PAUSE_RUN: &str = "pause-run";
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_path_buf();
    let fleet = Fleet {
        name: "dev".into(),
        display_name: String::new(),
        goal: "research question".into(),
        router: None,
        members: vec!["member".into()],
        team_id: None,
        channel_id: "fleet-dev".into(),
        procedure: vec![FleetStep {
            id: "s1".into(),
            member: "member".into(),
            task: String::new(),
            depends_on: vec![],
            on_failure: Default::default(),
        }],
        rules: vec![],
        skills: vec![],
        loop_cfg: Some(FleetLoop {
            done_when: format!("marker:{MARKER}"),
            min_synthesis_chars: None,
            max_unsourced_reports: None,
            ..serde_yaml::from_str("{}").unwrap()
        }),
        parallel: None,
        hitl: None,
        requires_programs: vec![],
        limits: None,
        needs: vec![],
    };
    crate::cmd::fleet::store::save_fleet(&home, &fleet).unwrap();
    mur_channel::ChannelService::open(&home)
        .unwrap()
        .create_for_fleet(
            "dev",
            "mur",
            &["member".into()],
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();

    let job = crate::cmd::fleet::jobs::enqueue_job(&home, "dev", "the job", "cli").unwrap();

    // Fake member: does the work (writes the convergence marker into the
    // channel), then — while its turn is still "in flight" from the loop's
    // point of view — the operator engages the kill-switch, then it replies.
    // Before #2036 this iteration converged and the run was recorded done.
    let sock = home.join("m.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let agent_dir = home.join("agents").join("member");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("running.lock"),
        serde_json::json!({
            "schema": 1, "uuid": "u", "name": "member", "pid": 1, "ppid": 1,
            "started_at": "t", "binary_version": "test", "proto_version": mur_common::build::A2A_PROTO_VERSION,
            "transports": { "stdio": true, "unix_socket": sock.to_str().unwrap() },
            "card_digest": "d", "capabilities": [],
        })
        .to_string(),
    )
    .unwrap();
    let member_home = home.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { break };
            let mut w = conn.try_clone().unwrap();
            let mut line = String::new();
            if BufReader::new(conn).read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            if req["method"] == "channel/delegate" {
                mur_channel::ChannelService::open(&member_home)
                    .unwrap()
                    .append(
                        "fleet-dev",
                        ChannelActor::Agent {
                            id: "member".into(),
                        },
                        mur_common::channel::EventKind::Message,
                        serde_json::json!({ "text": format!("findings\n{MARKER}") }),
                        None,
                    )
                    .unwrap();
                // The operator pauses while the member's turn is in flight.
                std::fs::write(
                    crate::cmd::fleet::control::paused_path(&member_home, "dev"),
                    format!("run_id: {PAUSE_RUN}\nrequested_at: t\n"),
                )
                .unwrap();
            }
            let task = serde_json::json!({
                "id": req["params"]["task_id"],
                "status": { "state": "completed" },
                "messages": [{ "role": "agent", "parts": [{ "kind": "text", "text": format!("findings\n{MARKER}") }] }],
            });
            let reply = serde_json::json!({"jsonrpc":"2.0","id":req["id"],"result":task});
            let _ = writeln!(w, "{reply}");
        }
    });

    let (stop, iterations, spent) = run_guarded(
        &home,
        "dev",
        Some(3),
        None,
        None,
        Some(PAUSE_RUN.into()),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(stop, LoopStop::Paused, "a pause during the run ends Paused");
    assert_eq!(iterations, 0, "the unfinished iteration is not counted");
    assert!(spent >= 0.0);

    // The claimed job is still Running, under the per-iteration run id.
    let jobs = crate::cmd::fleet::jobs::list_jobs_raw(&home, "dev").unwrap();
    let held = jobs.iter().find(|j| j.id == job.id).expect("job exists");
    assert_eq!(held.status, mur_common::fleet::JobStatus::Running);
    assert_eq!(held.run_id.as_deref(), Some("pause-run-0"));

    // The checkpoint exists, names the job and the stored procedure.
    let cp = checkpoint::load(&home, "dev", PAUSE_RUN)
        .unwrap()
        .expect("checkpoint written before the loop returned");
    assert_eq!(cp.iteration, 0);
    assert_eq!(cp.iteration_run_id, "pause-run-0");
    assert_eq!(cp.job_id.as_deref(), Some(job.id.as_str()));
    assert!(
        !cp.procedure.is_empty(),
        "the planned procedure is stored whole"
    );

    // The run is Paused, not Stopped / Done; the progress record is unfinished.
    let rec = crate::run_status::store::load(&home, PAUSE_RUN)
        .unwrap()
        .expect("run recorded");
    assert_eq!(rec.state, crate::run_status::State::Paused);
    let (p, _) = crate::cmd::fleet::progress::load(&home, "dev").expect("progress written");
    assert!(p.finished_at.is_none(), "a paused run is not finished");
    assert!(p.paused_at.is_some());
    assert_eq!(p.outcome.as_deref(), Some("paused"));
    // #2068: the progress file, the summary line and the end line all name
    // the same iteration — the one in flight — and none calls it done.
    assert_eq!(
        p.iteration, 1,
        "a paused run records the iteration it is in"
    );
    let summary = crate::cmd::fleet::progress::iteration_paused_line(&p);
    assert!(summary.starts_with("iteration 1 paused:"), "{summary}");
    let end = super::loop_end_line("dev", stop, iterations, "$0.00");
    assert!(end.contains("paused in iteration 1 (0 completed)"), "{end}");

    // No terminal StateChange: the first reconcile must not cancel the job.
    let events = mur_channel::ChannelService::open(&home)
        .unwrap()
        .load_events("fleet-dev")
        .unwrap();
    assert_eq!(
        crate::cmd::fleet::jobs::any_run_terminal_status(&events),
        None,
        "a pause writes no terminal channel state"
    );
    let paused_notes = events
        .iter()
        .filter(|e| e.kind == mur_common::channel::EventKind::Note)
        .filter(|e| {
            matches!(
                pause_events::classify_note_payload(&e.payload),
                pause_events::NoteClassification::FleetRun(_)
            )
        })
        .count();
    assert_eq!(paused_notes, 1, "exactly one run_paused note");
}

/// Design §10 "Resume": the run paused above is continued under its original
/// run id, re-enters the same iteration with the stored procedure, keeps the
/// claimed job, converges, and records `run_resumed`.
#[cfg(unix)]
#[tokio::test]
async fn a_paused_run_resumes_under_its_run_id_and_finishes() {
    if std::env::var("MUR_TEST_SOCKETS").as_deref() != Ok("1") {
        eprintln!("skipping a_paused_run_resumes: set MUR_TEST_SOCKETS=1");
        return;
    }
    // The loop signs its notes under `MUR_CHANNEL_REQUIRE_SIG`; a test that
    // sets it concurrently would refuse them. Hold the env lock, unset.
    let mut _env = mur_common::test_env::EnvGuard::hold();
    _env.unset_var("MUR_CHANNEL_REQUIRE_SIG");
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MARKER: &str = "RESEARCH_DONE";
    const RUN: &str = "resume-run";
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_path_buf();
    let fleet = Fleet {
        name: "dev".into(),
        display_name: String::new(),
        goal: "research question".into(),
        router: None,
        members: vec!["member".into()],
        team_id: None,
        channel_id: "fleet-dev".into(),
        procedure: vec![FleetStep {
            id: "s1".into(),
            member: "member".into(),
            task: String::new(),
            depends_on: vec![],
            on_failure: Default::default(),
        }],
        rules: vec![],
        skills: vec![],
        loop_cfg: Some(FleetLoop {
            done_when: format!("marker:{MARKER}"),
            min_synthesis_chars: None,
            max_unsourced_reports: None,
            ..serde_yaml::from_str("{}").unwrap()
        }),
        parallel: None,
        hitl: None,
        requires_programs: vec![],
        limits: None,
        needs: vec![],
    };
    crate::cmd::fleet::store::save_fleet(&home, &fleet).unwrap();
    mur_channel::ChannelService::open(&home)
        .unwrap()
        .create_for_fleet(
            "dev",
            "mur",
            &["member".into()],
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();
    let job = crate::cmd::fleet::jobs::enqueue_job(&home, "dev", "the job", "cli").unwrap();
    let other = crate::cmd::fleet::jobs::enqueue_job(&home, "dev", "later job", "cli").unwrap();

    // Fake member: the first turn is held open until the pause cancels it —
    // a turn that completed would be recorded done and skipped on resume —
    // and the second (the resumed run) completes and writes the marker.
    let sock = home.join("m.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let agent_dir = home.join("agents").join("member");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("running.lock"),
        serde_json::json!({
            "schema": 1, "uuid": "u", "name": "member", "pid": 1, "ppid": 1,
            "started_at": "t", "binary_version": "test", "proto_version": mur_common::build::A2A_PROTO_VERSION,
            "transports": { "stdio": true, "unix_socket": sock.to_str().unwrap() },
            "card_digest": "d", "capabilities": [],
        })
        .to_string(),
    )
    .unwrap();
    let turns = std::sync::Arc::new(AtomicUsize::new(0));
    let cancelled = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let seen = turns.clone();
    let member_home = home.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { break };
            let (seen, member_home, cancelled) =
                (seen.clone(), member_home.clone(), cancelled.clone());
            std::thread::spawn(move || {
                let mut w = conn.try_clone().unwrap();
                let mut line = String::new();
                if BufReader::new(conn).read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                let (lock, cv) = &*cancelled;
                let mut state = "completed";
                if req["method"] == "tasks/cancel" {
                    *lock.lock().unwrap() = true;
                    cv.notify_all();
                } else if req["method"] == "channel/delegate" {
                    let n = seen.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // `--now`: a plain pause waits for the turn, and this
                        // turn is held open until a cancel reaches it.
                        std::fs::write(
                            crate::cmd::fleet::control::paused_path(&member_home, "dev"),
                            format!(
                                "run_id: {RUN}\nmode: {}\nrequested_at: t\n",
                                crate::cmd::fleet::control::PAUSE_NOW_MODE
                            ),
                        )
                        .unwrap();
                        let g = lock.lock().unwrap();
                        let _ = cv
                            .wait_timeout_while(g, std::time::Duration::from_secs(20), |c| !*c)
                            .unwrap();
                        state = "canceled";
                    } else {
                        mur_channel::ChannelService::open(&member_home)
                            .unwrap()
                            .append(
                                "fleet-dev",
                                ChannelActor::Agent {
                                    id: "member".into(),
                                },
                                mur_common::channel::EventKind::Message,
                                serde_json::json!({ "text": format!("findings\n{MARKER}") }),
                                None,
                            )
                            .unwrap();
                    }
                }
                let task = serde_json::json!({
                    "id": req["params"]["task_id"],
                    "status": { "state": state },
                    "messages": [{ "role": "agent", "parts": [{ "kind": "text", "text": "findings" }] }],
                });
                let reply = serde_json::json!({"jsonrpc":"2.0","id":req["id"],"result":task});
                let _ = writeln!(w, "{reply}");
            });
        }
    });

    let (stop, _, _) = run_guarded(&home, "dev", None, None, None, Some(RUN.into()), None, None)
        .await
        .unwrap();
    assert_eq!(stop, LoopStop::Paused);

    // A fresh run over the paused one is refused.
    let err = run_guarded(&home, "dev", None, None, None, None, None, None)
        .await
        .unwrap_err();
    assert!(format!("{err}").contains("has a paused run"), "{err}");

    let cp = resume::admit(&home, "dev").expect("resumable");
    let from = resume::resume_from(&cp, None, true).unwrap();
    let (stop, iterations, _) = run_guarded_from(&home, "dev", None, None, Some(from))
        .await
        .unwrap();
    assert_eq!(stop, LoopStop::Converged, "the resumed run finishes");
    assert_eq!(iterations, 1, "the paused iteration is counted once");
    assert_eq!(turns.load(Ordering::SeqCst), 2, "one dispatch per run");

    // Same run, now done; nothing left to resume.
    let rec = crate::run_status::store::load(&home, RUN).unwrap().unwrap();
    assert_eq!(rec.state, crate::run_status::State::Done);
    assert!(checkpoint::load(&home, "dev", RUN).unwrap().is_none());
    assert!(!crate::cmd::fleet::control::paused_path(&home, "dev").exists());

    // The claimed job finished; the later one was never claimed by the
    // re-entered iteration.
    let jobs = crate::cmd::fleet::jobs::list_jobs_raw(&home, "dev").unwrap();
    let j = jobs.iter().find(|j| j.id == job.id).unwrap();
    assert_eq!(j.status, mur_common::fleet::JobStatus::Done);
    assert_eq!(j.run_id.as_deref(), Some("resume-run-0"));
    let o = jobs.iter().find(|j| j.id == other.id).unwrap();
    assert_eq!(o.status, mur_common::fleet::JobStatus::Queued);

    let events = mur_channel::ChannelService::open(&home)
        .unwrap()
        .load_events("fleet-dev")
        .unwrap();
    let resumed = events
        .iter()
        .filter(|e| {
            matches!(
                pause_events::classify_note_payload(&e.payload),
                pause_events::NoteClassification::FleetRun(pause_events::FleetRunEnvelope {
                    payload: pause_events::FleetRunPayload::RunResumed { .. },
                    ..
                })
            )
        })
        .count();
    assert_eq!(resumed, 1, "exactly one run_resumed note");
}

/// #2068: only a pause changes the end line; every other stop keeps the
/// "stopped after N iteration(s)" form scripts and docs already quote.
#[test]
fn only_a_pause_rewords_the_loop_end_line() {
    let end = super::loop_end_line("dev", LoopStop::Stopped, 2, "$0.10");
    assert_eq!(
        end,
        "fleet 'dev' loop stopped after 2 iteration(s), cost $0.10: Stopped"
    );
    let paused = super::loop_end_line("dev", LoopStop::Paused, 2, "$0.10");
    assert_eq!(
        paused,
        "fleet 'dev' paused in iteration 3 (2 completed), cost $0.10"
    );
}

/// #2068, the between-iterations boundary (guarded.rs, the `is_paused` check
/// at the top of the loop): a pause that lands after iteration 1 completed
/// records iteration 2 as the one it is in, stores no procedure, and the
/// resume re-plans and runs exactly that iteration.
#[cfg(unix)]
#[tokio::test]
async fn a_pause_between_iterations_names_the_next_one_and_resumes_there() {
    if std::env::var("MUR_TEST_SOCKETS").as_deref() != Ok("1") {
        eprintln!("skipping a_pause_between_iterations: set MUR_TEST_SOCKETS=1");
        return;
    }
    // The loop signs its notes under `MUR_CHANNEL_REQUIRE_SIG`; a test that
    // sets it concurrently would refuse them. Hold the env lock, unset.
    let mut _env = mur_common::test_env::EnvGuard::hold();
    _env.unset_var("MUR_CHANNEL_REQUIRE_SIG");
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const RUN: &str = "between-run";
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_path_buf();
    // Router-judged convergence: the done ask after each completed iteration
    // is the seam where the operator's pause lands between iterations.
    let fleet = Fleet {
        name: "dev".into(),
        display_name: String::new(),
        goal: "research question".into(),
        router: None,
        members: vec!["member".into()],
        team_id: None,
        channel_id: "fleet-dev".into(),
        procedure: vec![FleetStep {
            id: "s1".into(),
            member: "member".into(),
            task: String::new(),
            depends_on: vec![],
            on_failure: Default::default(),
        }],
        rules: vec![],
        skills: vec![],
        loop_cfg: Some(FleetLoop {
            done_when: "the router says so".into(),
            min_synthesis_chars: None,
            max_unsourced_reports: None,
            ..serde_yaml::from_str("{}").unwrap()
        }),
        parallel: None,
        hitl: None,
        requires_programs: vec![],
        limits: None,
        needs: vec![],
    };
    crate::cmd::fleet::store::save_fleet(&home, &fleet).unwrap();
    mur_channel::ChannelService::open(&home)
        .unwrap()
        .create_for_fleet(
            "dev",
            "mur",
            &["member".into()],
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();

    // One fake socket answers as both the member and the router (`mur`).
    let sock = home.join("m.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    for agent in ["member", "mur"] {
        let dir = home.join("agents").join(agent);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("running.lock"),
            serde_json::json!({
                "schema": 1, "uuid": "u", "name": agent, "pid": 1, "ppid": 1,
                "started_at": "t", "binary_version": "test", "proto_version": mur_common::build::A2A_PROTO_VERSION,
                "transports": { "stdio": true, "unix_socket": sock.to_str().unwrap() },
                "card_digest": "d", "capabilities": [],
            })
            .to_string(),
        )
        .unwrap();
    }
    let turns = std::sync::Arc::new(AtomicUsize::new(0));
    let asks = std::sync::Arc::new(AtomicUsize::new(0));
    let (seen_turns, seen_asks) = (turns.clone(), asks.clone());
    let member_home = home.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { break };
            let mut w = conn.try_clone().unwrap();
            let mut line = String::new();
            if BufReader::new(conn).read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            if req["method"] == "channel/delegate" {
                seen_turns.fetch_add(1, Ordering::SeqCst);
            } else if req["method"] == "message/send" {
                // The router's done ask. First run: the operator pauses while
                // it is being asked, and the router says nothing conclusive.
                // Resumed run: the router says DONE.
                if seen_asks.fetch_add(1, Ordering::SeqCst) == 0 {
                    std::fs::write(
                        crate::cmd::fleet::control::paused_path(&member_home, "dev"),
                        format!("run_id: {RUN}\nrequested_at: t\n"),
                    )
                    .unwrap();
                } else {
                    let delta = serde_json::json!({
                        "jsonrpc": "2.0", "method": "message/delta",
                        "params": { "text": "DONE" },
                    });
                    let _ = writeln!(w, "{delta}");
                }
            }
            let task = serde_json::json!({
                "id": req["params"]["task_id"],
                "status": { "state": "completed" },
                "messages": [{ "role": "agent", "parts": [{ "kind": "text", "text": "findings" }] }],
            });
            let reply = serde_json::json!({"jsonrpc":"2.0","id":req["id"],"result":task});
            let _ = writeln!(w, "{reply}");
        }
    });

    let (stop, iterations, _) = run_guarded(
        &home,
        "dev",
        Some(5),
        None,
        None,
        Some(RUN.into()),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(stop, LoopStop::Paused, "the pause is taken at the loop top");
    assert_eq!(iterations, 1, "iteration 1 completed before the pause");
    assert_eq!(
        turns.load(Ordering::SeqCst),
        1,
        "iteration 2 never dispatched"
    );

    // Checkpoint: re-enter iteration index 1, nothing in flight to replay.
    let cp = checkpoint::load(&home, "dev", RUN)
        .unwrap()
        .expect("checkpoint written at the boundary");
    assert_eq!(cp.iteration, 1);
    assert_eq!(cp.iteration_run_id, format!("{RUN}-1"));
    assert!(
        cp.procedure.is_empty(),
        "a boundary pause stores no procedure"
    );
    assert!(cp.job_id.is_none());

    // Progress, end line: both name iteration 2, the one the run is in.
    let (p, _) = crate::cmd::fleet::progress::load(&home, "dev").expect("progress written");
    assert_eq!(p.outcome.as_deref(), Some("paused"));
    assert!(p.finished_at.is_none());
    assert_eq!(p.iteration, 2, "the next iteration, 1-based");
    let end = super::loop_end_line("dev", stop, iterations, "$0.00");
    assert!(end.contains("paused in iteration 2 (1 completed)"), "{end}");

    // Resume re-plans the empty procedure and runs exactly iteration 2.
    let cp = resume::admit(&home, "dev").expect("resumable");
    let from = resume::resume_from(&cp, None, true).unwrap();
    assert_eq!(from.iteration, 1);
    let (stop, iterations, _) = run_guarded_from(&home, "dev", None, None, Some(from))
        .await
        .unwrap();
    assert_eq!(stop, LoopStop::Converged);
    assert_eq!(iterations, 2, "no iteration counted twice or skipped");
    assert_eq!(
        turns.load(Ordering::SeqCst),
        2,
        "one dispatch per iteration"
    );
    let rec = crate::run_status::store::load(&home, RUN).unwrap().unwrap();
    assert_eq!(rec.state, crate::run_status::State::Done);
    let (p, _) = crate::cmd::fleet::progress::load(&home, "dev").unwrap();
    assert_eq!(
        p.iteration, 2,
        "a finished run records completed iterations"
    );
}

/// #2068, a pause before the first iteration: nothing completed, so the run
/// is in iteration 1 — never "iteration 0". A fresh run has no seam to plant
/// the sentinel before its loop (a pre-written one is a crash leftover and is
/// removed, design §8.5), so this pins the shared formatting directly.
#[test]
fn a_pause_before_the_first_iteration_reads_iteration_one() {
    assert_eq!(super::progress_iteration(LoopStop::Paused, 0), 1);
    assert_eq!(super::progress_iteration(LoopStop::Stopped, 0), 0);
    let end = super::loop_end_line("dev", LoopStop::Paused, 0, "$0.00");
    assert_eq!(
        end,
        "fleet 'dev' paused in iteration 1 (0 completed), cost $0.00"
    );
}
