//! #2877: the claim on a child's pid is given up before the child is reaped.

use std::time::Duration;

use super::super::owned;
use super::super::run::spawn;
use super::*;

/// Bound on every wait here, so a regression fails instead of hanging.
const LIMIT: Duration = Duration::from_secs(10);

/// The release happens while the child is a zombie: it has exited, but its
/// number is still taken, so nothing else can have been given it. A cancel
/// racing the release either runs before it (and reaches only our zombie's
/// group) or after it (and is refused) — never a stranger.
#[tokio::test]
async fn the_claim_is_released_before_the_child_is_reaped() {
    let (mut child, claim) = spawn("exit 7", None).await.expect("spawn");
    let pid = claim.pid();

    let mut seen = None;
    let status = tokio::time::timeout(
        LIMIT,
        wait_and_release_with(&mut child, claim, |p| {
            // In the window: exited, not reaped, still claimed.
            seen = Some((p, has_exited(p).expect("waitid"), owned::owns(claim)));
        }),
    )
    .await
    .expect("child exits")
    .expect("wait");

    let (hook_pid, exited, claimed) = seen.expect("hook ran");
    assert_eq!(hook_pid, pid);
    assert!(exited, "hook ran before the child had exited");
    assert!(claimed, "claim already gone before the release step");
    assert_eq!(status.code(), Some(7), "tokio still reaps the real status");
    assert!(!owned::owns(claim), "claim survived the release");
    // Reaped now: the number is free, and the claim must not reach it.
    assert_eq!(
        owned::while_owned(claim, |_| ()),
        None,
        "a cancel after the reap still got the number"
    );
}

/// The zombie really holds the number through the hook: probing it with
/// signal 0 still finds a process, which a reaped pid would not.
#[tokio::test]
async fn the_zombie_holds_the_number_while_still_claimed() {
    let (mut child, claim) = spawn("true", None).await.expect("spawn");
    let mut probed = None;
    tokio::time::timeout(
        LIMIT,
        wait_and_release_with(&mut child, claim, |p| {
            probed = Some(super::super::run::alive(p));
        }),
    )
    .await
    .expect("child exits")
    .expect("wait");
    assert_eq!(probed, Some(true), "pid was free while still claimed");
}

/// A child that is still running is not reported as exited.
#[tokio::test]
async fn a_running_child_is_not_reported_exited() {
    let (mut child, claim) = spawn("sleep 30", None).await.expect("spawn");
    let running = has_exited(claim.pid()).expect("waitid");
    super::super::run::signal_group(claim, libc::SIGKILL);
    let status = tokio::time::timeout(LIMIT, wait_and_release(&mut child, claim))
        .await
        .expect("killed child exits")
        .expect("wait");
    assert!(!running, "a live child read as exited");
    assert!(!status.success());
    assert!(!owned::owns(claim));
}
