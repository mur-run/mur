//! #2829 review r3/r4: resume and stale-sentinel cleanup remove `.paused`
//! only while it still holds the request they judged. A `pause` of the same
//! run issued in between carries the same `run_id`, so only its `request_id`
//! tells it apart. Each test lands that `pause` inside the production path
//! (`commit_resume_with`, `refuse_fresh_run_over_pause_with`), so a call site
//! that went back to a bare `remove_file` fails here.

use super::tests::{RUN, fleet, paused_home, record};
use super::*;
use crate::cmd::fleet::jobs;
use mur_common::fleet::JobStatus;

/// Write a sentinel for `RUN` the way a fresh `mur fleet pause` would: same
/// run, its own `request_id`.
fn repause(home: &Path, request_id: &str) -> control::PauseRequest {
    std::fs::write(
        control::paused_path(home, "dev"),
        format!("run_id: {RUN}\nrequest_id: {request_id}\nrequested_at: t\n"),
    )
    .unwrap();
    control::pause_request(home, "dev").unwrap()
}

fn channel(home: &Path) -> mur_channel::ChannelService {
    crate::channel_writer::plant_writer_identity(home);
    let svc = mur_channel::ChannelService::open(home).unwrap();
    svc.create_for_fleet(
        "dev",
        "mur",
        &["pm".to_string()],
        mur_channel::service::ChannelOwner::Legacy,
    )
    .unwrap();
    svc
}

#[test]
fn a_pause_issued_inside_the_resume_commit_survives_it() {
    let home = paused_home(None);
    let h = home.path();
    let svc = channel(h);
    let from = resume_from(&admit(h, "dev").unwrap(), None, false).unwrap();
    let admitted = revalidate_under_lock(h, "dev", &from).expect("current");

    let mut newer = None;
    commit_resume_with(&svc, h, "dev", &fleet(), &from, &admitted, &mut || {
        // The record is `Running` again; the operator pauses once more.
        newer = Some(repause(h, "second-pause"));
    });
    let newer = newer.expect("hook ran");
    assert_eq!(
        newer.run_id, admitted.run_id,
        "same run, so run_id cannot tell"
    );
    assert_eq!(
        control::pause_request(h, "dev"),
        Some(newer),
        "the newer request is not the one this resume consumed"
    );
    assert!(
        checkpoint::load(h, "dev", RUN).unwrap().is_none(),
        "committed"
    );
}

#[test]
fn the_resume_commit_removes_the_request_it_admitted() {
    let home = paused_home(None);
    let h = home.path();
    let svc = channel(h);
    let from = resume_from(&admit(h, "dev").unwrap(), None, false).unwrap();
    let admitted = revalidate_under_lock(h, "dev", &from).expect("current");
    commit_resume(&svc, h, "dev", &fleet(), &from, &admitted);
    assert!(!control::paused_path(h, "dev").exists());
    assert!(checkpoint::load(h, "dev", RUN).unwrap().is_none());
}

/// Revalidation reads the request before it re-runs admission, so a request
/// that changed between them can only make a removal skip, never delete a
/// request admission did not see.
#[test]
fn a_replaced_request_is_never_the_admitted_one() {
    let home = paused_home(None);
    let h = home.path();
    let from = resume_from(&admit(h, "dev").unwrap(), None, false).unwrap();
    let first = revalidate_under_lock(h, "dev", &from).expect("current");
    repause(h, "other");
    let second = revalidate_under_lock(h, "dev", &from).expect("still this run's pause");
    assert_ne!(first, second);
    assert!(!control::remove_pause_if_unchanged(h, "dev", &first));
    assert!(control::remove_pause_if_unchanged(h, "dev", &second));
}

/// A fresh run clears the sentinel it judged stale, not one written after
/// that judgement.
#[test]
fn stale_cleanup_leaves_a_request_written_after_its_check() {
    let home = paused_home(None);
    let h = home.path();
    record(h, crate::run_status::State::Failed);
    checkpoint::remove(h, "dev", RUN);
    let mut late = None;
    refuse_fresh_run_over_pause_with(h, "dev", &mut || late = Some(repause(h, "late")))
        .expect("the sentinel it judged was stale");
    assert!(late.is_some(), "hook ran");
    assert_eq!(control::pause_request(h, "dev"), late);
}

#[test]
fn stale_cleanup_removes_the_request_it_judged() {
    let home = paused_home(None);
    let h = home.path();
    record(h, crate::run_status::State::Failed);
    checkpoint::remove(h, "dev", RUN);
    refuse_fresh_run_over_pause_with(h, "dev", &mut || {}).expect("stale");
    assert!(!control::paused_path(h, "dev").exists());
}

/// #2829 review r5: the same window, reached through the real
/// `run_guarded_from` call site instead of the helper. The resumed loop must
/// see the newer request at its first pause check and pause again, under the
/// same run, with that request still on disk.
#[tokio::test]
async fn a_pause_issued_inside_a_guarded_resume_survives_and_pauses_the_run() {
    let home = paused_home(None);
    let h = home.path().to_path_buf();
    let mut job = jobs::enqueue_job(&h, "dev", "held", "cli").unwrap();
    job.status = JobStatus::Running;
    jobs::save_job(&h, "dev", &job).unwrap();
    let mut held = checkpoint::load(&h, "dev", RUN).unwrap().unwrap();
    held.job_id = Some(job.id.clone());
    checkpoint::save(&h, &held).unwrap();
    let from = resume_from(&admit(&h, "dev").unwrap(), None, false).unwrap();
    let hook_home = h.clone();
    COMMIT_HOOK.with(|c| {
        *c.borrow_mut() = Some(Box::new(move || {
            repause(&hook_home, "second-pause");
        }))
    });
    let (stop, _, _) = super::super::run_guarded_from(&h, "dev", None, None, Some(from))
        .await
        .unwrap();
    assert!(
        COMMIT_HOOK.with(|c| c.borrow().is_none()),
        "the guarded resume went through commit_resume"
    );
    let req = control::pause_request(&h, "dev").expect("the newer pause survived");
    assert_eq!(req.request_id.as_deref(), Some("second-pause"));
    assert_eq!(stop, LoopStop::Paused, "the loop honoured the newer pause");
    let rec = crate::run_status::store::load(&h, RUN).unwrap().unwrap();
    assert_eq!(rec.state, crate::run_status::State::Paused);
    // Nothing ran in between, so there is still that iteration to go back to.
    let cp = checkpoint::load(&h, "dev", RUN).unwrap().unwrap();
    assert_eq!((cp.job_id.as_ref(), cp.procedure.len()), (Some(&job.id), 1));

    // And a second resume does: `pm` is not running, so the job fails there.
    let from = resume_from(&cp, None, false).unwrap();
    let (stop, _, _) = super::super::run_guarded_from(&h, "dev", None, None, Some(from))
        .await
        .unwrap();
    assert_eq!(stop, LoopStop::IterationFailed);
    let job = jobs::list_jobs_raw(&h, "dev").unwrap().remove(0);
    assert_eq!(job.status, JobStatus::Failed);
    assert_eq!(job.run_id, Some(format!("{RUN}-2")));
}
