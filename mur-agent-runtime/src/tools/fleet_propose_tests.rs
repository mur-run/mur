use super::*;
use mur_common::fleet_proposal::proposal_id;
use mur_common::fleet_proposal::testing::{Counting, padded_to};

const CURRENT: &str = "name: council\nchannel_id: fleet-council\nmembers: [a, b]\n\
procedure:\n  - {id: s, member: a, task: one}\n";
const PROPOSED: &str = "name: council\nchannel_id: fleet-council\nmembers: [a, b]\n\
procedure:\n  - {id: s, member: a, task: two}\n";

struct Env {
    _tmp: tempfile::TempDir,
    tool: FleetProposeTool,
}

fn env() -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let mur_home = tmp.path().join("mur");
    let fleet_dir = mur_home.join("fleets").join("council");
    std::fs::create_dir_all(&fleet_dir).unwrap();
    std::fs::write(fleet_dir.join("fleet.yaml"), CURRENT).unwrap();
    let agent_home = mur_home.join("agents").join("coder");
    std::fs::create_dir_all(&agent_home).unwrap();
    Env {
        tool: FleetProposeTool {
            mur_home,
            agent_home,
            agent_name: "coder".into(),
        },
        _tmp: tmp,
    }
}

impl Env {
    fn proposals(&self) -> Vec<FleetProposal> {
        let dir = self.tool.agent_home.join(FLEET_PROPOSAL_DIR);
        let Ok(rd) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        rd.flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "yaml"))
            .map(|e| serde_yaml_ng::from_str(&std::fs::read_to_string(e.path()).unwrap()).unwrap())
            .collect()
    }

    /// Every proposal file by name with its exact bytes.
    fn files(&self) -> std::collections::BTreeMap<String, Vec<u8>> {
        let dir = self.tool.agent_home.join(FLEET_PROPOSAL_DIR);
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|f| f.path().is_file() && f.path().extension().is_some_and(|x| x == "yaml"))
            .map(|f| {
                let name = f.file_name().to_string_lossy().into_owned();
                (name, std::fs::read(f.path()).unwrap())
            })
            .collect()
    }

    /// Temp files left in the proposal directory; `files` only sees `*.yaml`.
    fn leftover_temps(&self) -> Vec<String> {
        let dir = self.tool.agent_home.join(FLEET_PROPOSAL_DIR);
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|f| f.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect()
    }

    async fn propose(&self, yaml: &str) -> Result<ToolOutput, ToolError> {
        self.tool
            .execute(serde_json::json!({
                "fleet": "council", "fleet_yaml": yaml, "reason": "step s says two"
            }))
            .await
    }
}

#[tokio::test]
async fn a_proposal_lands_in_the_agent_home_and_touches_nothing_else() {
    let e = env();
    let out = e.propose(PROPOSED).await.unwrap();
    assert!(out.text.contains("PROPOSAL"), "{}", out.text);
    assert!(
        out.text.contains("mur fleet proposal accept coder"),
        "{}",
        out.text
    );

    let ps = e.proposals();
    assert_eq!(ps.len(), 1);
    assert_eq!(ps[0].fleet_yaml, PROPOSED);
    assert_eq!(ps[0].base_sha256, content_sha256(CURRENT.as_bytes()));
    assert_eq!(ps[0].reason.as_deref(), Some("step s says two"));
    let on_disk =
        std::fs::read_to_string(e.tool.mur_home.join("fleets/council/fleet.yaml")).unwrap();
    assert_eq!(on_disk, CURRENT, "proposing must never write the fleet");
}

#[tokio::test]
async fn a_file_that_would_not_load_is_refused_up_front() {
    let e = env();
    let bad = PROPOSED.replace("member: a", "member: ghost");
    let err = e.propose(&bad).await.unwrap_err().to_string();
    assert!(err.contains("would not load"), "{err}");
    assert!(e.proposals().is_empty());
}

