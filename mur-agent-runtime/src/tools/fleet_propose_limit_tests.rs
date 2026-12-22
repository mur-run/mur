//! #3049, #3059: the agent chooses how large its proposal files are and how
//! many it leaves, so the tool bounds both.

use super::*;
use mur_common::fleet_proposal::proposal_id;
use mur_common::fleet_proposal::testing::{Counting, padded_to};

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

    let (mut revision, _) = proposal_of_size(1024);
    revision.fleet_yaml = PROPOSED.replace("task: two", "task: three");
    let (id, body) = (revision.id(), encode(&revision).unwrap());
    let (probe, events, resume) = Probe::new(Some(Event::Written));
    let worker = std::thread::spawn(move || {
        let _probe = probe.install();
        publish(
            &PinnedDir::open(&path).unwrap(),
            "coder",
            "council",
            &id,
            body.as_bytes(),
            PROPOSAL_LOCK_WAIT,
            &AtomicBool::new(false),
        )
    });
    // Held after the revision is written and before anything is retired.
    wait_for(&events, |ev| *ev == Event::Written);
    std::fs::write(&draft, text).unwrap();
    resume.send(()).unwrap();
    worker.join().unwrap().unwrap();
    assert_eq!(for_council(&e), [&*revision.fleet_yaml]);
    assert!(e.proposals().contains(&other), "{:?}", e.proposals());
}
