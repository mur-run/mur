use super::*;
// Only the process-spawning tests use these, and all of them are unix-only.
#[cfg(unix)]
use std::time::Duration;
#[cfg(unix)]
use tokio::sync::{mpsc, oneshot};

/// Drive a command to completion, collecting every streamed chunk.
#[cfg(unix)]
async fn drive(cmd: &str) -> (String, ShellEnd) {
    let (tx, mut rx) = mpsc::channel(256);
    let (_c_tx, c_rx) = oneshot::channel();
    let waiter = spawn(cmd, None).await.expect("spawn");
    let end = run(waiter, 1, tx, c_rx, None).await;
    let mut text = String::new();
    while let Ok(m) = rx.try_recv() {
        if let StreamMsg::ShellOutput { chunk, .. } = m {
            text.push_str(&chunk);
        }
    }
    (text, end)
}

/// Drive a command spawned with an explicit terminal size.
#[cfg(unix)]
async fn drive_sized(cmd: &str, size: Option<TermSize>) -> String {
    let (tx, mut rx) = mpsc::channel(256);
    let (_c_tx, c_rx) = oneshot::channel();
    let waiter = spawn(cmd, size).await.expect("spawn");
    run(waiter, 1, tx, c_rx, None).await;
    let mut text = String::new();
    while let Ok(m) = rx.try_recv() {
        if let StreamMsg::ShellOutput { chunk, .. } = m {
            text.push_str(&chunk);
        }
    }
    text
}

/// #2427: a starved pump's pending output survives the grace elapsing.
#[tokio::test]
async fn drain_past_its_deadline_still_collects_pending_output() {
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<String>(4);
    tokio::spawn(async move {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let _ = out_tx.send("137 x 41\n".into()).await;
    });
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let complete = drain(&mut out_rx, &tx, 1, tokio::time::Instant::now(), None).await;
    assert!(complete, "EOF was reached, so no incomplete note");
    match rx.try_recv() {
        Ok(StreamMsg::ShellOutput { chunk, .. }) => assert_eq!(chunk, "137 x 41\n"),
        _ => panic!("pending output was dropped"),
    }
}

/// Bounded: a pipe that never closes still ends the drain.
#[tokio::test]
async fn drain_gives_up_on_a_pipe_that_stays_open() {
    let (_held, mut out_rx) = tokio::sync::mpsc::channel::<String>(4);
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    assert!(!drain(&mut out_rx, &tx, 1, tokio::time::Instant::now(), None).await);
}

/// #2032: a supplied size reaches the child as `COLUMNS`/`LINES`.
#[cfg(unix)]
#[tokio::test]
async fn spawn_exports_the_supplied_terminal_size() {
    let size = TermSize {
        cols: 137,
        rows: 41,
    };
    let text = drive_sized("echo \"$COLUMNS x $LINES\"", Some(size)).await;
    assert!(text.contains("137 x 41"), "{text}");
}

/// The shell leads its own session: no controlling terminal for zsh to
/// read a window size from, and still its own group so `killpg` reaches it.
#[cfg(unix)]
#[tokio::test]
async fn spawn_detaches_the_child_from_the_terminal() {
    let mut waiter = spawn("sleep 5", None).await.expect("spawn");
    let owned = waiter.claim();
    let pid = owned.pid();
    // SAFETY: plain queries on a pid we own and have not reaped.
    let (sid, pgid) = unsafe {
        (
            libc::getsid(pid as libc::pid_t),
            libc::getpgid(pid as libc::pid_t),
        )
    };
    // The whole group, as the quit path does: `kill()` would orphan `sleep`.
    signal_group(owned, SIGKILL_NUM);
    let _ = waiter.child_mut().wait().await;
    // Reaped here, not through `Waiter::wait`: release the claim the way the
    // waiter would so a recycled pid is not left owned for parallel tests
    // (#2851). (Dropping `waiter` would do the same.)
    super::owned::release(owned);
    assert_eq!(sid, pid as libc::pid_t, "session leader");
    assert_eq!(pgid, pid as libc::pid_t, "group leader");
}

