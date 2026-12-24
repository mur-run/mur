//! #3045: the drain ends even when the output never does.

use super::*;

/// Far above the drain's own bound; only a drain that never ends reaches it.
const HANG: Duration = Duration::from_secs(20);

/// Count the chunks reaching the UI, so the drain never waits on a full one.
fn count_chunks(mut rx: mpsc::Receiver<StreamMsg>) -> tokio::task::JoinHandle<usize> {
    tokio::spawn(async move {
        let mut seen = 0;
        while let Some(m) = rx.recv().await {
            seen += usize::from(matches!(m, StreamMsg::ShellOutput { .. }));
        }
        seen
    })
}

#[tokio::test]
async fn drain_ends_while_output_keeps_arriving() {
    let (out_tx, mut out_rx) = mpsc::channel::<String>(4);
    tokio::spawn(async move { while out_tx.send("y\n".into()).await.is_ok() {} });
    let (tx, rx) = mpsc::channel(4);
    let seen = count_chunks(rx);
    let now = tokio::time::Instant::now();
    let complete = tokio::time::timeout(HANG, drain(&mut out_rx, &tx, 1, now, None))
        .await
        .expect("the drain never ended");
    drop(tx);
    assert!(!complete, "output was still arriving");
    // The chunk that breaks the bound was already read, so it is shown too.
    assert_eq!(seen.await.expect("counter"), DRAIN_LATE_CHUNKS + 1);
}

/// The bound must not cost a starved command output it had already written.
/// The worst case: a full queue, and two pipes enlarged to the maximum whose
/// pumps each hold one chunk and flush a split character at EOF.
#[tokio::test]
async fn a_full_backlog_past_the_deadline_is_all_delivered() {
    const PER_PIPE: usize = 1 + MAX_PIPE / READ_BUF + 1;
    const BACKLOG: usize = OUT_QUEUE + 2 * PER_PIPE;
    let (out_tx, mut out_rx) = mpsc::channel::<String>(OUT_QUEUE);
    tokio::spawn(async move {
        for _ in 0..BACKLOG {
            let _ = out_tx.send("line\n".into()).await;
        }
    });
    let (tx, rx) = mpsc::channel(4);
    let seen = count_chunks(rx);
    let now = tokio::time::Instant::now();
    let complete = drain(&mut out_rx, &tx, 1, now, None).await;
    drop(tx);
    assert!(complete, "EOF was reached, so no incomplete note");
    assert_eq!(seen.await.expect("counter"), BACKLOG);
}

/// The reported case: the shell exits at once, its child writes forever.
#[cfg(unix)]
#[tokio::test]
async fn a_background_child_that_never_stops_writing_does_not_hold_the_job() {
    let (tx, mut rx) = mpsc::channel(256);
    let (_cancel, c_rx) = oneshot::channel();
    let last = tokio::spawn(async move {
        let mut last = String::new();
        while let Some(m) = rx.recv().await {
            if let StreamMsg::ShellOutput { chunk, .. } = m {
                last = chunk;
            }
        }
        last
    });
    let waiter = spawn("yes &", None).await.expect("spawn");
    let end = tokio::time::timeout(HANG, run(waiter, 1, tx, c_rx, None))
        .await
        .expect("the job never ended");
    assert!(matches!(end, ShellEnd::Exited(0)), "{end:?}");
    let last = last.await.expect("reader");
    assert!(last.contains(DRAIN_INCOMPLETE_NOTE), "{last:?}");
}
