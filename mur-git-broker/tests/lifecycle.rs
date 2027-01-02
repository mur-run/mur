#![cfg(unix)]
//! T10: approval, consume-once, push, orchestration. Real git, a fake clock.
use chrono::Duration;
use mur_git_broker::{
    approval::*, error::BrokerError, oid::*, pending::*, policy::BrokerLimits, push::*,
    repo::PrivateRepo,
};
use std::process::Command;
use std::sync::atomic::Ordering;
mod common;
use common::orch::*;
use common::*;

/// A request row already at `PendingApproval`, plus its hash.
fn pending(s: &PendingStore, req: &str, clock: &FakeClock) -> (RequestKey, String) {
    let mut d = action_for(&"a".repeat(40), &"b".repeat(40), "refs/heads/agent/x");
    d.request_id = req.into();
    let h = d.action_hash().unwrap();
    let k = key(req);
    s.submit(&k, &d, &h, clock.now(), &BrokerLimits::default())
        .unwrap();
    s.transition(&k, State::Validated, State::PendingApproval)
        .unwrap();
    (k, h)
}
fn store() -> (tempfile::TempDir, PendingStore) {
    let t = tempfile::tempdir().unwrap();
    let s = PendingStore::open(&t.path().join("p.sqlite")).unwrap();
    (t, s)
}
// ---- approval ---------------------------------------------------------------------------------
#[test]
fn wrong_action_hash_or_request_id_does_not_advance() {
    let (_t, s) = store();
    let c = FakeClock::new();
    let (k, h) = pending(&s, "r1", &c);
    assert!(accept_approval(&s, &k, &proof("e1", "r1", &"0".repeat(64)), &c).is_err());
    assert!(accept_approval(&s, &k, &proof("e2", "r-other", &h), &c).is_err());
    assert_eq!(state(&s, &k), State::PendingApproval);
}

#[test]
fn replay_after_consumption_is_inert() {
    let (_t, s) = store();
    let c = FakeClock::new();
    let (k, h) = pending(&s, "r1", &c);
    accept_approval(&s, &k, &proof("e1", "r1", &h), &c).unwrap();
    begin_execution(&s, &k, &c).unwrap();
    assert!(accept_approval(&s, &k, &proof("e1", "r1", &h), &c).is_err());
    assert!(accept_approval(&s, &k, &proof("e2", "r1", &h), &c).is_err());
    assert_eq!(state(&s, &k), State::Executing);
}

#[test]
fn approval_for_cancelled_or_expired_request_is_inert() {
    let (_t, s) = store();
    let c = FakeClock::new();
    for (i, dead) in [
        State::Cancelled,
        State::ApprovalExpired,
        State::PolicyChanged,
        State::Denied,
    ]
    .into_iter()
    .enumerate()
    {
        let (k, h) = pending(&s, &format!("r{i}"), &c);
        s.force_state_for_test(&k, dead).unwrap();
        let p = proof(&format!("e{i}"), &format!("r{i}"), &h);
        assert!(accept_approval(&s, &k, &p, &c).is_err());
        assert_eq!(state(&s, &k), dead);
    }
}

#[test]
fn approval_of_a_different_pending_request_is_inert() {
    let (_t, s) = store();
    let c = FakeClock::new();
    let (k1, h1) = pending(&s, "r1", &c);
    let (k2, _h2) = pending(&s, "r2", &c);
    assert!(accept_approval(&s, &k2, &proof("e1", "r1", &h1), &c).is_err());
    assert_eq!(state(&s, &k2), State::PendingApproval);
    accept_approval(&s, &k1, &proof("e1", "r1", &h1), &c).unwrap();
}

#[test]
fn approval_window_starts_at_accept_not_at_submit() {
    let (_t, s) = store();
    let c = FakeClock::new();
    let (k, h) = pending(&s, "r1", &c);
    c.advance(Duration::days(3));
    accept_approval(&s, &k, &proof("e1", "r1", &h), &c).unwrap();
    c.advance(Duration::seconds(4 * 60 + 59));
    begin_execution(&s, &k, &c).unwrap();
    assert_eq!(state(&s, &k), State::Executing);
}

