//! #2883: claim and dequeue are serialized by the queue lock. Each test opens
//! the other side inside the first one's read-check-save window and asserts
//! it cannot finish there; after the first saves, the second sees its result.

use std::sync::mpsc;
use std::time::Duration;

use super::*;
use crate::cmd::fleet::jobs::enqueue_job;

/// Long enough that an unlocked contender would have finished its save.
const CONTENDER_GRACE: Duration = Duration::from_millis(300);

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

/// Run `contender` on a thread from inside the window; assert it is still
/// blocked when the window closes, and return its handle.
fn contend<T: Send + 'static>(
    contender: impl FnOnce() -> T + Send + 'static,
) -> (std::thread::JoinHandle<T>, impl FnMut()) {
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        go_rx.recv().unwrap();
        let out = contender();
        let _ = done_tx.send(());
        out
    });
    let window = move || {
        go_tx.send(()).unwrap();
        assert!(
            done_rx.recv_timeout(CONTENDER_GRACE).is_err(),
            "the contender finished inside the window: the lock is not shared"
        );
    };
    (handle, window)
}

/// Claim reads the job queued; a cancel in that window must wait, then see
/// the claim and take the running path instead of writing `canceled`.
#[test]
fn a_cancel_during_a_claim_waits_and_sees_the_job_running() {
    let tmp = home_with_dev();
    let job = enqueue_job(tmp.path(), "dev", "work", "cli").unwrap();
    let (home, id) = (tmp.path().to_path_buf(), job.id.clone());
    let (cancel, mut window) = contend(move || dequeue(&home, "dev", &id).unwrap());

    let claimed = claim_with(tmp.path(), "dev", Pick::NextQueued, &mut window).unwrap();

    assert_eq!(claimed.unwrap().id, job.id);
    match cancel.join().unwrap() {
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
    let (claim_, mut window) = contend(move || claim(&home, "dev", Pick::NextQueued).unwrap());

    let out = dequeue_with(tmp.path(), "dev", &job.id, &mut window).unwrap();

    assert!(matches!(out, Dequeue::Dequeued(_)), "{out:?}");
    assert!(
        claim_.join().unwrap().is_none(),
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
/// canceled job, takes the oldest queued one, and leaves the running job's
/// record exactly as it was (no reconcile under the lock).
#[test]
fn claiming_the_next_job_takes_the_oldest_queued_one_and_touches_nothing_else() {
    let tmp = home_with_dev();
    let home = tmp.path();
    let mut running = enqueue_job(home, "dev", "running", "cli").unwrap();
    running.status = JobStatus::Running;
    save_job(home, "dev", &running).unwrap();
    let canceled = enqueue_job(home, "dev", "canceled", "cli").unwrap();
    assert!(matches!(
        dequeue(home, "dev", &canceled.id).unwrap(),
        Dequeue::Dequeued(_)
    ));
    let oldest = enqueue_job(home, "dev", "oldest", "cli").unwrap();
    let newer = enqueue_job(home, "dev", "newer", "cli").unwrap();

    let got = claim(home, "dev", Pick::NextQueued).unwrap().unwrap();
    assert_eq!(got.id, oldest.id);
    assert_eq!(on_disk(home, &newer.id).status, JobStatus::Queued);
    let untouched = on_disk(home, &running.id);
    assert_eq!(untouched.status, JobStatus::Running);
    assert_eq!(untouched.finished_at, running.finished_at);
}