/// A `COLUMNS=… cmd` assignment inside the command still beats ours.
#[cfg(unix)]
#[tokio::test]
async fn an_explicit_assignment_in_the_command_wins() {
    let size = TermSize {
        cols: 137,
        rows: 41,
    };
    let text = drive_sized("COLUMNS=99 sh -c 'echo $COLUMNS'", Some(size)).await;
    assert!(text.contains("99") && !text.contains("137"), "{text}");
}

/// With no size known we export nothing of our own: what the child's
/// environment holds for `COLUMNS` is exactly what the parent's does.
/// (`printenv`, not `$COLUMNS`: zsh invents an 80 for the latter.)
#[cfg(unix)]
#[tokio::test]
async fn no_size_exports_nothing() {
    let parent = std::env::var("COLUMNS").unwrap_or_default();
    let text = drive_sized("printenv COLUMNS; true", None).await;
    assert_eq!(text.trim(), parent, "{text}");
}

/// stdin stays null and the streams stay pipes: no PTY is introduced.
#[cfg(unix)]
#[tokio::test]
async fn sizing_does_not_give_the_child_a_tty() {
    let size = TermSize {
        cols: 100,
        rows: 30,
    };
    let text = drive_sized(
        "[ -t 0 ] && echo tty0; [ -t 1 ] && echo tty1; echo done",
        Some(size),
    )
    .await;
    assert!(text.contains("done") && !text.contains("tty"), "{text}");
}

#[cfg(unix)]
#[tokio::test]
async fn streams_output_and_reports_exit() {
    let (text, end) = drive("echo hi; echo err >&2; exit 3").await;
    assert!(text.contains("hi"), "{text}");
    assert!(text.contains("err"), "{text}");
    assert_eq!(end, ShellEnd::Exited(3));
}

/// Test 1 — D1: a command that outlives the deleted 30 s ceiling still
/// finishes on its own terms.
#[cfg(unix)]
#[tokio::test]
async fn no_clock_ends_a_slow_command() {
    let t0 = std::time::Instant::now();
    let (text, end) = drive("sleep 1.5; echo late").await;
    assert!(t0.elapsed() >= Duration::from_millis(1400));
    assert!(text.contains("late"), "{text}");
    assert_eq!(end, ShellEnd::Exited(0));
}

/// Test 2 — D2: output arrives BEFORE the command ends. The assertion
/// that separates streaming from buffering.
#[cfg(unix)]
#[tokio::test]
async fn output_arrives_before_the_command_ends() {
    let (tx, mut rx) = mpsc::channel(256);
    let (_c_tx, c_rx) = oneshot::channel();
    let waiter = spawn("echo one; sleep 0.6; echo two", None)
        .await
        .expect("spawn");
    let task = tokio::spawn(run(waiter, 1, tx, c_rx, None));
    let first = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("a chunk before the command finished")
        .expect("channel open");
    assert!(
        !task.is_finished(),
        "the command already ended: not streaming"
    );
    match first {
        StreamMsg::ShellOutput { chunk, .. } => assert!(chunk.contains("one"), "{chunk}"),
        other => panic!("expected ShellOutput, got {other:?}"),
    }
    assert_eq!(task.await.unwrap(), ShellEnd::Exited(0));
}

/// Test 14 — D9: the last chunk always precedes the end. Here the
/// command writes immediately before exiting, the case where a naive
/// implementation finalises on child-exit and loses it.
#[cfg(unix)]
#[tokio::test]
async fn the_last_chunk_is_forwarded_before_run_returns() {
    let (tx, mut rx) = mpsc::channel(256);
    let (_c_tx, c_rx) = oneshot::channel();
    let waiter = spawn("echo FINAL", None).await.expect("spawn");
    let end = run(waiter, 1, tx, c_rx, None).await;
    assert_eq!(end, ShellEnd::Exited(0));
    // `run` has returned: everything it will ever send is already queued,
    // so a `ShellDone` sent now cannot overtake it on this channel.
    let mut text = String::new();
    while let Ok(StreamMsg::ShellOutput { chunk, .. }) = rx.try_recv() {
        text.push_str(&chunk);
    }
    assert!(text.contains("FINAL"), "{text}");
}

