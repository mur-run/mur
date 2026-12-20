use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

/// Short clocks so the retry paths run in milliseconds.
const FAST: Timing = Timing {
    grace: Duration::from_millis(50),
    retry_start: Duration::from_millis(5),
    retry_max: Duration::from_millis(20),
};
/// Upper bound for a background release the test is waiting to observe.
const SETTLE: Duration = Duration::from_secs(5);

/// A child whose `wait` answers from a script. A `None` step blocks (until
/// the caller gives up on that `wait`); past the end it blocks forever.
struct Fake {
    try_reap: Option<io::Result<Option<ExitStatus>>>,
    waits: VecDeque<Option<io::Result<ExitStatus>>>,
    wait_calls: Arc<AtomicUsize>,
    kills: Arc<AtomicUsize>,
}

impl Fake {
    fn new(try_reap: io::Result<Option<ExitStatus>>, waits: Vec<io::Result<ExitStatus>>) -> Self {
        Self {
            try_reap: Some(try_reap),
            waits: waits.into_iter().map(Some).collect(),
            wait_calls: Arc::default(),
            kills: Arc::default(),
        }
    }

    /// Make the first `wait` block, so it outlives the grace.
    fn blocking_first(mut self) -> Self {
        self.waits.push_front(None);
        self
    }
}

impl Reap for Fake {
    fn try_reap(&mut self) -> io::Result<Option<ExitStatus>> {
        self.try_reap.take().expect("try_reap is called once")
    }
    fn kill(&mut self) -> io::Result<()> {
        self.kills.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn reap(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + Send {
        self.wait_calls.fetch_add(1, Ordering::SeqCst);
        let next = self.waits.pop_front().flatten();
        async move {
            match next {
                Some(r) => r,
                None => std::future::pending().await,
            }
        }
    }
}

fn exited() -> ExitStatus {
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt;
    ExitStatus::from_raw(0)
}

fn other_error() -> io::Error {
    io::Error::other("wait failed")
}

/// A claim on a number no real child of this test process can have; each
/// test uses its own so they cannot see each other's releases.
fn fake_claim(n: u32) -> OwnedPid {
    owned::claim(u32::MAX - n)
}

async fn until_released(owned: OwnedPid) {
    tokio::time::timeout(SETTLE, async {
        while owned::owns(owned) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("claim released in the background");
}

#[tokio::test]
async fn reaped_by_try_wait_releases_at_once_without_a_wait() {
    let owned = fake_claim(1);
    let c = Fake::new(Ok(Some(exited())), vec![]);
    let (waits, kills) = (c.wait_calls.clone(), c.kills.clone());
    dispose(c, owned, FAST).await;
    assert!(!owned::owns(owned), "claim held after try_wait reaped");
    assert_eq!(waits.load(Ordering::SeqCst), 0, "no wait after a reap");
    assert_eq!(kills.load(Ordering::SeqCst), 0, "no kill after a reap");
}

#[tokio::test]
async fn a_clean_wait_releases_in_the_foreground() {
    let owned = fake_claim(2);
    let c = Fake::new(Ok(None), vec![Ok(exited())]);
    let kills = c.kills.clone();
    dispose(c, owned, FAST).await;
    assert!(!owned::owns(owned));
    assert_eq!(
        kills.load(Ordering::SeqCst),
        1,
        "a live child gets the direct kill"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn echild_releases_the_claim() {
    let owned = fake_claim(3);
    let echild = io::Error::from_raw_os_error(libc::ECHILD);
    dispose(Fake::new(Ok(None), vec![Err(echild)]), owned, FAST).await;
    assert!(!owned::owns(owned), "ECHILD means reaped elsewhere");
}

#[tokio::test]
async fn another_wait_error_holds_the_claim_until_a_retry_reaps() {
    let owned = fake_claim(4);
    let c = Fake::new(Err(other_error()), vec![Err(other_error()), Ok(exited())]);
    let waits = c.wait_calls.clone();
    dispose(c, owned, FAST).await;
    assert!(
        owned::owns(owned),
        "a failed wait must not release the claim"
    );
    until_released(owned).await;
    assert_eq!(
        waits.load(Ordering::SeqCst),
        2,
        "released by the retried wait"
    );
}

#[tokio::test]
async fn a_wait_that_never_succeeds_never_releases() {
    let owned = fake_claim(5);
    let errors = (0..8).map(|_| Err(other_error())).collect();
    let c = Fake::new(Ok(None), errors);
    let waits = c.wait_calls.clone();
    dispose(c, owned, FAST).await;
    // Past the scripted failures the fake blocks, like a wait still pending.
    tokio::time::timeout(SETTLE, async {
        while waits.load(Ordering::SeqCst) < 9 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the wait keeps being retried");
    assert!(
        owned::owns(owned),
        "the claim is held through every failure"
    );
}

#[tokio::test]
async fn a_wait_past_the_grace_returns_and_keeps_the_claim() {
    let owned = fake_claim(6);
    tokio::time::timeout(SETTLE, dispose(Fake::new(Ok(None), vec![]), owned, FAST))
        .await
        .expect("the caller is not held past the grace");
    assert!(owned::owns(owned), "the grace running out releases nothing");
}

#[tokio::test]
async fn the_background_takes_over_a_wait_past_the_grace_and_releases() {
    let owned = fake_claim(7);
    let c = Fake::new(Ok(None), vec![Ok(exited())]).blocking_first();
    let waits = c.wait_calls.clone();
    tokio::time::timeout(SETTLE, dispose(c, owned, FAST))
        .await
        .expect("the caller is not held past the grace");
    assert!(owned::owns(owned), "the grace running out releases nothing");
    until_released(owned).await;
    assert_eq!(
        waits.load(Ordering::SeqCst),
        2,
        "released by the background's wait, not the timed-out one"
    );
}

/// #2870: end to end with a real process: killed, reaped and released.
#[cfg(unix)]
#[tokio::test]
async fn refuse_child_kills_reaps_and_releases_the_claim() {
    let waiter = super::super::spawn("sleep 30", None).await.expect("spawn");
    let pid = waiter.claim();
    assert!(owned::owns(pid), "a spawned child is owned");
    tokio::time::timeout(SETTLE, refuse_child(waiter))
        .await
        .expect("refuse_child returns once the child is reaped");
    assert!(!owned::owns(pid), "refused child's pid is still owned");
    // A zombie still answers signal 0, so this also proves the reap.
    assert!(
        !super::super::pid_alive(pid.pid()),
        "refused child was left running or as a zombie"
    );
}
