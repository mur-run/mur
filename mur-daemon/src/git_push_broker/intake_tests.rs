//! What a panic while serving one request may and may not affect (#3341).

use super::*;
use mur_git_broker::request_file::write_request;
use std::cell::Cell;

const AGENT: &str = "bob";
const POISON: &str = "poison";

fn home() -> (tempfile::TempDir, AgentIdentity) {
    let h = tempfile::tempdir().unwrap();
    let id = AgentIdentity::generate();
    id.save(&h.path().join(AGENTS_DIR).join(AGENT)).unwrap();
    std::fs::write(
        h.path().join("config.yaml"),
        format!("git_push:\n  enabled: true\n  agents: [{AGENT}]\n"),
    )
    .unwrap();
    (h, id)
}

fn inbox(home: &Path) -> PathBuf {
    inbox_dir(&home.join(AGENTS_DIR).join(AGENT))
}

fn drop_request(home: &Path, signer: &AgentIdentity, request_id: &str) {
    let mut r = RequestFile {
        agent: AGENT.into(),
        task_id: "t1".into(),
        request_id: request_id.into(),
        repo_id: "repo".into(),
        remote_id: "origin".into(),
        r#ref: "refs/heads/agent/x".into(),
        old_sha: "a".repeat(40),
        new_sha: "b".repeat(40),
        pack_sha256: "c".repeat(64),
        requested_at: chrono::Utc::now(),
        key_version: 0,
        sig: String::new(),
    };
    r.sig = signer.sign_multibase(&r.sign_input());
    write_request(&inbox(home), &r).unwrap();
    std::fs::write(pack_path(&inbox(home), request_id), b"PACK").unwrap();
}

fn status(home: &Path, request_id: &str) -> String {
    std::fs::read_to_string(status_dir(home, AGENT).join(format!("{request_id}.yaml")))
        .unwrap_or_default()
}

fn decide_panics_on_poison(
    home: &Path,
    cfg: &Config,
    slot: &BrokerSlot,
    agent: &str,
    req: &RequestFile,
    pack: Option<&Path>,
) -> Result<String, String> {
    assert!(req.request_id != POISON, "poison");
    decide(home, cfg, slot, agent, req, pack)
}

#[test]
fn a_request_that_panics_is_answered_and_dropped_and_the_others_are_served() {
    let (h, id) = home();
    // Served in name order, so "z" comes after the panic.
    for r in ["a", POISON, "z"] {
        drop_request(h.path(), &id, r);
    }
    let steps = Steps {
        decide: decide_panics_on_poison,
        ..STEPS
    };
    sweep_steps(h.path(), &BrokerSlot::default(), &steps);

    assert_eq!(
        std::fs::read_dir(inbox(h.path())).unwrap().count(),
        0,
        "every request and pack is gone, so nothing is served again"
    );
    assert_eq!(
        status(h.path(), POISON),
        "state: rejected\ncode: internal_error\n"
    );
    for r in ["a", "z"] {
        assert_eq!(
            status(h.path(), r),
            "state: rejected\ncode: not_enrolled\n",
            "{r}"
        );
    }
}

fn verify_panics_on_poison(
    path: &Path,
    agent: &str,
    pubkey: &[u8; 32],
) -> Result<RequestFile, RequestFileError> {
    assert!(path.file_stem().unwrap() != POISON, "poison");
    verify_request(path, agent, pubkey)
}

/// Nothing catches this panic inside `intake_one`, so only unwinding can remove the files.
#[test]
fn a_request_that_panics_before_it_is_verified_is_dropped_without_an_answer() {
    let (h, id) = home();
    for r in ["a", POISON, "z"] {
        drop_request(h.path(), &id, r);
    }
    let steps = Steps {
        verify: verify_panics_on_poison,
        ..STEPS
    };
    sweep_steps(h.path(), &BrokerSlot::default(), &steps);

    assert_eq!(std::fs::read_dir(inbox(h.path())).unwrap().count(), 0);
    assert_eq!(status(h.path(), POISON), "", "it was never verified");
    for r in ["a", "z"] {
        assert_eq!(
            status(h.path(), r),
            "state: rejected\ncode: not_enrolled\n",
            "{r}"
        );
    }
}

fn decide_panics_holding_the_store(
    home: &Path,
    _: &Config,
    slot: &BrokerSlot,
    _: &str,
    _: &RequestFile,
    _: Option<&Path>,
) -> Result<String, String> {
    slot.get(home)
        .unwrap()
        .store()
        .panic_while_locked_for_test()
}

#[test]
fn a_panic_drops_the_broker_so_a_poisoned_store_is_not_reused() {
    let (h, id) = home();
    let slot = BrokerSlot::default();
    let before = slot.get(h.path()).unwrap();
    drop_request(h.path(), &id, POISON);
    let steps = Steps {
        decide: decide_panics_holding_the_store,
        ..STEPS
    };
    sweep_steps(h.path(), &slot, &steps);
    assert!(before.store().list_pending().is_err(), "really poisoned");
    let after = slot.get(h.path()).unwrap();
    after.store().list_pending().unwrap();
}

#[test]
fn approvals_still_run_when_intake_panics() {
    let ran = Cell::new(false);
    one_pass(
        &BrokerSlot::default(),
        || panic!("intake"),
        || ran.set(true),
    );
    assert!(ran.get());
}
