//! #3021: a group is signalled only while the kernel still says its leader is
//! our unreaped child, whatever the claim or tokio's `Child::id()` believe.
//!
//! Life and death are read through pipes, never by remembered pid: a process
//! that answers is alive, and EOF means every writer is gone.

use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::ChildStdout;

use super::super::owned;
use super::super::run::{
    SIGKILL_NUM, SIGTERM_NUM, ShellEnd, end_of_wait, run, signal_group, spawn_argv,
    try_signal_group,
};
use super::*;

/// Bound on every wait here, so a regression fails instead of hanging.
const LIMIT: Duration = Duration::from_secs(10);

/// Announces itself, then answers once the gate says so. It exits by itself
/// when the gate closes, so a failing test leaks nothing.
const GATED: &str = r#"echo ready; read _ && echo alive"#;

/// Holds a FIFO open. Opened read-write, so neither side blocks on `open`.
struct Gate {
    fifo: std::fs::File,
    path: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

impl Gate {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("gate");
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("path");
        // SAFETY: `c` is a valid NUL-terminated path for the whole call.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
        let fifo = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open fifo");
        Self {
            fifo,
            path,
            _dir: dir,
        }
    }

    /// Spawn `script` through `/bin/sh` with the gate's path as `$1` and
    /// [`GATED`] as `$2`, and wait until the gated process is running.
    async fn spawn(&self, script: &str) -> (Waiter, Lines<BufReader<ChildStdout>>) {
        let args = [
            "-c".into(),
            script.into(),
            "sh".into(),
            self.path.to_str().expect("utf-8 path").into(),
            GATED.into(),
        ];
        let mut waiter = spawn_argv(Path::new("/bin/sh"), &args, &[])
            .await
            .expect("spawn");
        let mut lines = BufReader::new(waiter.take_stdout().expect("piped")).lines();
        assert_eq!(next(&mut lines).await.as_deref(), Some("ready"));
        (waiter, lines)
    }

    /// Whether the gated process is still there to answer.
    async fn answers(&mut self, lines: &mut Lines<BufReader<ChildStdout>>) -> bool {
        self.fifo.write_all(b"go\n").expect("write gate");
        next(lines).await.as_deref() == Some("alive")
    }
}

async fn next(lines: &mut Lines<BufReader<ChildStdout>>) -> Option<String> {
    tokio::time::timeout(LIMIT, lines.next_line())
        .await
        .expect("a line or EOF in time")
        .expect("read")
}

/// The leader exits at once and leaves the gated process in its group.
const LEADER_EXITS: &str = r#"/bin/sh -c "$2" <"$1" &"#;
/// The leader stays, waiting for the gated process.
const LEADER_STAYS: &str = r#"/bin/sh -c "$2" <"$1" & wait"#;

/// Reap `pid` the way a stray `waitpid` elsewhere in the process would.
/// Waits for the exit first, bounded, so the blocking `waitpid` cannot hang.
async fn steal_reap(pid: u32) {
    tokio::time::timeout(LIMIT, exited_unreaped(pid))
        .await
        .expect("leader exits")
        .expect("waitid");
    loop {
        // SAFETY: waits on our own child; a null status pointer is allowed.
        let rc = unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), 0) };
        if rc == pid as libc::pid_t {
            return;
        }
        let e = std::io::Error::last_os_error();
        assert_eq!(e.kind(), std::io::ErrorKind::Interrupted, "waitpid: {e}");
    }
}

/// The leader was reaped behind the waiter's back: the claim is live and
/// tokio's `id()` is still `Some`, but the number is no longer ours. The group
/// that still answers to it stands in for a stranger's, and drop must leave it
/// alone while still releasing the claim.
#[tokio::test]
async fn drop_spares_the_group_of_a_leader_reaped_elsewhere() {
    let mut gate = Gate::new();
    let (mut waiter, mut lines) = gate.spawn(LEADER_EXITS).await;
    let claim = waiter.claim();
    steal_reap(claim.pid()).await;
    assert!(waiter.child_mut().id().is_some(), "tokio noticed the reap");
    assert!(owned::owns(claim));

    drop(waiter);

    assert!(!owned::owns(claim), "drop leaked the claim");
    assert!(gate.answers(&mut lines).await, "drop signalled the group");
}

/// The same state through the path `/kill`, a cancel and quit share.
#[tokio::test]
async fn signal_group_spares_the_group_of_a_leader_reaped_elsewhere() {
    let mut gate = Gate::new();
    let (waiter, mut lines) = gate.spawn(LEADER_EXITS).await;
    let claim = waiter.claim();
    steal_reap(claim.pid()).await;

    for sig in [SIGTERM_NUM, SIGKILL_NUM] {
        assert!(signal_group(claim, sig), "a leader not ours reads as gone");
    }

    assert!(gate.answers(&mut lines).await, "the group was signalled");
    drop(waiter);
}