#[cfg(unix)]
#[tokio::test]
async fn argv_spawn_does_not_interpret_shell_syntax() {
    let waiter = spawn_argv(
        std::path::Path::new("/bin/echo"),
        &["$(printf injected)".to_string()],
        &[],
    )
    .await
    .expect("spawn argv");
    let (tx, mut rx) = mpsc::channel(16);
    let (_cancel_tx, cancel_rx) = oneshot::channel();
    let end = run(waiter, 1, tx, cancel_rx, None).await;
    assert_eq!(end, ShellEnd::Exited(0));
    let mut output = String::new();
    while let Ok(StreamMsg::ShellOutput { chunk, .. }) = rx.try_recv() {
        output.push_str(&chunk);
    }
    assert_eq!(output.trim(), "$(printf injected)");
}

/// Tests 3 + 4 — D5: cancel kills the whole group (the grandchild dies,
/// not just the shell) and returns promptly, not after the 60 s sleep.
#[cfg(unix)]
#[tokio::test]
async fn cancel_kills_the_group_promptly() {
    let (tx, mut rx) = mpsc::channel(256);
    let (c_tx, c_rx) = oneshot::channel();
    let waiter = spawn("sleep 60 & echo $!; wait", None)
        .await
        .expect("spawn");
    let task = tokio::spawn(run(waiter, 1, tx, c_rx, None));
    let chunk = loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("grandchild pid line")
            .expect("channel open")
        {
            StreamMsg::ShellOutput { chunk, .. } if !chunk.trim().is_empty() => break chunk,
            _ => continue,
        }
    };
    let grandchild: u32 = chunk.trim().parse().expect("a pid on stdout");
    assert!(alive(grandchild), "grandchild should be running");

    let t0 = std::time::Instant::now();
    c_tx.send(()).unwrap();
    let end = tokio::time::timeout(KILL_GRACE * 3, task)
        .await
        .expect("cancel returned promptly, not after the 60s sleep")
        .unwrap();
    assert_eq!(end, ShellEnd::Cancelled);
    assert!(t0.elapsed() < KILL_GRACE * 3);

    let deadline = std::time::Instant::now() + KILL_GRACE + Duration::from_secs(1);
    while std::time::Instant::now() < deadline && alive(grandchild) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        !alive(grandchild),
        "grandchild {grandchild} outlived the cancel"
    );
}

/// Test 9 — a multi-byte character split across two reads is decoded
/// once, not as two replacement characters.
#[cfg(unix)]
#[tokio::test]
async fn utf8_split_across_reads_survives() {
    let (text, _) = drive("printf '\\xe2'; sleep 0.3; printf '\\x9c\\x93'").await;
    assert_eq!(text, "✓", "got {text:?}");
}