#[tokio::test]
async fn renaming_or_rechanneling_is_refused() {
    let e = env();
    let err = e
        .propose(&PROPOSED.replace("fleet-council", "fleet-other"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("channel"), "{err}");
    assert!(e.proposals().is_empty());
}

#[tokio::test]
async fn an_unchanged_file_or_a_missing_fleet_is_refused() {
    let e = env();
    assert!(e.propose(CURRENT).await.is_err());
    let err = e
        .tool
        .execute(serde_json::json!({"fleet": "nope", "fleet_yaml": PROPOSED}))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("mur fleet create"), "{err}");
    let err = e
        .tool
        .execute(serde_json::json!({"fleet": "../x", "fleet_yaml": PROPOSED}))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("invalid fleet name"), "{err}");
}

#[tokio::test]
async fn a_revision_replaces_the_draft_it_revises() {
    let e = env();
    e.propose(PROPOSED).await.unwrap();
    let revised = PROPOSED.replace("task: two", "task: three");
    e.propose(&revised).await.unwrap();
    let ps = e.proposals();
    assert_eq!(ps.len(), 1, "one live proposal per fleet");
    assert_eq!(ps[0].fleet_yaml, revised);
}

// ── Review of PR #3009: the agent owns its home, so it can plant symlinks
// there; the tool must never write through one. ──