/// A refused signal also gives up the claim. A cancel sends `SIGTERM` and later
/// `SIGKILL` through one handle; if the number were recycled in between into
/// another child of ours, not claimed yet, the kernel would say "ours" and the
/// old claim would let the `SIGKILL` through.
#[tokio::test]
async fn a_signal_refused_for_a_reaped_leader_gives_up_the_claim() {
    let gate = Gate::new();
    let (waiter, _lines) = gate.spawn(LEADER_EXITS).await;
    let claim = waiter.claim();
    steal_reap(claim.pid()).await;
    assert!(owned::owns(claim));

    signal_group(claim, SIGTERM_NUM);

    assert!(!owned::owns(claim), "the refused claim is still live");
    drop(waiter);
}

/// A signal that went out keeps the claim: the child is not reaped yet, and the
/// `SIGKILL` that follows a `SIGTERM` needs it. `SIGCONT` does nothing to a
/// running group, so the leader cannot exit under the test.
#[tokio::test]
async fn a_delivered_signal_keeps_the_claim() {
    let mut gate = Gate::new();
    let (waiter, mut lines) = gate.spawn(LEADER_STAYS).await;
    let claim = waiter.claim();

    assert_eq!(try_signal_group(claim, libc::SIGCONT), GroupKill::Done);

    assert!(owned::owns(claim), "a delivered signal cost the claim");
    drop(waiter);
    assert!(!gate.answers(&mut lines).await, "the group outlived drop");
}

/// The give-up kill finds the leader reaped elsewhere: nothing is signalled,
/// the claim goes, and the card says so instead of claiming a kill.
#[tokio::test]
async fn giving_up_on_a_leader_reaped_elsewhere_does_not_report_a_kill() {
    let mut gate = Gate::new();
    let (mut waiter, mut lines) = gate.spawn(LEADER_EXITS).await;
    let claim = waiter.claim();
    steal_reap(claim.pid()).await;

    let err = waiter.give_up_unconfirmed(
        1,
        std::io::Error::other("injected try_wait failure"),
        kill_group,
    );

    assert!(err.to_string().contains("not signalled"), "{err}");
    assert_eq!(
        end_of_wait(Err(err)),
        ShellEnd::Unconfirmed {
            kill: GroupKill::NotOurs
        }
    );
    assert!(!owned::owns(claim), "kept a claim on a number not ours");
    assert!(gate.answers(&mut lines).await, "the group was signalled");
}

/// A leader that exited but is not reaped still holds the number, so the rest
/// of its group is ours and must be killed.
#[tokio::test]
async fn an_unreaped_leader_still_gets_its_group_killed() {
    let mut gate = Gate::new();
    let (waiter, mut lines) = gate.spawn(LEADER_EXITS).await;
    let pid = waiter.claim().pid();
    tokio::time::timeout(LIMIT, exited_unreaped(pid))
        .await
        .expect("leader exits")
        .expect("waitid");

    drop(waiter);

    assert!(!gate.answers(&mut lines).await, "the group outlived drop");
}