/// Test 10 — D10: each ending writes its own card tail, and only a
/// cancelled run is withheld from the agent.
#[test]
fn every_end_has_its_own_tail_and_routing() {
    assert_eq!(ShellEnd::Exited(0).card_tail(), None);
    assert_eq!(ShellEnd::Exited(2).card_tail().unwrap(), "[exit 2]");
    assert_eq!(
        ShellEnd::Signaled(Some(9)).card_tail().unwrap(),
        "[killed by signal 9]"
    );
    assert_eq!(
        ShellEnd::Signaled(None).card_tail().unwrap(),
        "[killed by a signal]"
    );
    assert_eq!(ShellEnd::Cancelled.card_tail().unwrap(), "[cancelled]");
    assert_eq!(
        ShellEnd::SpawnFailed("nope".into()).card_tail().unwrap(),
        "[failed to run: nope]"
    );
    assert_eq!(
        ShellEnd::Unconfirmed {
            kill: GroupKill::Done
        }
        .card_tail()
        .unwrap(),
        "[exit status unknown; process group signalled or already gone]"
    );
    assert_eq!(
        ShellEnd::Unconfirmed {
            kill: GroupKill::Denied
        }
        .card_tail()
        .unwrap(),
        "[exit status unknown; process group could not be killed and may still be running]"
    );
    assert_eq!(
        ShellEnd::Unconfirmed {
            kill: GroupKill::NotOurs
        }
        .card_tail()
        .unwrap(),
        "[exit status unknown; process was reaped elsewhere, so its group was not signalled and may still be running]"
    );
    for e in [
        ShellEnd::Exited(0),
        ShellEnd::Exited(1),
        ShellEnd::Signaled(Some(9)),
        ShellEnd::SpawnFailed("nope".into()),
        ShellEnd::Unconfirmed {
            kill: GroupKill::Done,
        },
        ShellEnd::Unconfirmed {
            kill: GroupKill::Denied,
        },
    ] {
        assert!(e.reaches_agent(), "{e:?}");
    }
    assert!(!ShellEnd::Cancelled.reaches_agent());
}

/// #3027: only the reaper's own give-up reads as unconfirmed. Any other
/// failed wait is unknown, with its error, and never names a signal (#3082).
#[test]
fn an_ordinary_wait_error_is_not_unconfirmed() {
    for e in [
        std::io::Error::other("injected wait failure"),
        std::io::Error::from_raw_os_error(5),
    ] {
        let why = e.to_string();
        let end = end_of_wait(Err(e));
        assert_eq!(end, ShellEnd::Unknown(Some(why.clone())));
        let tail = end.card_tail().expect("a tail");
        assert_eq!(tail, format!("[exit status unknown: {why}]"));
        assert!(end.reaches_agent());
    }
}

/// Test 8 — D6 + §1.4: the cap keeps the TAIL, leads with the marker, and
/// the marker is INSIDE the budget. The old version returned `max` bytes
/// plus 19, so "the block is <= SHELL_MAX_BYTES" was false by a marker.
#[test]
fn cap_tail_keeps_the_end_within_the_budget() {
    let text = format!("{}\n[exit 1]", "x".repeat(100));
    let out = cap_tail(&text, 40);
    assert!(out.starts_with(TRUNCATED), "{out}");
    assert!(out.ends_with("[exit 1]"), "{out}");
    assert!(out.len() <= 40, "busted the cap: {} > 40", out.len());
    assert_eq!(cap_tail("short", 40), "short");
}

/// Boundary: a cap with no room for the marker still honours the cap,
/// by dropping the marker rather than the promise.
#[test]
fn cap_tail_below_the_marker_length_still_fits() {
    let text = "y".repeat(100);
    for max in [1usize, 5, TRUNCATED.len(), TRUNCATED.len() + 1] {
        let out = cap_tail(&text, max);
        assert!(out.len() <= max, "max={max}: {} bytes", out.len());
    }
}

