use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use futures_util::future::BoxFuture;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::*;

const TEST_LIMIT: Duration = Duration::from_secs(10);

fn fast() -> Backoff {
    Backoff::new(Duration::from_millis(1), Duration::from_millis(5))
}

/// The first two runs end in `die`; the third reports in and then stays alive.
fn third_run_survives(
    die: fn(),
) -> (
    impl FnMut() -> BoxFuture<'static, ()>,
    UnboundedReceiver<u32>,
) {
    let (tx, rx) = unbounded_channel();
    let mut runs = 0;
    let make = move || {
        runs += 1;
        let (n, tx) = (runs, tx.clone());
        async move {
            if n < 3 {
                return die();
            }
            tx.send(n).unwrap();
            std::future::pending::<()>().await;
        }
        .boxed()
    };
    (make, rx)
}

#[tokio::test]
async fn a_panicking_task_is_restarted() {
    let (make, mut rx) = third_run_survives(|| panic!("boom"));
    let task = tokio::spawn(run("t", fast(), OnReturn::Restart, make));
    let n = tokio::time::timeout(TEST_LIMIT, rx.recv()).await.unwrap();
    assert_eq!(n, Some(3));
    assert!(!task.is_finished());
    task.abort();
}

#[tokio::test]
async fn a_task_that_returns_is_restarted() {
    let (make, mut rx) = third_run_survives(|| {});
    let task = tokio::spawn(run("t", fast(), OnReturn::Restart, make));
    let n = tokio::time::timeout(TEST_LIMIT, rx.recv()).await.unwrap();
    assert_eq!(n, Some(3));
    task.abort();
}

/// The reindex task returns when the daemon shuts down; the exit path waits for its handle.
#[tokio::test]
async fn until_done_restarts_a_panic_but_not_a_return() {
    let runs = Arc::new(AtomicU32::new(0));
    let counter = runs.clone();
    let make = move || {
        let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
        async move { assert!(n >= 2, "boom") }
    };
    tokio::time::timeout(TEST_LIMIT, run("t", fast(), OnReturn::Stop, make))
        .await
        .expect("a normal return must end the supervisor");
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

#[test]
fn a_panicking_thread_body_is_restarted() {
    let (tx, rx) = std::sync::mpsc::channel();
    let mut n = 0;
    std::thread::spawn(move || {
        run_blocking("t", fast(), move || {
            n += 1;
            assert!(n >= 3, "boom");
            let _ = tx.send(n);
            std::thread::park();
        })
    });
    assert_eq!(rx.recv_timeout(TEST_LIMIT), Ok(3));
}

#[test]
fn backoff_doubles_to_the_cap_and_resets_after_a_healthy_run() {
    let s = Duration::from_secs;
    let mut b = Backoff::new(s(1), s(5));
    let waits: Vec<_> = (0..5).map(|_| b.after(s(0))).collect();
    assert_eq!(waits, [s(1), s(2), s(4), s(5), s(5)]);
    assert_eq!(b.after(s(5)), s(1));
    assert_eq!(b.after(s(0)), s(2));
}

#[test]
fn panic_messages_are_readable() {
    let literal = catch_unwind(|| panic!("plain")).unwrap_err();
    assert_eq!(panic_message(literal.as_ref()), "plain");
    let formatted = catch_unwind(|| panic!("n={}", 7)).unwrap_err();
    assert_eq!(panic_message(formatted.as_ref()), "n=7");
}