#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_proposal_dir_is_refused() {
    let e = env();
    let outside = e._tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, e.tool.agent_home.join(FLEET_PROPOSAL_DIR)).unwrap();
    let err = e.propose(PROPOSED).await.unwrap_err().to_string();
    assert!(err.contains("symlink"), "{err}");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_planted_at_the_proposal_path_is_never_followed() {
    let e = env();
    let victim = e._tmp.path().join("victim.txt");
    std::fs::write(&victim, "keep").unwrap();
    // The id is content-derived, so an agent can precompute it — and the
    // timestamp is not part of it.
    let id = mur_common::fleet_proposal::proposal_id(
        "council",
        &content_sha256(CURRENT.as_bytes()),
        PROPOSED,
    );
    let dir = e.tool.agent_home.join(FLEET_PROPOSAL_DIR);
    std::fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(&victim, dir.join(format!("{id}.yaml"))).unwrap();
    e.propose(PROPOSED).await.unwrap();
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    let written = dir.join(format!("{id}.yaml"));
    assert!(
        !std::fs::symlink_metadata(&written)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(e.proposals().len(), 1);
}

thread_local! {
    /// Set by a test to make [`write_no_follow`] fail.
    pub(super) static FAIL_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A revision that fails to publish leaves the earlier proposal pending —
/// the same file, byte for byte, not merely one file.
#[tokio::test]
async fn a_failed_revision_keeps_the_previous_proposal() {
    let e = env();
    e.propose(PROPOSED).await.unwrap();
    let before = e.files();
    // Driven through `publish` on this thread: the injected failure is
    // thread-local and the tool publishes on a blocking-pool thread.
    let dir = PinnedDir::open(&e.tool.agent_home.join(FLEET_PROPOSAL_DIR)).unwrap();
    let (id, body) = proposal_body(&PROPOSED.replace("task: two", "task: three"));
    FAIL_WRITE.with(|c| c.set(true));
    let res = publish(
        &dir,
        "council",
        &id,
        body.as_bytes(),
        PROPOSAL_LOCK_WAIT,
        &AtomicBool::new(false),
    );
    FAIL_WRITE.with(|c| c.set(false));
    let err = res.unwrap_err().to_string();
    assert!(err.contains("injected write failure"), "{err}");
    assert_eq!(e.files(), before, "the earlier proposal survives untouched");
    assert_eq!(
        e.leftover_temps(),
        Vec::<String>::new(),
        "temp file cleaned up"
    );
}

/// Membership changes go through `mur fleet add/remove`, never a proposal.
#[tokio::test]
async fn a_roster_change_is_refused_up_front() {
    let e = env();
    let err = e
        .propose(&PROPOSED.replace("[a, b]", "[a, b, c]"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("mur fleet add council c"), "{err}");
    assert!(e.proposals().is_empty());
}

/// Review of PR #3025: two revisions of one fleet in flight at once. Each
/// used to publish, then retire the other's file as superseded — both
/// reported success and nothing was left pending. Exactly one complete
/// proposal must survive. Driven by probes, not sleeps: A is held after it
/// wrote and before it retires, while B is made to contend. Fails if the
/// per-fleet lock is removed (B then retires A's file, and A retires B's).
#[test]
fn overlapping_revisions_leave_one_complete_proposal() {
    let e = env();
    let dir_path = e.tool.agent_home.join(FLEET_PROPOSAL_DIR);
    std::fs::create_dir_all(&dir_path).unwrap();
    let revisions =
        ["two-a", "two-b"].map(|task| PROPOSED.replace("task: two", &format!("task: {task}")));
    let spawn = |yaml: String, probe: Probe| {
        let dir_path = dir_path.clone();
        std::thread::spawn(move || {
            let _probe = probe.install();
            let (id, body) = proposal_body(&yaml);
            let dir = PinnedDir::open(&dir_path).unwrap();
            let res = publish(
                &dir,
                "council",
                &id,
                body.as_bytes(),
                PROPOSAL_LOCK_WAIT,
                &AtomicBool::new(false),
            );
            // As the tool does, so a B that never waits ends `until_tries`.
            probe_finished(&res);
            res
        })
    };
    let (probe_a, events_a, resume_a) = Probe::new(Some(Event::Written));
    let a = spawn(revisions[0].clone(), probe_a);
    wait_for(&events_a, |ev| *ev == Event::Written);
    let (probe_b, events_b, _) = Probe::new(None);
    let b = spawn(revisions[1].clone(), probe_b);
    // B has found the lock held, or (lock removed) already finished.
    until_tries(&events_b, 2);
    resume_a.send(()).unwrap();
    a.join().unwrap().unwrap();
    b.join().unwrap().unwrap();
    let ps = e.proposals();
    assert_eq!(ps.len(), 1, "exactly one revision stays pending: {ps:?}");
    assert!(revisions.contains(&ps[0].fleet_yaml), "{ps:?}");
}

/// Review of PR #3039: the per-fleet lock is a file the agent owns, so it can
/// hold it forever. A revision must then fail with a clear error within its
/// wait, not block the runtime's worker thread indefinitely.
#[test]
fn a_lock_held_by_someone_else_times_out_instead_of_hanging() {
    let e = env();
    let dir_path = e.tool.agent_home.join(FLEET_PROPOSAL_DIR);
    std::fs::create_dir_all(&dir_path).unwrap();
    let dir = PinnedDir::open(&dir_path).unwrap();
    let held = fleet_lock(&dir, "council").unwrap();
    fs2::FileExt::lock_exclusive(&held).unwrap();
    // On its own thread, so an unbounded wait fails here instead of hanging
    // the test run.
    let wait = Duration::from_millis(200);
    let (tx, rx) = std::sync::mpsc::channel();
    let started = Instant::now();
    std::thread::spawn(move || {
        tx.send(publish(
            &dir,
            "council",
            "x",
            b"body",
            wait,
            &AtomicBool::new(false),
        ))
    });
    let res = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("bounded wait");
    assert!(started.elapsed() >= wait, "gave up without waiting");
    let err = res.unwrap_err();
    assert!(err.to_string().contains("try again"), "{err}");
    assert!(e.proposals().is_empty(), "nothing published while locked");
}

/// The other half of a bounded wait: a lock let go before the wait runs out
/// is taken, and the revision lands. `Try` is signalled before each attempt,
/// so the lock is released only on the second one — proof the first found it
/// held. A try-once lock never sends a second `Try` and fails here.
#[test]
fn a_lock_released_in_time_is_waited_for() {
    let e = env();
    let dir_path = e.tool.agent_home.join(FLEET_PROPOSAL_DIR);
    std::fs::create_dir_all(&dir_path).unwrap();
    let dir = PinnedDir::open(&dir_path).unwrap();
    let held = fleet_lock(&dir, "council").unwrap();
    fs2::FileExt::lock_exclusive(&held).unwrap();
    let (probe, events, _) = Probe::new(None);
    let (_, body) = proposal_body(PROPOSED);
    let worker = std::thread::spawn(move || {
        let _probe = probe.install();
        publish(
            &dir,
            "council",
            "x",
            body.as_bytes(),
            Duration::from_secs(5),
            &AtomicBool::new(false),
        )
    });
    assert_eq!(until_tries(&events, 2), Event::Try);
    drop(held);
    worker.join().unwrap().unwrap();
    assert_eq!(e.proposals().len(), 1);
}

/// Serialised like the tool serialises it, so retire logic reads it as real.
fn proposal_body(yaml: &str) -> (String, String) {
    let p = FleetProposal {
        fleet: "council".into(),
        base_sha256: content_sha256(CURRENT.as_bytes()),
        fleet_yaml: yaml.into(),
        reason: None,
        reply_to: None,
        proposed_at: "2026-01-01T00:00:00Z".into(),
    };
    (p.id(), serde_yaml_ng::to_string(&p).unwrap())
}

/// What a probed [`publish`] reports, in order.
#[derive(Debug, PartialEq)]
pub(super) enum Event {
    /// About to try the lock.
    Try,
    /// Holds the lock; nothing written yet.
    Locked,
    /// The revision is on disk; earlier drafts not yet retired.
    Written,
    /// The blocking publish returned (`Err` carries the message).
    Finished(Result<(), String>),
}

struct ProbeInner {
    events: std::sync::Mutex<std::sync::mpsc::Sender<Event>>,
    /// The event after which the worker stops until resumed, if any.
    pause_at: Option<Event>,
    resume: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

/// Per-call test hook: lets a test see exactly where a publish is and hold it
/// there, instead of guessing with sleeps. Thread-local, carried by the tool
/// onto its blocking thread, so parallel tests never see each other's.
#[derive(Clone)]
pub(super) struct Probe(std::sync::Arc<ProbeInner>);

thread_local! {
    static PROBE: std::cell::RefCell<Option<Probe>> = const { std::cell::RefCell::new(None) };
}

/// Clears this thread's probe when dropped.
pub(super) struct ProbeGuard;

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        PROBE.with(|p| p.borrow_mut().take());
    }
}

/// How long a test waits for a probe event before failing instead of hanging.
const PROBE_WAIT: Duration = Duration::from_secs(5);

impl Probe {
    fn new(
        pause_at: Option<Event>,
    ) -> (
        Self,
        std::sync::mpsc::Receiver<Event>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (tx, events) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let inner = ProbeInner {
            events: std::sync::Mutex::new(tx),
            pause_at,
            resume: std::sync::Mutex::new(resume_rx),
        };
        (Self(std::sync::Arc::new(inner)), events, resume_tx)
    }

    pub(super) fn current() -> Option<Self> {
        PROBE.with(|p| p.borrow().clone())
    }

    pub(super) fn install(self) -> ProbeGuard {
        PROBE.with(|p| *p.borrow_mut() = Some(self));
        ProbeGuard
    }

    /// Report `ev`; stop here if it is the pause point.
    fn emit(&self, ev: Event) {
        let pause = self.0.pause_at.as_ref() == Some(&ev);
        let _ = self.0.events.lock().unwrap().send(ev);
        if pause {
            // Bounded: a test that never resumes fails, it does not hang.
            let _ = self.0.resume.lock().unwrap().recv_timeout(PROBE_WAIT);
        }
    }
}

pub(super) fn probe_try() {
    if let Some(p) = Probe::current() {
        p.emit(Event::Try);
    }
}

pub(super) fn probe_locked() {
    if let Some(p) = Probe::current() {
        p.emit(Event::Locked);
    }
}

pub(super) fn probe_written() {
    if let Some(p) = Probe::current() {
        p.emit(Event::Written);
    }
}

pub(super) fn probe_finished(res: &Result<(), ToolError>) {
    if let Some(p) = Probe::current() {
        p.emit(Event::Finished(
            res.as_ref().map(|_| ()).map_err(|e| e.to_string()),
        ));
    }
}

fn next_event(events: &std::sync::mpsc::Receiver<Event>) -> Event {
    wait_for(events, |_| true)
}

/// Skip events until one that `want` accepts. One deadline for the whole
/// wait, not per event: a worker retrying every poll cannot keep extending it.
fn wait_for(
    events: &std::sync::mpsc::Receiver<Event>,
    mut want: impl FnMut(&Event) -> bool,
) -> Event {
    let deadline = Instant::now() + PROBE_WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let ev = match events.recv_timeout(left) {
            Ok(ev) => ev,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("no expected probe event before PROBE_WAIT ran out")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the worker exited without the expected probe event")
            }
        };
        if want(&ev) {
            return ev;
        }
    }
}

