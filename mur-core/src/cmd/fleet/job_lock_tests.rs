//! #2883: claim and dequeue are serialized by the queue lock. Each test
//! starts the other side inside the first one's read-check-save window, after
//! proving the window holds the queue lock (a fresh `try_lock` on the same
//! file is refused); after the first saves, the second sees its result.

use std::sync::mpsc;
use std::time::Duration;

use fs2::FileExt;

use super::*;
use crate::cmd::fleet::jobs::{RUNNING_GRACE_SECS, enqueue_job, reconcile_running};

/// Deadlock guard only: never evidence of contention.
const JOIN_GUARD: Duration = Duration::from_secs(10);

fn home_with_dev() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    crate::cmd::fleet::roster::touch_agents_for_test(tmp.path(), &["pm", "mur"]);
    crate::cmd::fleet::create::cmd_fleet_create(
        tmp.path(),
        "dev",
        vec!["pm".into()],
        None,
        None,
        None,
    )
    .unwrap();
    tmp
}

fn on_disk(home: &Path, id: &str) -> Job {
    list_jobs_raw(home, "dev")
        .unwrap()
        .into_iter()
        .find(|j| j.id == id)
        .unwrap()
}

/// Assert the queue lock is held right now, by a non-blocking attempt on a
/// fresh handle: an operation that skipped the lock would let this succeed.
fn assert_queue_locked(home: &Path) {
    let path = store::state_dir(home, "dev").join(QUEUE_LOCK_FILE);
    let probe = std::fs::File::open(&path).unwrap();
    let err = probe
        .try_lock_exclusive()
        .expect_err("the read-check-save window does not hold the queue lock");
    assert_eq!(err.kind(), fs2::lock_contended_error().kind(), "{err}");
}

/// Run `contender` on a thread started from inside the window, once the
/// window has proved it holds the lock, and return its result receiver.
fn contend<T: Send + 'static>(
    home: &Path,
    contender: impl FnOnce() -> T + Send + 'static,
) -> (mpsc::Receiver<T>, impl FnMut()) {
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (out_tx, out_rx) = mpsc::channel::<T>();
    std::thread::spawn(move || {
        if go_rx.recv().is_ok() {
            let _ = out_tx.send(contender());
        }
    });
    let home = home.to_path_buf();
    let window = move || {
        assert_queue_locked(&home);
        go_tx.send(()).unwrap();
    };
    (out_rx, window)
}

/// Claim reads the job queued; a cancel in that window must wait, then see
/// the claim and take the running path instead of writing `canceled`.
#[test]
fn a_cancel_during_a_claim_waits_and_sees_the_job_running() {
    let tmp = home_with_dev();
    let job = enqueue_job(tmp.path(), "dev", "work", "cli").unwrap();
    let (home, id) = (tmp.path().to_path_buf(), job.id.clone());
    let (cancel, mut window) = contend(tmp.path(), move || dequeue(&home, "dev", &id).unwrap());

    let claimed = claim_with(tmp.path(), "dev", Pick::NextQueued, &mut window).unwrap();

    assert_eq!(claimed.unwrap().id, job.id);
    match cancel.recv_timeout(JOIN_GUARD).unwrap() {
        Dequeue::Current(j) => assert_eq!(j.status, JobStatus::Running),
        other => panic!("cancel overwrote the claim: {other:?}"),
    }
    assert_eq!(on_disk(tmp.path(), &job.id).status, JobStatus::Running);
}

/// Cancel reads the job queued; a claim in that window must wait, then find
/// nothing queued, so the job reported dequeued never runs.
#[test]
fn a_claim_during_a_cancel_waits_and_finds_the_job_gone() {
    let tmp = home_with_dev();
    let job = enqueue_job(tmp.path(), "dev", "work", "cli").unwrap();
    let home = tmp.path().to_path_buf();
    let (claim_, mut window) = contend(tmp.path(), move || {
        claim(&home, "dev", Pick::NextQueued).unwrap()
    });

    let out = dequeue_with(tmp.path(), "dev", &job.id, &mut window).unwrap();

    assert!(matches!(out, Dequeue::Dequeued(_)), "{out:?}");
    assert!(
        claim_.recv_timeout(JOIN_GUARD).unwrap().is_none(),
        "a dequeued job was claimed"
    );
    assert_eq!(on_disk(tmp.path(), &job.id).status, JobStatus::Canceled);
}

/// A one-shot run claims the job it enqueued by id; if a cancel got there
/// first, there is nothing to claim.
#[test]
fn claiming_a_named_job_that_was_canceled_claims_nothing() {
    let tmp = home_with_dev();
    let job = enqueue_job(tmp.path(), "dev", "urgent", "cli").unwrap();
    assert!(matches!(
        dequeue(tmp.path(), "dev", &job.id).unwrap(),
        Dequeue::Dequeued(_)
    ));
    assert!(
        claim(tmp.path(), "dev", Pick::Id(&job.id))
            .unwrap()
            .is_none()
    );
}

/// A claim by id takes that job, not the oldest queued one.
#[test]
fn claiming_by_id_skips_older_queued_jobs() {
    let tmp = home_with_dev();
    let older = enqueue_job(tmp.path(), "dev", "older", "cli").unwrap();
    let named = enqueue_job(tmp.path(), "dev", "named", "cli").unwrap();
    let got = claim(tmp.path(), "dev", Pick::Id(&named.id))
        .unwrap()
        .unwrap();
    assert_eq!(got.id, named.id);
    assert_eq!(got.status, JobStatus::Running);
    assert_eq!(on_disk(tmp.path(), &older.id).status, JobStatus::Queued);
}

/// The next-queued claim reads the raw store: it skips a running and a
/// canceled job and takes the oldest queued one. The running job is a stale
/// orphan that `list_jobs`'s reconcile would save as `failed`, and reconcile
/// is the only path that reads the fleet's channel; finding both records
/// byte-for-byte as they were proves the claim never reconciled, so never
/// read the channel, while it held the queue lock.
#[test]
fn claiming_the_next_job_skips_reconcile_and_leaves_other_jobs_untouched() {
    let tmp = home_with_dev();
    let home = tmp.path();
    let mut stale = enqueue_job(home, "dev", "stale", "cli").unwrap();
    stale.status = JobStatus::Running;
    let past_grace = chrono::Duration::seconds(RUNNING_GRACE_SECS + 60);
    stale.started_at = Some((chrono::Utc::now() - past_grace).to_rfc3339());
    save_job(home, "dev", &stale).unwrap();
    let canceled = match dequeue(
        home,
        "dev",
        &enqueue_job(home, "dev", "x", "cli").unwrap().id,
    )
    .unwrap()
    {
        Dequeue::Dequeued(j) => j,
        other => panic!("{other:?}"),
    };
    let oldest = enqueue_job(home, "dev", "oldest", "cli").unwrap();
    let newer = enqueue_job(home, "dev", "newer", "cli").unwrap();
    // Guard: the fixture really is one reconcile would relabel.
    assert!(reconcile_running(&stale, None, chrono::Utc::now(), false).is_some());

    let got = claim(home, "dev", Pick::NextQueued).unwrap().unwrap();

    assert_eq!(got.id, oldest.id);
    assert_eq!(on_disk(home, &newer.id).status, JobStatus::Queued);
    for before in [&stale, &canceled] {
        let after = on_disk(home, &before.id);
        assert_eq!(
            serde_yaml::to_string(&after).unwrap(),
            serde_yaml::to_string(before).unwrap(),
            "claim rewrote job {}",
            before.id
        );
    }
}