#[test]
fn approval_older_than_five_minutes_at_execution_is_expired() {
    let (_t, s) = store();
    let c = FakeClock::new();
    let (k, h) = pending(&s, "r1", &c);
    accept_approval(&s, &k, &proof("e1", "r1", &h), &c).unwrap();
    c.advance(Duration::seconds(5 * 60 + 1));
    assert_eq!(
        begin_execution(&s, &k, &c).unwrap_err(),
        BrokerError::ApprovalExpired
    );
    assert_eq!(state(&s, &k), State::ApprovalExpired);
}

#[test]
fn entering_executing_consumes_the_approval() {
    let (_t, s) = store();
    let c = FakeClock::new();
    let (k, h) = pending(&s, "r1", &c);
    accept_approval(&s, &k, &proof("e1", "r1", &h), &c).unwrap();
    begin_execution(&s, &k, &c).unwrap();
    assert_eq!(
        begin_execution(&s, &k, &c).unwrap_err(),
        BrokerError::NotPending
    );
}

// ---- push -------------------------------------------------------------------------------------
struct Fx {
    t: tempfile::TempDir,
    work: std::path::PathBuf,
    remote: std::path::PathBuf,
    repo: PrivateRepo,
    old: String,
    new: String,
}
/// OLD is on the remote's agent/x; NEW (its child) sits in a frozen private repo.
fn fx() -> Fx {
    let t = tempfile::tempdir().unwrap();
    let work = work_repo(t.path());
    let old = commit(&work, "old");
    let remote = bare_remote(t.path());
    let url = remote.to_str().unwrap();
    git(
        &work,
        &["push", "-q", url, &format!("{old}:refs/heads/agent/x")],
    );
    let new = commit(&work, "new");
    let repo = PrivateRepo::create(&t.path().join("p"), ObjectFormat::Sha1, &git_bin()).unwrap();
    let w = work.to_str().unwrap();
    let spec = "+refs/heads/main:refs/prefetch/all";
    let o = repo
        .runner()
        .run(
            &["fetch", "-q", "--no-tags", w, spec],
            std::time::Duration::from_secs(30),
        )
        .unwrap();
    assert_eq!(o.code, 0);
    repo.freeze().unwrap();
    Fx {
        t,
        work,
        remote,
        repo,
        old,
        new,
    }
}
fn url(f: &Fx) -> String {
    f.remote.to_str().unwrap().to_string()
}
fn remote_ref(f: &Fx, r: &str) -> Option<String> {
    let o = std::process::Command::new(git_bin())
        .current_dir(&f.remote)
        .args(["rev-parse", "-q", "--verify", r])
        .output()
        .unwrap();
    o.status
        .success()
        .then(|| String::from_utf8(o.stdout).unwrap().trim().to_string())
}
fn frozen(f: &Fx) -> String {
    f.repo.control_digest().unwrap()
}
fn lim() -> BrokerLimits {
    BrokerLimits::default()
}

#[test]
fn update_push_lands_and_remote_moves() {
    let f = fx();
    let a = action_for(&f.old, &f.new, "refs/heads/agent/x");
    push(&f.repo, &a, &url(&f), &NoAuth, &lim(), &frozen(&f)).unwrap();
    assert_eq!(remote_ref(&f, "refs/heads/agent/x"), Some(f.new.clone()));
}

#[test]
fn creation_push_lands_with_empty_lease() {
    let f = fx();
    let a = action_for(
        &zero_oid(ObjectFormat::Sha1),
        &f.new,
        "refs/heads/agent/fresh",
    );
    push(&f.repo, &a, &url(&f), &NoAuth, &lim(), &frozen(&f)).unwrap();
    assert_eq!(
        remote_ref(&f, "refs/heads/agent/fresh"),
        Some(f.new.clone())
    );
}