/// Wait for the `n`th `Try`, or for the call to finish first.
fn until_tries(events: &std::sync::mpsc::Receiver<Event>, n: usize) -> Event {
    let mut tries = 0;
    wait_for(events, |ev| match ev {
        Event::Try => {
            tries += 1;
            tries == n
        }
        Event::Finished(_) => true,
        _ => false,
    })
}

/// Poll `fut` exactly once, so the tool spawns its blocking publish.
async fn poll_once<F: std::future::Future>(fut: &mut std::pin::Pin<Box<F>>) {
    tokio::select! {
        biased;
        _ = fut.as_mut() => panic!("the call finished before the test could cancel it"),
        () = std::future::ready(()) => {}
    }
}

/// Review of PR #3042: cancelling a turn drops the tool future, not the
/// blocking publish. A call cancelled after it took the lock — past the wait
/// loop's own check — must still write nothing: it could overwrite a newer
/// revision. Fails if the check after the lock is removed.
#[tokio::test]
async fn a_revision_cancelled_once_it_holds_the_lock_writes_nothing() {
    let e = env();
    e.propose(PROPOSED).await.unwrap();
    let before = e.files();
    let (probe, events, resume) = Probe::new(Some(Event::Locked));
    let _probe = probe.install();
    let revised = PROPOSED.replace("task: two", "task: three");
    let mut call = Box::pin(e.propose(&revised));
    poll_once(&mut call).await;
    wait_for(&events, |ev| *ev == Event::Locked);
    drop(call);
    resume.send(()).unwrap();
    let done = wait_for(&events, |ev| matches!(ev, Event::Finished(_)));
    let Event::Finished(Err(err)) = done else {
        panic!("a cancelled call published: {done:?}");
    };
    assert!(err.contains("cancelled"), "{err}");
    assert_eq!(e.files(), before, "the earlier proposal is untouched");
    // The cancelled call let go of the lock: a retry goes straight through.
    drop(_probe);
    e.propose(&revised).await.unwrap();
    let ps = e.proposals();
    assert_eq!(ps.len(), 1);
    assert_eq!(ps[0].fleet_yaml, revised);
}

