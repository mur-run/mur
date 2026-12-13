//! #2829 review r3: resume removes `.paused` only while it still holds the
//! request the resume admitted. A `pause` of the same run issued once the
//! record is `Running` again carries the same `run_id`, so only its
//! `request_id` tells it apart from the request being consumed.

use super::tests::{RUN, paused_home};
use super::*;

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

#[test]
fn a_pause_issued_after_resume_reopened_the_run_survives_its_cleanup() {
    let home = paused_home(None);
    let h = home.path();
    let from = resume_from(&admit(h, "dev").unwrap(), None, false).unwrap();
    let admitted = revalidate_under_lock(h, "dev", &from).expect("current");
    assert_eq!(admitted.run_id, RUN);

    // The resume flips the record to `Running`, and the operator pauses
    // again before the resume gets to remove the sentinel.
    let newer = repause(h, "second-pause");
    assert_eq!(
        newer.run_id, admitted.run_id,
        "same run, so run_id cannot tell"
    );

    assert!(
        !control::remove_pause_if_unchanged(h, "dev", &admitted),
        "the newer request is not the one this resume consumed"
    );
    assert_eq!(control::pause_request(h, "dev"), Some(newer));
}

#[test]
fn resume_removes_the_request_it_admitted() {
    let home = paused_home(None);
    let h = home.path();
    let from = resume_from(&admit(h, "dev").unwrap(), None, false).unwrap();
    let admitted = revalidate_under_lock(h, "dev", &from).expect("current");
    assert!(control::remove_pause_if_unchanged(h, "dev", &admitted));
    assert!(!control::paused_path(h, "dev").exists());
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

/// A stale sentinel a fresh run clears is the one it judged stale: a request
/// written after that judgement is left for its own run.
#[test]
fn stale_cleanup_leaves_a_request_written_after_its_check() {
    let home = paused_home(None);
    let h = home.path();
    let seen = control::pause_request(h, "dev").unwrap();
    repause(h, "late");
    assert!(!control::remove_pause_if_unchanged(h, "dev", &seen));
    assert!(control::paused_path(h, "dev").exists());
}