/// A multi-byte tail is never split: the result stays valid UTF-8 and
/// still fits.
#[test]
fn cap_tail_never_splits_a_character() {
    let text = "✓".repeat(50); // 3 bytes each
    for max in 20..40 {
        let out = cap_tail(&text, max);
        assert!(out.len() <= max, "max={max}");
        assert!(
            out.strip_prefix(TRUNCATED)
                .unwrap_or(&out)
                .chars()
                .all(|c| c == '✓')
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn run_mirrors_every_chunk_into_the_spool() {
    let d = tempfile::tempdir().unwrap();
    let spool = super::super::spool::Spool::create(d.path(), 9).unwrap();
    let path = spool.path().to_path_buf();
    let waiter = spawn("printf 'one\\n'; printf 'two\\n' >&2", None)
        .await
        .unwrap();
    let (tx, mut rx) = mpsc::channel(64);
    let (_c, cr) = oneshot::channel();
    let end = run(waiter, 9, tx, cr, Some(spool)).await;
    assert_eq!(end, ShellEnd::Exited(0));
    while rx.try_recv().is_ok() {}
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains("one") && text.contains("two"), "{text}");
}

/// Only exit 0 is trusted; every other `taskkill` outcome counts as gone
/// only when `tasklist` definitely no longer lists the pid (#2826).
#[test]
fn taskkill_trusts_exit_zero_and_otherwise_asks_whether_the_pid_is_listed() {
    let never = || -> Option<bool> { panic!("exit 0 needs no second look") };
    assert!(taskkill_outcome(Some(0), never));
    // 128 ("not found") and 1 (e.g. access denied) alike: the listing decides.
    for code in [Some(128), Some(1), Some(255), None] {
        assert!(taskkill_outcome(code, || Some(false)), "{code:?}: gone");
        assert!(
            !taskkill_outcome(code, || Some(true)),
            "{code:?}: still listed"
        );
        assert!(
            !taskkill_outcome(code, || None),
            "{code:?}: unsure keeps retry"
        );
    }
}

#[test]
fn tasklist_lists_matches_the_pid_field_only() {
    let table = "\"System\",\"4\",\"Services\",\"0\",\"144 K\"\r\n\
                 \"ping.exe\",\"1234\",\"Console\",\"1\",\"4,560 K\"\r\n";
    assert_eq!(tasklist_lists(table, 1234), Some(true));
    assert_eq!(tasklist_lists(table, 123), Some(false), "no prefix match");
    assert_eq!(
        tasklist_lists(table, 1),
        Some(false),
        "session is not the pid"
    );
}

/// Only a readable table proves absence; anything else keeps retry armed.
#[test]
fn tasklist_output_it_cannot_read_is_unsure() {
    let unsure = [
        "",
        "\r\n",
        "INFO: No tasks are running which match the specified criteria.\r\n",
        "\"ping.exe\",\"12",                                   // truncated
        "\"ping.exe\",\"x\",\"Console\",\"1\",\"4 K\"\r\n",    // pid not a number
        "\"ping.exe\",\"1234\"\r\n",                           // too few fields
        "Image Name,PID,Session\r\nping.exe,1234,Console\r\n", // other format
    ];
    for out in unsure {
        assert_eq!(tasklist_lists(out, 1234), None, "{out:?}");
        assert!(
            !taskkill_outcome(Some(128), || tasklist_lists(out, 1234)),
            "{out:?} must not disarm"
        );
    }
}

/// One good row proves the output is readable, not that it is whole: a
/// truncated row or stray text beside it still keeps retry armed (#2826).
#[test]
fn a_good_row_does_not_excuse_a_bad_line_beside_it() {
    let good = "\"System\",\"4\",\"Services\",\"0\",\"144 K\"\r\n";
    let mixed = [
        format!("{good}\"ping.exe\",\"12"),
        format!("{good}INFO: output truncated\r\n"),
        format!("INFO: header\r\n{good}"),
        format!("{good}\"ping.exe\",\"1234\"\r\n"),
    ];
    for out in &mixed {
        assert_eq!(tasklist_lists(out, 1234), None, "{out:?}");
        assert!(
            !taskkill_outcome(Some(128), || tasklist_lists(out, 1234)),
            "{out:?} must not disarm"
        );
    }
    // Blank lines are not damage: a clean table with them still proves "gone".
    let spaced = format!("\r\n{good}\r\n");
    assert_eq!(tasklist_lists(&spaced, 1234), Some(false));
}

/// A row only counts once it is valid quoted CSV: a lone inner quote or text
/// after a closing quote is garbage, not proof of absence (#2826).
#[test]
fn a_row_with_broken_quoting_is_unsure() {
    let broken = [
        "\"System\",\"4\",\"Services\",\"0\",\"144 K\"junk\"\r\n", // lone inner quote
        "\"System\",\"4\",\"Services\",\"0\",\"144 K\"junk\r\n",   // text after close
        "\"System\",\"4\",\"Services\",0,\"144 K\"\r\n",           // unquoted field
        "\"System\",\"4\",\"Services\",\"0\",\"144 K\",\r\n",      // trailing comma
        "\"System\",\"4\" ,\"Services\",\"0\",\"144 K\"\r\n",      // space before comma
    ];
    for out in broken {
        assert_eq!(tasklist_lists(out, 1234), None, "{out:?}");
        assert!(
            !taskkill_outcome(Some(128), || tasklist_lists(out, 1234)),
            "{out:?} must not disarm"
        );
    }
    // A properly doubled quote is valid CSV and still reads as a table.
    let escaped = "\"say \"\"hi\"\".exe\",\"4\",\"Services\",\"0\",\"144 K\"\r\n";
    assert_eq!(tasklist_lists(escaped, 1234), Some(false));
    assert_eq!(tasklist_lists(escaped, 4), Some(true));
}

/// The strict parser must still accept every valid quoted-CSV shape tasklist
/// can emit: empty fields, commas and escaped quotes inside a field (#2826).
#[test]
fn strict_csv_accepts_valid_quoting() {
    let cases: [(&str, &[&str]); 5] = [
        (r#""a","","c""#, &["a", "", "c"]),
        (r#""","","""#, &["", "", ""]),
        (r#""a,b.exe","4""#, &["a,b.exe", "4"]),
        (r#""ends ""q""","4""#, &["ends \"q\"", "4"]),
        (r#""""","4""#, &["\"", "4"]),
    ];
    for (row, want) in cases {
        let got = quoted_csv_fields(row).expect(row);
        assert_eq!(got, want, "{row:?}");
    }
    // The same shapes inside a full tasklist table still read as a table.
    let table = concat!(
        "\"a,b.exe\",\"4\",\"Services\",\"0\",\"1,024 K\"\r\n",
        "\"ends \"\"q\"\"\",\"8\",\"\",\"0\",\"N/A\"\r\n",
    );
    assert_eq!(tasklist_lists(table, 1234), Some(false));
    assert_eq!(tasklist_lists(table, 8), Some(true));
}

/// A row whose field count is not exactly `TASKLIST_FIELDS` is a table we do
/// not understand, so it is unsure, never evidence that the pid is gone (#2832).
#[test]
fn a_row_with_the_wrong_field_count_is_unsure() {
    let ok = r#""ping.exe","8","Console","1","4,560 K""#;
    for odd in [
        r#""ping.exe","42","Console","1","4,560 K","extra""#,
        r#""ping.exe","42","Console","1""#,
    ] {
        let out = format!("{ok}\n{odd}\n");
        assert_eq!(tasklist_lists(&out, 1234), None, "{out:?}");
        assert!(
            !taskkill_outcome(Some(128), || tasklist_lists(&out, 1234)),
            "{out:?}"
        );
    }
    assert_eq!(tasklist_lists(&format!("{ok}\n"), 1234), Some(false));
}

/// Image names need not be ASCII: a UTF-8 name, one carrying an escaped quote
/// and a comma, and the U+FFFD that `from_utf8_lossy` leaves for an OEM-codepage
/// name must all still parse as rows (#2831 review).
#[test]
fn non_ascii_image_names_still_read_as_a_table() {
    let cases: [(&str, &[&str]); 3] = [
        (
            r#""記事本.exe","42","Console","1","9,876 K""#,
            &["記事本.exe", "42", "Console", "1", "9,876 K"],
        ),
        (
            r#""ü ""ä"", é.exe","43","Console","1","1 K""#,
            &["ü \"ä\", é.exe", "43", "Console", "1", "1 K"],
        ),
        (
            "\"\u{FFFD}\u{FFFD}.exe\",\"44\",\"Console\",\"1\",\"1 K\"",
            &["\u{FFFD}\u{FFFD}.exe", "44", "Console", "1", "1 K"],
        ),
    ];
    for (row, want) in cases {
        assert_eq!(quoted_csv_fields(row).expect(row), want, "{row:?}");
    }
    let table = cases.map(|(row, _)| row).join("\r\n");
    assert_eq!(tasklist_lists(&table, 1234), Some(false));
    assert_eq!(tasklist_lists(&table, 43), Some(true));
}

/// #2851: a pid murmur never spawned (or has stopped owning) is not ours to
/// signal. A live group of someone else's stands in for a recycled pid: the
/// real `signal_group` must leave it alone and report "nothing of ours left".
#[cfg(unix)]
#[tokio::test]
async fn signal_group_ignores_a_pid_it_does_not_own() {
    use std::os::unix::process::CommandExt;
    let mut stranger = std::process::Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .expect("spawn stranger");
    let pid = stranger.id();
    assert!(
        signal_group(OwnedPid::unowned(pid), SIGKILL_NUM),
        "unowned pid reads as gone"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    let alive = stranger.try_wait().expect("try_wait").is_none();
    // Clean up regardless of the verdict.
    let _ = stranger.kill();
    let _ = stranger.wait();
    assert!(alive, "signal_group killed a process murmur does not own");
}

/// #2851: the pid is released where the child is reaped, before `run` returns
/// and long before the UI handles `ShellDone`.
#[cfg(unix)]
#[tokio::test]
async fn run_releases_the_pid_once_the_child_is_reaped() {
    let (tx, mut rx) = mpsc::channel(256);
    let (_c_tx, c_rx) = oneshot::channel();
    let waiter = spawn("true", None).await.expect("spawn");
    let pid = waiter.claim();
    assert!(
        super::owned::owns(pid),
        "a spawned child is owned until reaped"
    );
    let end = run(waiter, 1, tx, c_rx, None).await;
    while rx.try_recv().is_ok() {}
    assert!(matches!(end, ShellEnd::Exited(0)), "{end:?}");
    assert!(
        !super::owned::owns(pid),
        "pid still owned after the child was reaped"
    );
}

/// #2851: an owned live group is still signalled normally.
#[cfg(unix)]
#[tokio::test]
async fn signal_group_still_kills_an_owned_group() {
    let mut waiter = spawn("sleep 30", None).await.expect("spawn");
    let pid = waiter.claim();
    assert!(signal_group(pid, SIGKILL_NUM));
    let status = tokio::time::timeout(Duration::from_secs(5), waiter.child_mut().wait())
        .await
        .expect("child dies")
        .expect("wait");
    // Reaped here, not by `run`'s waiter (#2851).
    super::owned::release(pid);
    assert!(!status.success());
    assert!(
        !super::owned::owns(pid),
        "pid still owned after the child was reaped"
    );
}

/// #2872: a job's handle outlives its claim. Once the number is reclaimed for
/// another job, the stale handle must not reach the new group, while the new
/// job's own handle still does. A live group stands in for the recycled pid.
#[cfg(unix)]
#[tokio::test]
async fn a_stale_handle_cannot_signal_a_recycled_pid() {
    use std::os::unix::process::CommandExt;
    let mut other_job = std::process::Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .expect("spawn the second job");
    let pid = other_job.id();
    // The first job's claim on that number, already given up when it exited…
    let stale = owned::claim(pid);
    owned::release(stale);
    // …and the second job's claim on the same number.
    let fresh = owned::claim(pid);

    assert!(
        signal_group(stale, SIGKILL_NUM),
        "a stale claim reads as gone"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    let survived = other_job.try_wait().expect("try_wait").is_none();

    let delivered = signal_group(fresh, SIGKILL_NUM);
    // Poll for the exit instead of blocking on `wait()`: if the live claim
    // failed to reach the group, a bare wait would sit out the full `sleep 30`.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut reaped = other_job.try_wait().expect("try_wait");
    while reaped.is_none() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        reaped = other_job.try_wait().expect("try_wait");
    }
    if reaped.is_none() {
        // Clean up before failing so the test never leaks a `sleep 30`.
        let _ = other_job.kill();
        let _ = other_job.wait();
    }
    owned::release(fresh);
    assert!(survived, "a stale handle killed another job's group");
    assert!(delivered, "the live claim is delivered");
    assert!(
        reaped.is_some_and(|s| !s.success()),
        "the live claim did not reach its group"
    );
}

/// #2872: a cancel that arrives after the child exited — the UI has not yet
/// handled `ShellDone`, so the slot still holds the handle — must reach no
/// process at all. The claim went with the reap, so the signal path never
/// even gets the number.
#[cfg(unix)]
#[tokio::test]
async fn a_cancel_after_the_exit_signals_nothing() {
    let (tx, mut rx) = mpsc::channel(256);
    let (_c_tx, c_rx) = oneshot::channel();
    let waiter = spawn("true", None).await.expect("spawn");
    let owned = waiter.claim();
    let end = run(waiter, 1, tx, c_rx, None).await;
    while rx.try_recv().is_ok() {}
    assert!(matches!(end, ShellEnd::Exited(0)), "{end:?}");

    assert_eq!(
        super::owned::while_owned(owned, |_| ()),
        None,
        "the signal path still reaches a reaped child's number"
    );
    for sig in [SIGTERM_NUM, SIGKILL_NUM] {
        assert!(signal_group(owned, sig), "a reaped claim reads as gone");
    }
}

/// #2877: the outer `run` future dropped WITHOUT ever being polled (the task
/// that owns it is dropped at runtime shutdown, or aborted before it first
/// ran). `spawn` hands back one `Waiter`, so there is no separate `Child` and
/// claim to leak: dropping the future drops the `Waiter`, which releases the
/// claim before the `Child` is dropped (and tokio's orphan reaper can
/// take the number). Once the claim is gone `while_owned` refuses
/// every signal, so a late cancel cannot reach a recycled pid.
#[cfg(unix)]
#[tokio::test]
async fn an_unpolled_run_future_releases_the_claim_before_the_child_drops() {
    use std::sync::{Arc, Mutex};

    // The real `run` future, and the shape every caller uses: an async block
    // that owns the `Waiter` until its first poll moves it into `run`.
    for via_task_body in [false, true] {
        let mut waiter = spawn("sleep 30", None).await.expect("spawn");
        let claim = waiter.claim();
        assert!(super::owned::owns(claim), "a spawned child is owned");
        let held_at_child_drop = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&held_at_child_drop);
        waiter.on_child_drop(move || {
            *slot.lock().unwrap() = Some(super::owned::owns(claim));
        });

        let (tx, _rx) = mpsc::channel(8);
        let (_c_tx, c_rx) = oneshot::channel();
        if via_task_body {
            // Does more than await `run`, so clippy::redundant_async_block
            // stays quiet — and it is the shape the callers have.
            let outer = async move {
                let end = run(waiter, 1, tx, c_rx, None).await;
                end == ShellEnd::Cancelled
            };
            assert!(super::owned::owns(claim), "building the future released");
            drop(outer);
        } else {
            let outer = run(waiter, 1, tx, c_rx, None);
            assert!(super::owned::owns(claim), "building the future released");
            drop(outer);
        }

        assert!(
            !super::owned::owns(claim),
            "an unpolled run future leaked its claim (via_task_body={via_task_body})"
        );
        assert_eq!(
            *held_at_child_drop.lock().unwrap(),
            Some(false),
            "the claim was still held when the child dropped (via_task_body={via_task_body})"
        );
        assert_eq!(
            super::owned::while_owned(claim, |_| ()),
            None,
            "a cancel could still signal after the drop"
        );
        for sig in [SIGTERM_NUM, SIGKILL_NUM] {
            assert!(signal_group(claim, sig), "a released claim reads as gone");
        }
    }
}