/// A call cancelled while another holds the lock stops waiting at once — it
/// finishes while the lock is still held — and never publishes afterwards.
/// Fails if the wait loop stops checking for cancellation.
#[tokio::test]
async fn a_revision_cancelled_while_waiting_gives_up_before_the_lock_frees() {
    let e = env();
    e.propose(PROPOSED).await.unwrap();
    let before = e.files();
    let dir_path = e.tool.agent_home.join(FLEET_PROPOSAL_DIR);
    let held = fleet_lock(&PinnedDir::open(&dir_path).unwrap(), "council").unwrap();
    fs2::FileExt::lock_exclusive(&held).unwrap();
    let (probe, events, _) = Probe::new(None);
    let _probe = probe.install();
    let revised = PROPOSED.replace("task: two", "task: three");
    let mut call = Box::pin(e.propose(&revised));
    poll_once(&mut call).await;
    assert_eq!(next_event(&events), Event::Try, "contending for the lock");
    drop(call);
    // One `PROBE_WAIT` for the whole wait, shorter than `PROPOSAL_LOCK_WAIT`:
    // only a cancel, not the lock timeout, finishes the call in time.
    let done = wait_for(&events, |ev| matches!(ev, Event::Finished(_)));
    let Event::Finished(Err(err)) = done else {
        panic!("a cancelled call published: {done:?}");
    };
    assert!(err.contains("cancelled"), "{err}");
    drop(held);
    assert_eq!(e.files(), before, "the earlier proposal is untouched");
}

