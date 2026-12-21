//! #3006: the undeclared-`depends_on` warning is posted once per run, not
//! once per iteration. Drives `run_guarded` through two iterations against a
//! fake member on a unix socket, so gated behind `MUR_TEST_SOCKETS=1` like
//! the other socket tests.

use mur_channel::ChannelService;
use mur_common::channel::EventKind;

use super::budget_stop_tests::{CHANNEL, MEMBER, home, serve, sockets_enabled};
use super::*;

#[tokio::test]
async fn a_two_iteration_run_posts_the_warning_once() {
    if !sockets_enabled("a_two_iteration_run_posts_the_warning_once") {
        return;
    }
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_FLEET_COST_PER_1K");
    let dir = home("sub", "sub");
    let home = dir.path();
    // `home()` saves the budget tests' one-step fleet; this test needs a
    // procedure with undeclared step refs, so it deliberately overwrites that
    // fleet (same name, channel and member, so the fixture's identities and
    // fake member still apply).
    // Two steps that mention each other without depends_on, and a
    // queue-empty loop: one iteration per queued job, then the run drains.
    let fleet: Fleet = serde_yaml::from_str(&format!(
        "name: dev\nchannel_id: {CHANNEL}\nmembers: [{MEMBER}]\ngoal: g\n\
         procedure:\n  - {{id: x, member: {MEMBER}, task: 'see y'}}\n  \
         - {{id: y, member: {MEMBER}, task: 'see x'}}\n\
         loop:\n  done_when: queue-empty\n"
    ))
    .unwrap();
    crate::cmd::fleet::store::save_fleet(home, &fleet).unwrap();
    // The note is the formatter's stderr text minus the trailing newline;
    // derive it rather than pin a copy of the wording.
    let mut expected = Vec::new();
    crate::cmd::fleet::step_refs_warn::write_undeclared_step_refs(&fleet, &mut expected);
    let expected = String::from_utf8(expected).unwrap();
    let expected = expected.trim_end_matches('\n');
    assert_eq!(expected.lines().count(), 2, "two warnings: {expected}");
    let member = serve(home, MEMBER, "done", None, || {});
    for job in ["job-1", "job-2"] {
        crate::cmd::fleet::jobs::enqueue_job(home, "dev", job, "cli").unwrap();
    }

    let (stop, iterations, _) = run_guarded(home, "dev", None, None, None, None, None, None)
        .await
        .unwrap();

    assert_eq!((stop, iterations), (LoopStop::QueueDrained, 2));
    assert_eq!(
        member.load(std::sync::atomic::Ordering::SeqCst),
        4,
        "both steps ran in both iterations"
    );
    let warnings: Vec<_> = ChannelService::open(home)
        .unwrap()
        .load_events(CHANNEL)
        .unwrap()
        .into_iter()
        .filter(|e| {
            e.payload
                .get("text")
                .and_then(|t| t.as_str())
                .is_some_and(|t| t.contains("warning: fleet 'dev'"))
        })
        .collect();
    assert_eq!(warnings.len(), 1, "one note per run: {warnings:#?}");
    assert_eq!(warnings[0].kind, EventKind::Note);
    assert_eq!(warnings[0].actor, ChannelActor::System);
    assert_eq!(warnings[0].payload["text"].as_str(), Some(expected));
}
