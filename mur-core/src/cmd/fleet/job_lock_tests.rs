//! #2883: claim and dequeue are serialized by the queue lock. Each test
//! starts the other side from the hook between the first one's read and its
//! save, after proving the queue lock is held exclusively at that hook (fresh
//! exclusive and shared `try_lock`s on the same file are both refused); after
//! the first saves, the second sees its result. The probe shows the lock is
//! held at the hook, not that it was taken before the read: that ordering is
//! `job_lock.rs`'s to keep, and the waiting contender seeing the first side's
//! write is what these tests check.

use std::sync::mpsc;
use std::time::Duration;

use fs2::FileExt;

use super::*;
use crate::cmd::fleet::jobs::{
    PAST_GRACE_MARGIN_SECS, RUNNING_GRACE_SECS, enqueue_job, reconcile_running,
};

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

/// Assert the queue lock is held exclusively right now, by non-blocking
/// attempts on a fresh handle: an operation that skipped the lock lets the
/// exclusive attempt succeed, and one that took it only shared lets the
/// shared attempt succeed. The handle is opened read-write: some filesystems
/// refuse an exclusive lock on a read-only handle, and POSIX record locks
/// refuse a shared one on a write-only handle. It creates the file if
/// missing: an operation that never took the lock never created it either,
/// and that must fail as the lock assertion below, not as a `NotFound` from
/// the open.
fn assert_queue_locked(home: &Path) {
    let path = store::state_dir(home, "dev").join(QUEUE_LOCK_FILE);
    let probe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .unwrap();
    let contended = fs2::lock_contended_error().kind();
    let err = probe
        .try_lock_exclusive()
        .expect_err("the hook between read and save does not hold the queue lock");
    assert_eq!(err.kind(), contended, "{err}");
    let err =
        FileExt::try_lock_shared(&probe).expect_err("the queue lock is held shared, not exclusive");
    assert_eq!(err.kind(), contended, "{err}");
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
/// orphan that `list_jobs`'s reconcile would save as `failed`, so finding
/// that both records still parse to the same serialized `Job` catches a
/// claim that goes back through `list_jobs`'s reconcile path, and with it
/// that path's channel read, under the queue lock. It does not catch a direct
/// channel read that bypasses reconcile, nor a reconcile whose save fails
/// (`list_jobs` drops that error), nor a rewrite that changes only the file's
/// formatting: the comparison is of re-serialized jobs, not raw file bytes.
#[test]
fn claiming_the_next_job_skips_reconcile_and_leaves_other_jobs_untouched() {
    let tmp = home_with_dev();
    let home = tmp.path();
    let mut stale = enqueue_job(home, "dev", "stale", "cli").unwrap();
    stale.status = JobStatus::Running;
    let past_grace = chrono::Duration::seconds(RUNNING_GRACE_SECS + PAST_GRACE_MARGIN_SECS);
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

#[test]
fn queue_lock_rejects_an_invalid_fleet_name_before_creating_anything() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    for bad in ["../escape", "a/b", "Dev", ""] {
        let err = queue_lock(&home, bad).unwrap_err();
        assert!(
            err.to_string().contains("invalid fleet name"),
            "{bad:?}: {err}"
        );
    }
    assert!(
        !home.exists(),
        "queue_lock created state for an invalid name"
    );
    assert!(!tmp.path().join("escape").exists());
}