/// The same guarantee as a failed write, through the tool: a real write
/// failure (a directory sits where the revision goes) is reported and loses
/// nothing — the earlier proposal's file and bytes are unchanged.
#[tokio::test]
async fn a_revision_the_tool_cannot_write_is_reported() {
    let e = env();
    e.propose(PROPOSED).await.unwrap();
    let before = e.files();
    let revised = PROPOSED.replace("task: two", "task: three");
    let id = mur_common::fleet_proposal::proposal_id(
        "council",
        &content_sha256(CURRENT.as_bytes()),
        &revised,
    );
    let dir = e.tool.agent_home.join(FLEET_PROPOSAL_DIR);
    std::fs::create_dir(dir.join(format!("{id}.yaml"))).unwrap();
    let err = e.propose(&revised).await.unwrap_err().to_string();
    assert!(err.contains("write proposal"), "{err}");
    assert_eq!(e.files(), before, "the earlier proposal survives untouched");
    assert_eq!(
        e.leftover_temps(),
        Vec::<String>::new(),
        "temp file cleaned up"
    );
}

/// A clock the test steps by hand; `sleep` advances it.
struct FakeClock(std::cell::Cell<Instant>);

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        self.0.get()
    }
    fn sleep(&self, d: Duration) {
        self.0.set(self.0.get() + d);
    }
}

/// Review of PR #3042: `wait` is a hard bound. No attempt starts at or after
/// the deadline, and the last sleep stops at it rather than overshooting.
#[test]
fn no_lock_attempt_starts_at_or_after_the_deadline() {
    let start = Instant::now();
    let clock = FakeClock(std::cell::Cell::new(start));
    let wait = PROPOSAL_LOCK_POLL * 2 + PROPOSAL_LOCK_POLL / 2;
    let deadline = start + wait;
    let mut tries = Vec::new();
    let res = retry_lock("council", wait, &AtomicBool::new(false), &clock, || {
        tries.push(clock.now());
        Ok(false)
    });
    assert!(res.unwrap_err().to_string().contains("try again"));
    assert!(
        tries.iter().all(|t| *t < deadline),
        "tried at/after the deadline"
    );
    assert_eq!(tries.len(), 3, "one try per poll inside the wait");
    assert_eq!(clock.now(), deadline, "slept past the deadline");
}

/// A lock that frees only once the wait is over is never taken: the call
/// reports busy instead of succeeding late.
#[test]
fn a_lock_freed_after_the_deadline_is_not_taken() {
    let start = Instant::now();
    let clock = FakeClock(std::cell::Cell::new(start));
    let wait = PROPOSAL_LOCK_POLL * 2 + PROPOSAL_LOCK_POLL / 2;
    let deadline = start + wait;
    let res = retry_lock("council", wait, &AtomicBool::new(false), &clock, || {
        Ok(clock.now() >= deadline)
    });
    let err = res.expect_err("took the lock after the wait ran out");
    assert!(err.to_string().contains("try again"), "{err}");
}

/// A zero wait still makes exactly one attempt — at the deadline itself —
/// and never sleeps.
#[test]
fn a_zero_wait_tries_once_at_the_deadline() {
    let start = Instant::now();
    let clock = FakeClock(std::cell::Cell::new(start));
    let mut tries = Vec::new();
    let res = retry_lock(
        "council",
        Duration::ZERO,
        &AtomicBool::new(false),
        &clock,
        || {
            tries.push(clock.now());
            Ok(false)
        },
    );
    assert!(res.unwrap_err().to_string().contains("try again"));
    assert_eq!(tries, vec![start], "one try, at the deadline");
    assert_eq!(clock.now(), start, "slept with no wait left");
}

/// Cancelled while the lock is held: the loop stops after the attempt in
/// flight instead of polling out the wait. Milliseconds, not a 10 s lock wait.
#[test]
fn a_cancel_during_the_wait_stops_the_retries() {
    let clock = FakeClock(std::cell::Cell::new(Instant::now()));
    let cancelled = AtomicBool::new(false);
    let mut tries = 0;
    let res = retry_lock("council", PROPOSAL_LOCK_WAIT, &cancelled, &clock, || {
        tries += 1;
        cancelled.store(true, Ordering::SeqCst);
        Ok(false)
    });
    assert!(res.unwrap_err().to_string().contains("cancelled"));
    assert_eq!(tries, 1, "kept trying after the cancel");
}