/// Dropped between two failing `try_wait`s: the failures say nothing about
/// whose child it is. The kernel says ours, so the whole group is killed.
#[tokio::test]
async fn drop_during_failing_reaps_kills_the_group_that_is_still_ours() {
    let mut gate = Gate::new();
    let (mut waiter, mut lines) = gate.spawn(LEADER_STAYS).await;
    let claim = waiter.claim();
    let signals = waiter.observe_drop_signals();
    // Never runs out of attempts, so only the drop can end it.
    let backoff = Backoff {
        attempts: usize::MAX,
        pace: Pace {
            initial: Duration::from_millis(1),
            max: Duration::from_millis(4),
        },
    };
    let (failed_tx, mut failed_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::select! {
        r = waiter.reap_unconfirmed(backoff, |_| {
            let _ = failed_tx.send(());
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        }, kill_group) => panic!("the retries ended: {r:?}"),
        seen = tokio::time::timeout(LIMIT, async {
            failed_rx.recv().await;
            failed_rx.recv().await
        }) => assert!(seen.expect("try_wait retried").is_some()),
    }
    assert!(owned::owns(claim), "an unconfirmed failure cost the claim");

    drop(waiter);

    assert_eq!(*signals.lock().unwrap(), vec![SIGKILL_NUM]);
    assert!(!owned::owns(claim));
    assert!(!gate.answers(&mut lines).await, "the group outlived drop");
}

/// A waiter never polled: `Drop` alone ends the leader and its group, with no
/// help from tokio's `kill_on_drop`.
#[tokio::test]
async fn an_unpolled_waiter_kills_leader_and_group_on_drop() {
    let mut gate = Gate::new();
    let (waiter, mut lines) = gate.spawn(LEADER_STAYS).await;
    drop(waiter);
    assert!(!gate.answers(&mut lines).await, "the group outlived drop");
}

/// Once the claim is given up nothing may signal the number — tokio's
/// `kill_on_drop` included, which would `kill(pid)` with no ownership check.
#[tokio::test]
async fn a_released_child_is_not_killed_by_tokio_on_drop() {
    let mut gate = Gate::new();
    let (mut waiter, mut lines) = gate.spawn(r#"exec /bin/sh -c "$2" <"$1""#).await;
    waiter.release();
    drop(waiter);
    assert!(gate.answers(&mut lines).await, "tokio killed the child");
}

/// #3052: `try_wait` keeps failing, the leader is reaped elsewhere meanwhile,
/// and only then is the waiter dropped. The surviving group is spared.
#[tokio::test]
async fn drop_during_failing_reaps_spares_a_group_reaped_elsewhere() {
    let mut gate = Gate::new();
    let (mut waiter, mut lines) = gate.spawn(LEADER_EXITS).await;
    let claim = waiter.claim();
    // Never runs out of attempts, so only the drop can end it.
    let backoff = Backoff {
        attempts: usize::MAX,
        pace: Pace {
            initial: Duration::from_millis(1),
            max: Duration::from_millis(4),
        },
    };
    let (failed_tx, mut failed_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::select! {
        r = waiter.reap_unconfirmed(backoff, |_| {
            let _ = failed_tx.send(());
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        }, kill_group) => panic!("the retries ended: {r:?}"),
        seen = tokio::time::timeout(LIMIT, async {
            failed_rx.recv().await;
            steal_reap(claim.pid()).await;
            // Only a failure after the theft counts.
            while failed_rx.try_recv().is_ok() {}
            failed_rx.recv().await
        }) => assert!(seen.expect("try_wait retried").is_some()),
    }
    assert!(owned::owns(claim), "an unconfirmed failure cost the claim");

    drop(waiter);

    assert!(!owned::owns(claim), "drop leaked the claim");
    assert!(gate.answers(&mut lines).await, "drop signalled the group");
}

/// Run a waiter whose leader was already reaped elsewhere, cancelled or not.
async fn run_stolen(cancel: bool) -> ShellEnd {
    let mut gate = Gate::new();
    let (waiter, mut lines) = gate.spawn(LEADER_EXITS).await;
    steal_reap(waiter.claim().pid()).await;
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    // Held when not cancelling: dropping the sender is a cancel too.
    let _held = if cancel {
        // Before the first poll, so the cancel is seen before the wait ends.
        cancel_tx.send(()).expect("receiver alive");
        None
    } else {
        Some(cancel_tx)
    };
    let end = tokio::time::timeout(LIMIT, run(waiter, 1, tx, cancel_rx, None))
        .await
        .expect("run ends");
    assert!(gate.answers(&mut lines).await, "the group was signalled");
    end
}

/// #3052: nobody saw how it ended, so the card must not name a signal.
#[tokio::test]
async fn a_child_reaped_elsewhere_has_an_unknown_status() {
    let end = run_stolen(false).await;
    assert_eq!(end, ShellEnd::ReapedElsewhere);
    assert!(end.reaches_agent());
    let tail = end.card_tail().expect("a tail");
    assert!(tail.contains("exit status unknown"), "{tail}");
    assert!(!tail.contains("signal"), "{tail}");
}

/// #3052: a cancel that signalled nothing says so.
#[tokio::test]
async fn a_cancel_whose_signal_was_withheld_says_so() {
    let end = run_stolen(true).await;
    assert_eq!(end, ShellEnd::CancelWithheld);
    assert!(!end.reaches_agent(), "still a cancel");
    let tail = end.card_tail().expect("a tail");
    assert!(tail.starts_with("[cancelled;"), "{tail}");
    assert!(tail.contains("not signalled"), "{tail}");
    assert!(tail.contains("may still be running"), "{tail}");
}

/// A cancel that lands just after a normal exit finds the claim released. No
/// signal goes out, but nothing was withheld either.
#[tokio::test]
async fn a_cancel_after_a_normal_exit_is_a_plain_cancel() {
    let args = ["-c".into(), "exit 0".into()];
    let mut waiter = spawn_argv(Path::new("/bin/sh"), &args, &[])
        .await
        .expect("spawn");
    waiter.release();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    cancel_tx.send(()).expect("receiver alive");
    let end = tokio::time::timeout(LIMIT, run(waiter, 1, tx, cancel_rx, None))
        .await
        .expect("run ends");
    assert_eq!(end, ShellEnd::Cancelled);
}