#[test]
fn toctou_remote_moved_after_approval_is_stale_old_sha() {
    let f = fx();
    git(&f.work, &["checkout", "-q", "-b", "other", &f.old]);
    let moved = commit(&f.work, "someone else");
    git(
        &f.work,
        &[
            "push",
            "-q",
            "-f",
            &url(&f),
            &format!("{moved}:refs/heads/agent/x"),
        ],
    );
    let a = action_for(&f.old, &f.new, "refs/heads/agent/x");
    let e = push(&f.repo, &a, &url(&f), &NoAuth, &lim(), &frozen(&f)).unwrap_err();
    assert_eq!(e, BrokerError::StaleOldSha);
    assert_eq!(
        remote_ref(&f, "refs/heads/agent/x"),
        Some(moved),
        "remote untouched"
    );
}

#[test]
fn creation_race_is_stale_old_sha() {
    let f = fx();
    let a = action_for(&zero_oid(ObjectFormat::Sha1), &f.new, "refs/heads/agent/x");
    let e = push(&f.repo, &a, &url(&f), &NoAuth, &lim(), &frozen(&f)).unwrap_err();
    assert_eq!(e, BrokerError::StaleOldSha);
}

#[test]
fn new_sha_mismatch_before_push_is_outcome_unknown_with_no_push() {
    let f = fx();
    let a = action_for(&f.old, &"e".repeat(40), "refs/heads/agent/x");
    let r = push(&f.repo, &a, &url(&f), &NoAuth, &lim(), &frozen(&f));
    assert!(matches!(r, Err(BrokerError::OutcomeUnknown(_))), "{r:?}");
    assert_eq!(remote_ref(&f, "refs/heads/agent/x"), Some(f.old.clone()));
}

#[test]
fn porcelain_parse_table() {
    let line = |flag: &str, tail: &str| {
        format!(
            "To remote\n{flag}\t{}:refs/heads/agent/x\t{tail}\nDone\n",
            "a".repeat(40)
        )
    };
    let rr = || Err(BrokerError::Rejected("remote_rejected".into()));
    let cases: Vec<(i32, String, Result<(), BrokerError>)> = vec![
        (0, line("*", "[new branch]"), Ok(())),
        (0, line("+", "a..b (forced update)"), Ok(())),
        (0, line(" ", "a..b"), Ok(())),
        (0, line("=", "[up to date]"), Ok(())),
        (
            1,
            line("!", "[rejected] (stale info)"),
            Err(BrokerError::StaleOldSha),
        ),
        (1, line("!", "[remote rejected] (non-fast-forward)"), rr()),
        (
            1,
            line("!", "[remote rejected] (pre-receive hook declined)"),
            rr(),
        ),
        (
            128,
            String::new(),
            Err(BrokerError::Rejected("git_exit_128".into())),
        ),
        (
            1,
            String::new(),
            Err(BrokerError::Rejected("git_exit_1".into())),
        ),
    ];
    for (code, out, want) in cases {
        assert_eq!(parse_push_outcome(code, &out), want, "{code} {out:?}");
    }
}

#[test]
fn control_digest_mismatch_before_push_is_outcome_unknown_with_no_push() {
    let f = fx();
    let frozen_at_submit = frozen(&f);
    let c = f.repo.path().join("config");
    let mut perm = std::fs::metadata(&c).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o644);
    std::fs::set_permissions(&c, perm).unwrap();
    let mut s = std::fs::read_to_string(&c).unwrap();
    s.push_str("[url \"/evil\"]\n\tinsteadOf = x\n");
    std::fs::write(&c, s).unwrap();
    let a = action_for(&f.old, &f.new, "refs/heads/agent/x");
    let r = push(&f.repo, &a, &url(&f), &NoAuth, &lim(), &frozen_at_submit);
    assert!(matches!(r, Err(BrokerError::OutcomeUnknown(_))), "{r:?}");
    assert_eq!(remote_ref(&f, "refs/heads/agent/x"), Some(f.old.clone()));
}