// ── #3049: proposal files are bounded. ──

/// A proposal for `council`, and its file text of exactly `size` bytes.
fn proposal_of_size(size: usize) -> (FleetProposal, String) {
    let p = FleetProposal {
        fleet: "council".into(),
        base_sha256: content_sha256(CURRENT.as_bytes()),
        fleet_yaml: PROPOSED.into(),
        reason: None,
        reply_to: None,
        proposed_at: "2026-01-01T00:00:00Z".into(),
    };
    padded_to(p, size)
}

/// At the limit a proposal is written, and a later one still retires it: the
/// tool can read back everything it is willing to write. Driven through
/// `encode` and `publish` because `execute` stamps the current time, whose
/// text length varies.
#[tokio::test]
async fn a_proposal_exactly_at_the_limit_is_written_and_later_retired() {
    let e = env();
    let (at, _) = proposal_of_size(FLEET_PROPOSAL_MAX_BYTES);
    let body = encode(&at).unwrap();
    let dir = pin_proposal_dir(&e.tool.agent_home.join(FLEET_PROPOSAL_DIR)).unwrap();
    let cancelled = AtomicBool::new(false);
    publish(
        &dir,
        "council",
        &at.id(),
        body.as_bytes(),
        PROPOSAL_LOCK_WAIT,
        &cancelled,
    )
    .unwrap();
    assert_eq!(e.proposals(), [at]);

    let revised = PROPOSED.replace("task: two", "task: three");
    e.propose(&revised).await.unwrap();
    let ps = e.proposals();
    assert_eq!(ps.len(), 1);
    assert_eq!(ps[0].fleet_yaml, revised);

    let (over, _) = proposal_of_size(FLEET_PROPOSAL_MAX_BYTES + 1);
    assert!(encode(&over).is_err());
}

#[test]
fn retiring_drafts_stops_reading_at_the_limit() {
    use std::io::Read;
    let size = 4 * FLEET_PROPOSAL_MAX_BYTES as u64;
    let mut r = Counting::new(std::io::repeat(b'x').take(size));
    assert!(!proposes_for(&mut r, "council"));
    assert!(
        r.read <= FLEET_PROPOSAL_MAX_BYTES + 1,
        "read {} bytes",
        r.read
    );
}

#[tokio::test]
async fn an_oversized_proposal_is_refused_and_the_earlier_one_stays() {
    let e = env();
    e.propose(PROPOSED).await.unwrap();
    let big = format!(
        "{}# {}\n",
        PROPOSED.replace("task: two", "task: three"),
        "x".repeat(FLEET_PROPOSAL_MAX_BYTES)
    );
    let err = e.propose(&big).await.unwrap_err().to_string();
    assert!(err.contains("too large"), "{err}");
    assert!(err.contains(&FLEET_PROPOSAL_MAX_BYTES.to_string()), "{err}");
    let ps = e.proposals();
    assert_eq!(ps.len(), 1);
    assert_eq!(ps[0].fleet_yaml, PROPOSED);
}

/// An oversized file is left for the user to decline, and does not stop the
/// ordinary earlier draft beside it from being retired.
#[tokio::test]
async fn retiring_drafts_skips_an_oversized_file() {
    let e = env();
    e.propose(PROPOSED).await.unwrap();
    let dir = e.tool.agent_home.join(FLEET_PROPOSAL_DIR);
    let (over, text) = proposal_of_size(FLEET_PROPOSAL_MAX_BYTES + 1);
    // Another base, so its id differs from the draft proposed above.
    let id = proposal_id(&over.fleet, "another base", &over.fleet_yaml);
    let big = dir.join(format!("{id}.yaml"));
    std::fs::write(&big, text).unwrap();
    let revised = PROPOSED.replace("task: two", "task: three");
    e.propose(&revised).await.unwrap();
    assert!(big.exists(), "an unread file is never deleted on a guess");
    std::fs::remove_file(&big).unwrap();
    let ps = e.proposals();
    assert_eq!(ps.len(), 1);
    assert_eq!(ps[0].fleet_yaml, revised);
}
