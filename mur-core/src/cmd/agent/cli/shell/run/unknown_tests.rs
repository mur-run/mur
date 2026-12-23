//! #3082: an ending nobody saw is unknown, and never passes for a signal.

use super::*;

/// Unknown reads as unknown, and still reaches the agent.
fn assert_unknown(end: &ShellEnd, tail: &str) {
    assert!(matches!(end, ShellEnd::Unknown(_)), "{end:?}");
    let got = end.card_tail().expect("a tail");
    assert_eq!(got, tail);
    assert!(!got.contains("signal"), "{got}");
    assert!(!end.is_cancelled());
    assert!(end.reaches_agent());
}

/// #3027: only the reaper's own give-up reads as unconfirmed. Any other
/// failed wait is unknown, with its error.
#[test]
fn an_ordinary_wait_error_is_unknown() {
    for e in [
        std::io::Error::other("injected wait failure"),
        std::io::Error::from_raw_os_error(5),
    ] {
        let tail = format!("[exit status unknown: {e}]");
        assert_unknown(&end_of_wait(Err(e)), &tail);
    }
}

/// The UI went away mid-run, so nobody saw the ending.
#[cfg(unix)]
#[tokio::test]
async fn a_run_whose_ui_is_gone_ends_unknown() {
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let (_cancel_tx, cancel_rx) = oneshot::channel();
    // Far outlives its output, so the failed send always comes before the
    // exit. Nothing waits it out: `run` returns at the failed send, and the
    // `Waiter` kills the group when the test's runtime drops it.
    let waiter = spawn("echo hi; sleep 60", None).await.expect("spawn");
    let end = run(waiter, 1, tx, cancel_rx, None).await;
    assert_unknown(&end, "[exit status unknown]");
}