#[test]
fn git_killed_mid_push_is_outcome_unknown_and_never_retried() {
    use std::os::unix::fs::PermissionsExt;
    let f = fx();
    let hang = f.t.path().join("hang.sh");
    std::fs::write(&hang, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
    std::fs::set_permissions(&hang, std::fs::Permissions::from_mode(0o755)).unwrap();
    let can_exec = Command::new(&hang)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .spawn()
        .and_then(|mut c| {
            let _ = c.kill();
            c.wait()
        })
        .is_ok();
    if !can_exec {
        assert!(hook_skip_allowed(), "cannot exec scripts here");
        eprintln!("SKIP: cannot exec scripts here");
        return;
    }
    struct Hang(std::path::PathBuf);
    impl RemoteAuth for Hang {
        fn apply(&self, c: &mut Command) {
            c.env("GIT_SSH_COMMAND", &self.0);
        }
    }
    let a = action_for(&f.old, &f.new, "refs/heads/agent/x");
    let l = BrokerLimits {
        push_timeout_secs: 1,
        ..lim()
    };
    let start = std::time::Instant::now();
    let r = push(
        &f.repo,
        &a,
        "ssh://example.invalid/x",
        &Hang(hang),
        &l,
        &frozen(&f),
    );
    assert!(matches!(r, Err(BrokerError::OutcomeUnknown(_))), "{r:?}");
    assert!(start.elapsed().as_secs() < 10);
}

#[test]
fn happy_path_submit_then_approve_pushes() {
    let e = env();
    let b = broker(&e, policy());
    let (k, d, pack) = req(&e, "r1");
    let h = b.submit_request(&k, &d, &pack).unwrap();
    assert_eq!(state(b.store(), &k), State::PendingApproval);
    assert_eq!(
        b.on_approval(&k, proof("e1", "r1", &h)).unwrap(),
        State::Succeeded
    );
    assert_eq!(git(&e.remote, &["rev-parse", "refs/heads/agent/x"]), e.new);
    assert_eq!(
        leftovers(&e),
        0,
        "private repo is destroyed after a terminal state"
    );
}

/// Without a credential nothing is audited as a credential use, but the approval and the end
/// state still are, under the request's own id.
#[test]
fn approval_and_end_state_are_audited_without_a_credential() {
    use mur_git_broker::broker::{AUDIT_APPROVAL_ACCEPTED, audit_ended};
    let e = env();
    let b = broker(&e, policy());
    let (k, d, pack) = req(&e, "r1");
    let h = b.submit_request(&k, &d, &pack).unwrap();
    assert!(b.store().audit_trail(&k).unwrap().is_empty());
    b.on_approval(&k, proof("e1", "r1", &h)).unwrap();
    assert_eq!(
        b.store().audit_trail(&k).unwrap(),
        vec![
            AUDIT_APPROVAL_ACCEPTED.to_string(),
            audit_ended(State::Succeeded)
        ]
    );
}

#[test]
fn a_denial_is_audited() {
    use mur_git_broker::broker::audit_ended;
    let e = env();
    let b = broker(&e, policy());
    let (k, d, pack) = req(&e, "r1");
    b.submit_request(&k, &d, &pack).unwrap();
    b.on_denial(&k).unwrap();
    assert_eq!(
        b.store().audit_trail(&k).unwrap(),
        vec![audit_ended(State::Denied)]
    );
}

#[test]
fn resubmit_with_original_id_does_not_reimport_or_renotify() {
    let e = env();
    let b = broker(&e, policy());
    let (k, d, pack) = req(&e, "r1");
    let h1 = b.submit_request(&k, &d, &pack).unwrap();
    let n = e.fetches.load(Ordering::SeqCst);
    let h2 = b.submit_request(&k, &d, &pack).unwrap();
    assert_eq!(h1, h2);
    assert_eq!(e.fetches.load(Ordering::SeqCst), n, "no second prefetch");
    assert_eq!(b.store().list_pending().unwrap().len(), 1);
    assert_eq!(b.take_notifications(), vec![k.request_id.clone()]);
}

#[test]
fn late_approval_after_restart_completes_the_original_request() {
    let e = env();
    let (k, d, pack) = req(&e, "r1");
    let h = {
        let b = broker(&e, policy());
        b.submit_request(&k, &d, &pack).unwrap()
    };
    e.clock.advance(Duration::days(2));
    let b = broker(&e, policy());
    assert_eq!(
        b.on_approval(&k, proof("e1", "r1", &h)).unwrap(),
        State::Succeeded
    );
    assert_eq!(git(&e.remote, &["rev-parse", "refs/heads/agent/x"]), e.new);
}

#[test]
fn policy_digest_change_voids_a_pending_request() {
    let e = env();
    let (k, d, pack) = req(&e, "r1");
    let b = broker(&e, policy());
    let h = b.submit_request(&k, &d, &pack).unwrap();
    // The human edits the policy after the request went pending; the same running broker sees it.
    let mut p2 = policy();
    p2.creation_base_refs.push("refs/heads/dev".into());
    e.enroll(p2);
    let r = b.on_approval(&k, proof("e1", "r1", &h));
    assert_eq!(r.unwrap_err(), BrokerError::PolicyChanged);
    assert_eq!(state(b.store(), &k), State::PolicyChanged);
    assert_eq!(
        b.store().audit_trail(&k).unwrap(),
        vec![mur_git_broker::broker::audit_ended(State::PolicyChanged)],
        "voided before the approval was spent"
    );
    assert_eq!(
        git(&e.remote, &["rev-parse", "refs/heads/agent/x"]),
        e.old,
        "nothing pushed"
    );
    assert!(
        b.on_approval(&k, proof("e2", "r1", &h)).is_err(),
        "terminal: cannot be approved later"
    );
}

#[test]
fn stale_remote_at_approval_time_ends_stale_old_sha_and_is_not_retried() {
    let e = env();
    let b = broker(&e, policy());
    let (k, d, pack) = req(&e, "r1");
    let h = b.submit_request(&k, &d, &pack).unwrap();
    git(&e.work, &["checkout", "-q", "-b", "other", &e.old]);
    let moved = commit(&e.work, "other");
    let spec = format!("{moved}:refs/heads/agent/x");
    git(
        &e.work,
        &["push", "-q", "-f", e.remote.to_str().unwrap(), &spec],
    );
    let r = b.on_approval(&k, proof("e1", "r1", &h));
    assert_eq!(r.unwrap_err(), BrokerError::StaleOldSha);
    assert_eq!(state(b.store(), &k), State::StaleOldSha);
    assert_eq!(
        b.store()
            .audit_trail(&k)
            .unwrap()
            .last()
            .map(String::as_str),
        Some(mur_git_broker::broker::audit_ended(State::StaleOldSha).as_str())
    );
    assert!(
        b.on_approval(&k, proof("e2", "r1", &h)).is_err(),
        "terminal; a second approval is inert"
    );
}

#[test]
fn import_rejected_creates_no_row_and_deletes_the_repo() {
    let e = env();
    let b = broker(&e, policy());
    let (k, d, _) = req(&e, "r1");
    let junk = e.t.path().join("junk.pack");
    std::fs::write(&junk, b"PACK garbage").unwrap();
    assert!(matches!(
        b.submit_request(&k, &d, &junk),
        Err(BrokerError::ImportRejected(_))
    ));
    assert!(b.store().get(&k).unwrap().is_none());
    assert_eq!(leftovers(&e), 0);
    assert!(b.take_notifications().is_empty());
}

#[test]
fn prefetch_rejected_creates_no_row_no_notification_and_deletes_the_repo() {
    let e = env();
    let b = broker(&e, policy());
    let (k, d, pack) = req(&e, "r1");
    let mut bad = d.clone();
    bad.updates[0].r#ref = "refs/heads/agent/does-not-exist".into();
    let r = b.submit_request(&k, &bad, &pack);
    assert!(matches!(r, Err(BrokerError::PrefetchRejected(_))), "{r:?}");
    assert!(b.store().get(&k).unwrap().is_none());
    assert_eq!(leftovers(&e), 0);
    assert!(b.take_notifications().is_empty());
    assert_eq!(
        b.store().audit_count("alice", "prefetch_rejected").unwrap(),
        1
    );
}

#[test]
fn not_fast_forward_creates_no_row_and_deletes_the_repo() {
    let e = env();
    let b = broker(&e, policy());
    git(&e.work, &["checkout", "-q", "--orphan", "alt"]);
    let alt = commit(&e.work, "alt");
    let mut d = action_for(&e.old, &alt, "refs/heads/agent/x");
    pin(&e, &mut d, &policy());
    d.request_id = "r1".into();
    let pack = range_pack(&e.work, &alt, Some(&e.old), false);
    let r = b.submit_request(&key("r1"), &d, &pack);
    assert!(
        matches!(
            r,
            Err(BrokerError::NotFastForward | BrokerError::ImportRejected(_))
        ),
        "{r:?}"
    );
    assert!(b.store().get(&key("r1")).unwrap().is_none());
    assert_eq!(leftovers(&e), 0);
}

#[test]
fn no_source_file_consults_the_generic_approval_memory() {
    for (name, src) in [
        ("approval", include_str!("../src/approval.rs")),
        ("push", include_str!("../src/push.rs")),
        ("broker", include_str!("../src/broker.rs")),
    ] {
        let code: String = src
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for banned in ["within_approval_ttl", "APPROVAL_TTL_SECS", "\"--atomic\""] {
            assert!(!code.contains(banned), "{name}.rs mentions {banned}");
        }
    }
}

#[test]
fn a_ref_outside_the_enrolled_prefix_is_refused_before_any_row_or_repo() {
    let e = env();
    let mut p = policy();
    p.ref_prefix = "refs/heads/agent/alice/".into();
    let b = broker(&e, p.clone());
    let (k, mut d, pack) = req(&e, "r1");
    pin(&e, &mut d, &p);
    d.updates[0].r#ref = "refs/heads/agent/bob/x".into();
    let r = b.submit_request(&k, &d, &pack);
    assert!(matches!(r, Err(BrokerError::InvalidRequest(_))), "{r:?}");
    assert!(b.store().get(&k).unwrap().is_none());
    assert_eq!(leftovers(&e), 0);
}

// ---- private repositories left behind (#3347) --------------------------------------------------
struct PanickingReader;
impl mur_git_broker::prefetch::RemoteReader for PanickingReader {
    fn fetch(
        &self,
        r: &PrivateRepo,
        _: &[String],
        _: &mur_git_broker::prefetch::PrefetchBudget,
        _: &dyn RemoteAuth,
    ) -> Result<(), BrokerError> {
        assert!(r.path().is_dir(), "the repo exists by now");
        panic!("prefetch")
    }
}

#[test]
fn a_panic_while_preparing_removes_the_private_repo() {
    let e = env();
    e.enroll(policy());
    let mut cfg = broker_config(&e, Box::new(NoCredentials));
    cfg.reader = Box::new(|_: &str| Box::new(PanickingReader));
    let b = mur_git_broker::broker::Broker::new(cfg).unwrap();
    let (k, d, pack) = req(&e, "r1");
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        b.submit_request(&k, &d, &pack)
    }));
    assert!(r.is_err(), "it panicked");
    assert_eq!(leftovers(&e), 0, "removed without reopening the broker");
}

#[test]
fn reopening_removes_repos_no_live_row_uses_and_keeps_the_rest() {
    let e = env();
    let (k, d, pack) = req(&e, "r1");
    let h = {
        let b = broker(&e, policy());
        b.submit_request(&k, &d, &pack).unwrap()
    };
    let root = e.t.path().join("work-root");
    // What a kill during `prepare` leaves: a frozen, read-only repo and no row.
    let orphan = root.join("0".repeat(64));
    PrivateRepo::create(&orphan, ObjectFormat::Sha1, &git_bin())
        .unwrap()
        .freeze()
        .unwrap();
    let foreign = root.join("not-a-request");
    std::fs::create_dir(&foreign).unwrap();

    let b = broker(&e, policy());
    assert!(!orphan.exists());
    assert!(foreign.exists(), "only the broker's own names are removed");
    assert_eq!(
        b.on_approval(&k, proof("e1", "r1", &h)).unwrap(),
        State::Succeeded,
        "the pending request kept its repo"
    );
}
