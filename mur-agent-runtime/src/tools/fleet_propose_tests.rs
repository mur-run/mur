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

/// A revision that fails to publish leaves the earlier proposal pending.
#[tokio::test]
async fn a_failed_revision_keeps_the_previous_proposal() {
    let e = env();
    e.propose(PROPOSED).await.unwrap();
    // Driven through `publish` on this thread: the injected failure is
    // thread-local and the tool publishes on a blocking-pool thread.
    let dir = PinnedDir::open(&e.tool.agent_home.join(FLEET_PROPOSAL_DIR)).unwrap();
    let revised = PROPOSED.replace("task: two", "task: three");
    let id = mur_common::fleet_proposal::proposal_id(
        "council",
        &content_sha256(CURRENT.as_bytes()),
        &revised,
    );
    FAIL_WRITE.with(|c| c.set(true));
    let res = publish(
        &dir,
        "coder",
        "council",
        &id,
        revised.as_bytes(),
        PROPOSAL_LOCK_WAIT,
        &AtomicBool::new(false),
    );
    FAIL_WRITE.with(|c| c.set(false));
    let err = res.unwrap_err().to_string();
    assert!(err.contains("injected write failure"), "{err}");
    let ps = e.proposals();
    assert_eq!(ps.len(), 1, "the earlier proposal survives");
    assert_eq!(ps[0].fleet_yaml, PROPOSED);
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

thread_local! {
    /// Set by a test to hold [`publish`] between writing the revision and
    /// retiring the drafts it supersedes, widening the race window.
    static PAUSE_BEFORE_SUPERSEDE: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
    /// Set by a test to act at that same point.
    static AT_PAUSE: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

pub(super) fn pause_before_supersede() {
    if let Some(act) = AT_PAUSE.with(std::cell::Cell::take) {
        act();
    }
    if let Some(d) = PAUSE_BEFORE_SUPERSEDE.with(std::cell::Cell::get) {
        std::thread::sleep(d);
    }
}

/// Review of PR #3025: two revisions of one fleet in flight at once. Each
/// used to publish, then retire the other's file as superseded — both
/// reported success and nothing was left pending. Exactly one complete
/// proposal must survive.
#[test]
fn overlapping_revisions_leave_one_complete_proposal() {
    use std::sync::{Arc, Barrier};
    let e = env();
    let dir_path = e.tool.agent_home.join(FLEET_PROPOSAL_DIR);
    std::fs::create_dir_all(&dir_path).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let revisions =
        ["two-a", "two-b"].map(|task| PROPOSED.replace("task: two", &format!("task: {task}")));
    let handles: Vec<_> = revisions
        .iter()
        .cloned()
        .map(|yaml| {
            let (dir_path, barrier) = (dir_path.clone(), barrier.clone());
            std::thread::spawn(move || {
                let p = FleetProposal {
                    fleet: "council".into(),
                    base_sha256: content_sha256(CURRENT.as_bytes()),
                    fleet_yaml: yaml,
                    reason: None,
                    reply_to: None,
                    proposed_at: "2026-01-01T00:00:00Z".into(),
                };
                let body = serde_yaml_ng::to_string(&p).unwrap();
                let dir = PinnedDir::open(&dir_path).unwrap();
                PAUSE_BEFORE_SUPERSEDE.with(|c| c.set(Some(std::time::Duration::from_millis(200))));
                barrier.wait();
                publish(
                    &dir,
                    "coder",
                    "council",
                    &p.id(),
                    body.as_bytes(),
                    PROPOSAL_LOCK_WAIT,
                    &AtomicBool::new(false),
                )
                .unwrap();
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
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
            "coder",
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
/// is taken, and the revision lands. Fails against a try-once lock.
#[test]
fn a_lock_released_in_time_is_waited_for() {
    let e = env();
    let dir_path = e.tool.agent_home.join(FLEET_PROPOSAL_DIR);
    std::fs::create_dir_all(&dir_path).unwrap();
    let dir = PinnedDir::open(&dir_path).unwrap();
    let held = fleet_lock(&dir, "council").unwrap();
    fs2::FileExt::lock_exclusive(&held).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let p = FleetProposal {
        fleet: "council".into(),
        base_sha256: content_sha256(CURRENT.as_bytes()),
        fleet_yaml: PROPOSED.into(),
        reason: None,
        reply_to: None,
        proposed_at: "2026-01-01T00:00:00Z".into(),
    };
    let body = serde_yaml_ng::to_string(&p).unwrap();
    let worker = std::thread::spawn(move || {
        tx.send(publish(
            &dir,
            "coder",
            "council",
            "x",
            body.as_bytes(),
            Duration::from_secs(5),
            &AtomicBool::new(false),
        ))
    });
    std::thread::sleep(PROPOSAL_LOCK_POLL * 3);
    drop(held);
    rx.recv_timeout(Duration::from_secs(5))
        .expect("bounded wait")
        .unwrap();
    worker.join().unwrap().unwrap();
    assert_eq!(e.proposals().len(), 1);
}

/// Review of PR #3042: cancelling a turn drops the tool future, not the
/// blocking publish. Once the lock frees, the cancelled revision must not land
/// — it could overwrite a newer one.
#[tokio::test]
async fn a_cancelled_revision_is_never_published() {
    let e = env();
    let dir_path = e.tool.agent_home.join(FLEET_PROPOSAL_DIR);
    std::fs::create_dir_all(&dir_path).unwrap();
    let held = fleet_lock(&PinnedDir::open(&dir_path).unwrap(), "council").unwrap();
    fs2::FileExt::lock_exclusive(&held).unwrap();
    let call = tokio::time::timeout(Duration::from_millis(200), e.propose(PROPOSED));
    assert!(call.await.is_err(), "still waiting on the lock");
    drop(held);
    tokio::time::sleep(PROPOSAL_LOCK_POLL * 10).await;
    assert!(e.proposals().is_empty(), "{:?}", e.proposals());
}

/// The same guarantee as above, through the tool: a real write failure (a
/// directory sits where the revision goes) is reported and loses nothing.
#[tokio::test]
async fn a_revision_the_tool_cannot_write_is_reported() {
    let e = env();
    e.propose(PROPOSED).await.unwrap();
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
    let kept = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|f| f.path().is_file() && f.path().extension().is_some_and(|x| x == "yaml"))
        .count();
    assert_eq!(kept, 1, "the earlier proposal survives");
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
        "coder",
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

// ── #3059: so is the number of them. ──

/// Write `n` proposals for a fleet other than `council`.
fn fill(e: &Env, n: usize) -> std::path::PathBuf {
    let dir = e.tool.agent_home.join(FLEET_PROPOSAL_DIR);
    std::fs::create_dir_all(&dir).unwrap();
    let p = FleetProposal {
        fleet: "other".into(),
        base_sha256: "base".into(),
        fleet_yaml: "name: other".into(),
        reason: None,
        reply_to: None,
        proposed_at: "2026-01-01T00:00:00Z".into(),
    };
    let text = serde_yaml_ng::to_string(&p).unwrap();
    for i in 0..n {
        std::fs::write(dir.join(format!("{i:032x}.yaml")), &text).unwrap();
    }
    dir
}

fn for_council(e: &Env) -> Vec<String> {
    let ps = e.proposals().into_iter();
    ps.filter(|p| p.fleet == "council")
        .map(|p| p.fleet_yaml)
        .collect()
}

#[tokio::test]
async fn a_directory_filled_exactly_to_the_limit_still_takes_a_revision() {
    let e = env();
    fill(&e, FLEET_PROPOSAL_MAX_FILES - 1);
    e.propose(PROPOSED).await.unwrap();
    assert_eq!(e.proposals().len(), FLEET_PROPOSAL_MAX_FILES);
    let revised = PROPOSED.replace("task: two", "task: three");
    e.propose(&revised).await.unwrap();
    assert_eq!(for_council(&e), [revised]);
    assert_eq!(e.proposals().len(), FLEET_PROPOSAL_MAX_FILES);
}

#[tokio::test]
async fn a_proposal_that_would_pass_the_file_limit_is_refused() {
    let e = env();
    fill(&e, FLEET_PROPOSAL_MAX_FILES);
    let err = e.propose(PROPOSED).await.unwrap_err().to_string();
    assert!(err.contains("nothing was proposed"), "{err}");
    assert!(
        err.contains("mur fleet proposal decline coder --all"),
        "{err}"
    );
    assert!(for_council(&e).is_empty());
    assert_eq!(e.proposals().len(), FLEET_PROPOSAL_MAX_FILES);
}

/// An earlier draft may be among the files that are not read, so a revision
/// must not land beside it.
#[tokio::test]
async fn a_directory_over_the_limit_refuses_a_revision_and_keeps_the_drafts() {
    let e = env();
    let dir = fill(&e, FLEET_PROPOSAL_MAX_FILES + 1);
    // One draft sorts within the limit, one past it. Settling for the first
    // would leave the second pending beside the revision.
    let (draft, text) = proposal_of_size(1024);
    for id in ["0".repeat(32), "f".repeat(32)] {
        std::fs::write(dir.join(format!("{id}.yaml")), &text).unwrap();
    }
    let revised = PROPOSED.replace("task: two", "task: three");
    let err = e.propose(&revised).await.unwrap_err().to_string();
    assert!(err.contains("nothing was proposed"), "{err}");
    assert_eq!(for_council(&e), [&*draft.fleet_yaml, &*draft.fleet_yaml]);
}

#[tokio::test]
async fn files_that_are_not_proposals_do_not_count_towards_the_limit() {
    let e = env();
    let dir = fill(&e, FLEET_PROPOSAL_MAX_FILES - 1);
    for i in 0..5 {
        std::fs::write(dir.join(format!("note-{i}.txt")), "x").unwrap();
    }
    e.propose(PROPOSED).await.unwrap();
    assert_eq!(for_council(&e), [PROPOSED]);
}

/// Review of PR #3062: a file is retired for what it holds when it is removed,
/// not for what it held before the revision was written.
#[tokio::test]
async fn a_draft_replaced_during_the_write_is_not_retired() {
    let e = env();
    e.propose(PROPOSED).await.unwrap();
    let path = e.tool.agent_home.join(FLEET_PROPOSAL_DIR);
    let base = content_sha256(CURRENT.as_bytes());
    let draft = path.join(format!("{}.yaml", proposal_id("council", &base, PROPOSED)));
    let (mut other, _) = proposal_of_size(1024);
    other.fleet = "other".into();
    let text = serde_yaml_ng::to_string(&other).unwrap();
    assert!(draft.exists());
    AT_PAUSE.with(|c| c.set(Some(Box::new(move || std::fs::write(draft, text).unwrap()))));

    let (mut revision, _) = proposal_of_size(1024);
    revision.fleet_yaml = PROPOSED.replace("task: two", "task: three");
    publish(
        &PinnedDir::open(&path).unwrap(),
        "coder",
        "council",
        &revision.id(),
        encode(&revision).unwrap().as_bytes(),
        PROPOSAL_LOCK_WAIT,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(for_council(&e), [&*revision.fleet_yaml]);
    assert!(e.proposals().contains(&other), "{:?}", e.proposals());
}
