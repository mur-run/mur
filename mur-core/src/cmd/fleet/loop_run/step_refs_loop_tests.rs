//! #3006: the undeclared-`depends_on` warning is posted once per run, not
//! once per iteration. Drives `run_guarded` through two iterations against a
//! fake member on a unix socket, so gated behind `MUR_TEST_SOCKETS=1` like
//! the other socket tests.

use mur_channel::ChannelService;
use mur_common::channel::EventKind;

use super::budget_stop_tests::{CHANNEL, MEMBER, home, serve, sockets_enabled};
use super::*;

/// Text every undeclared-`depends_on` warning line carries.
const WARNING: &str = "in depends_on, so it will not receive";

#[tokio::test]
async fn a_two_iteration_run_posts_the_warning_once() {
    if !sockets_enabled("a_two_iteration_run_posts_the_warning_once") {
        return;
    }
    let dir = home("sub", "sub");
    let home = dir.path();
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
                .is_some_and(|t| t.contains(WARNING))
        })
        .collect();
    assert_eq!(warnings.len(), 1, "one note per run: {warnings:#?}");
    assert_eq!(warnings[0].kind, EventKind::Note);
    assert_eq!(warnings[0].actor, ChannelActor::System);
    let text = warnings[0].payload["text"].as_str().unwrap();
    assert_eq!(text.matches(WARNING).count(), 2, "{text}");
}
