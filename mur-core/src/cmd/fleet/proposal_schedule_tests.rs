//! #3312: the daemon starts a scheduled fleet only when its `done_when` can be
//! checked, and accepting a proposal writes whatever schedule it carries.

use super::*;

#[test]
fn the_reviewer_is_told_when_the_proposed_schedule_will_not_start_the_fleet() {
    let shown_with = |done_when: &str| {
        let proposed =
            format!("{CURRENT}loop: {{trigger: 'interval:30m', done_when: '{done_when}'}}\n");
        let (tmp, id) = setup(CURRENT, &proposed);
        shown(tmp.path(), &id)
    };
    let refused = shown_with("");
    assert!(refused.contains("schedule will not start it"), "{refused}");
    assert!(refused.contains("mur fleet set-loop council"), "{refused}");
    assert!(!shown_with("queue-empty").contains("will not start"));
}
