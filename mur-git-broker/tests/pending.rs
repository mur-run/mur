#![cfg(unix)]
// tests/pending.rs — real SQLite in a tempdir.
use chrono::{DateTime, Duration, TimeZone, Utc};
use mur_git_broker::{error::BrokerError, pending::*, policy::BrokerLimits};
use std::sync::{Arc, Barrier};
mod common;
use common::action_for;

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 7, 0, 0, 0).unwrap()
}
fn key(agent: &str, req: &str) -> RequestKey {
    RequestKey {
        agent_id: agent.into(),
        task_id: "t1".into(),
        request_id: req.into(),
    }
}
fn doc(agent: &str, req: &str, new: &str) -> mur_git_broker::action::ActionDocument {
    let mut d = action_for(&"a".repeat(40), new, "refs/heads/agent/x");
    d.agent_id = agent.into();
    d.request_id = req.into();
    d
}
fn store() -> (tempfile::TempDir, PendingStore) {
    let t = tempfile::tempdir().unwrap();
    let s = PendingStore::open(&t.path().join("pending.sqlite")).unwrap();
    (t, s)
}
fn submit(
    s: &PendingStore,
    agent: &str,
    req: &str,
    new: &str,
    now: DateTime<Utc>,
    l: &BrokerLimits,
) -> Result<Submitted, BrokerError> {
    let d = doc(agent, req, new);
    let h = d.action_hash().unwrap();
    s.submit(&key(agent, req), &d, &h, now, l)
}
fn ok(s: &PendingStore, k: &RequestKey, from: State, to: State) {
    s.transition(k, from, to).unwrap();
}

#[test]
fn same_id_same_content_returns_existing_without_a_new_row() {
    let (_t, s) = store();
    let l = BrokerLimits::default();
    assert!(matches!(
        submit(&s, "alice", "r1", &"b".repeat(40), t0(), &l).unwrap(),
        Submitted::New
    ));
    assert!(matches!(
        submit(&s, "alice", "r1", &"b".repeat(40), t0(), &l).unwrap(),
        Submitted::Existing(_)
    ));
    ok(
        &s,
        &key("alice", "r1"),
        State::Validated,
        State::PendingApproval,
    );
    assert_eq!(s.list_pending().unwrap().len(), 1);
}
#[test]
fn same_id_different_content_is_request_conflict() {
    let (_t, s) = store();
    let l = BrokerLimits::default();
    submit(&s, "alice", "r1", &"b".repeat(40), t0(), &l).unwrap();
    assert_eq!(
        submit(&s, "alice", "r1", &"c".repeat(40), t0(), &l).unwrap_err(),
        BrokerError::RequestConflict
    );
}
#[test]
fn same_request_id_in_another_agent_is_a_different_request() {
    let (_t, s) = store();
    let l = BrokerLimits::default();
    submit(&s, "alice", "r1", &"b".repeat(40), t0(), &l).unwrap();
    assert!(matches!(
        submit(&s, "bob", "r1", &"c".repeat(40), t0(), &l).unwrap(),
        Submitted::New
    ));
}
#[test]
fn pending_cap_returns_queue_full_and_writes_nothing() {
    let (_t, s) = store();
    let l = BrokerLimits {
        max_pending_per_agent: 2,
        ..BrokerLimits::default()
    };
    for i in 0..2 {
        submit(&s, "alice", &format!("r{i}"), &"b".repeat(40), t0(), &l).unwrap();
    }
    assert_eq!(
        submit(&s, "alice", "r9", &"b".repeat(40), t0(), &l).unwrap_err(),
        BrokerError::QueueFull
    );
    assert!(
        s.get(&key("alice", "r9")).unwrap().is_none(),
        "no row for the rejected request"
    );
    submit(&s, "bob", "r0", &"b".repeat(40), t0(), &l).unwrap(); // another agent is unaffected
}
#[test]
fn rate_cap_returns_rate_limited_even_below_pending_cap() {
    let (_t, s) = store();
    let l = BrokerLimits {
        max_new_requests_per_window: 2,
        max_pending_per_agent: 100,
        ..BrokerLimits::default()
    };
    for i in 0..2 {
        let k = key("alice", &format!("r{i}"));
        submit(&s, "alice", &format!("r{i}"), &"b".repeat(40), t0(), &l).unwrap();
        ok(&s, &k, State::Validated, State::PendingApproval);
        ok(&s, &k, State::PendingApproval, State::Cancelled);
    }
    assert_eq!(
        submit(&s, "alice", "r2", &"b".repeat(40), t0(), &l).unwrap_err(),
        BrokerError::RateLimited
    );
    let later = t0() + Duration::seconds(l.request_window_secs + 1);
    submit(&s, "alice", "r2", &"b".repeat(40), later, &l).unwrap(); // window slid
}
#[test]
fn cap_rejections_are_audited_but_create_no_row() {
    let (_t, s) = store();
    let l = BrokerLimits {
        max_pending_per_agent: 1,
        ..BrokerLimits::default()
    };
    submit(&s, "alice", "r0", &"b".repeat(40), t0(), &l).unwrap();
    let _ = submit(&s, "alice", "r1", &"b".repeat(40), t0(), &l);
    assert_eq!(s.audit_count("alice", "queue_full").unwrap(), 1);
    assert!(s.get(&key("alice", "r1")).unwrap().is_none());
}
#[test]
fn pending_rows_are_never_evicted_by_age() {
    let (_t, s) = store();
    let l = BrokerLimits::default();
    let k = key("alice", "r1");
    submit(&s, "alice", "r1", &"b".repeat(40), t0(), &l).unwrap();
    ok(&s, &k, State::Validated, State::PendingApproval);
    // 30 days later another request arrives; the old row must be untouched.
    submit(
        &s,
        "alice",
        "r2",
        &"b".repeat(40),
        t0() + Duration::days(30),
        &l,
    )
    .unwrap();
    assert_eq!(s.get(&k).unwrap().unwrap().state, State::PendingApproval);
    assert!(s.list_pending().unwrap().iter().any(|r| r.key == k));
}
#[test]
fn pending_survives_reopen() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("pending.sqlite");
    let l = BrokerLimits::default();
    {
        let s = PendingStore::open(&p).unwrap();
        submit(&s, "alice", "r1", &"b".repeat(40), t0(), &l).unwrap();
        ok(
            &s,
            &key("alice", "r1"),
            State::Validated,
            State::PendingApproval,
        );
    }
    let s = PendingStore::open(&p).unwrap();
    assert_eq!(
        s.get(&key("alice", "r1")).unwrap().unwrap().state,
        State::PendingApproval
    );
}
#[test]
fn illegal_edges_are_rejected() {
    use State::*;
    let (_t, s) = store();
    let l = BrokerLimits::default();
    for (i, (from, to)) in [
        (Succeeded, Executing),
        (Denied, Approved),
        (PendingApproval, Executing),
        (Cancelled, PendingApproval),
        (Validated, Approved),
    ]
    .into_iter()
    .enumerate()
    {
        let req = format!("r{i}");
        submit(&s, "alice", &req, &"b".repeat(40), t0(), &l).unwrap();
        s.force_state_for_test(&key("alice", &req), from).unwrap();
        assert_eq!(
            s.transition(&key("alice", &req), from, to).unwrap_err(),
            BrokerError::NotPending,
            "{from:?}→{to:?}"
        );
        assert_eq!(
            s.get(&key("alice", &req)).unwrap().unwrap().state,
            from,
            "state unchanged"
        );
    }
}
#[test]
fn transition_is_compare_and_swap() {
    let (t, _s) = store();
    let p = t.path().join("pending.sqlite");
    let l = BrokerLimits::default();
    let s0 = PendingStore::open(&p).unwrap();
    submit(&s0, "alice", "r1", &"b".repeat(40), t0(), &l).unwrap();
    ok(
        &s0,
        &key("alice", "r1"),
        State::Validated,
        State::PendingApproval,
    );
    let bar = Arc::new(Barrier::new(2));
    let hs: Vec<_> = (0..2)
        .map(|_| {
            let (p, bar) = (p.clone(), bar.clone());
            std::thread::spawn(move || {
                let s = PendingStore::open(&p).unwrap();
                bar.wait();
                s.transition(&key("alice", "r1"), State::PendingApproval, State::Approved)
                    .is_ok()
            })
        })
        .collect();
    let wins = hs
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|b| *b)
        .count();
    assert_eq!(wins, 1);
}
#[test]
fn explicit_events_are_the_only_way_out_of_pending() {
    use State::*;
    let (_t, s) = store();
    let l = BrokerLimits::default();
    for (i, to) in [Approved, Denied, Cancelled, PolicyChanged]
        .into_iter()
        .enumerate()
    {
        let req = format!("r{i}");
        let k = key("alice", &req);
        submit(&s, "alice", &req, &"b".repeat(40), t0(), &l).unwrap();
        ok(&s, &k, Validated, PendingApproval);
        ok(&s, &k, PendingApproval, to);
    }
    // there is no API that moves a pending row on elapsed time:
    assert!(
        !include_str!("../src/pending.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            // a DELETE may only ever name the `validated` state (a request whose git work failed)
            .any(|l| l.contains("DELETE") && !l.contains("state='validated'")
                || l.contains("ApprovalExpired") && l.contains("PendingApproval"))
    );
}

/// Behavioral guard for the only two DELETE sites: whatever the SQL text looks like, a row that
/// reached `pending_approval` (or later) must survive both of them.
#[test]
fn deletes_touch_validated_rows_and_nothing_else() {
    use State::*;
    let (_t, s) = store();
    let l = BrokerLimits::default();
    let mk = |req: &str, path: &[(State, State)]| {
        let k = key("alice", req);
        submit(&s, "alice", req, &"b".repeat(40), t0(), &l).unwrap();
        for (from, to) in path {
            ok(&s, &k, *from, *to);
        }
        k
    };
    let validated = mk("v", &[]);
    let pending = mk("p", &[(Validated, PendingApproval)]);
    let approved = mk(
        "a",
        &[(Validated, PendingApproval), (PendingApproval, Approved)],
    );
    let denied = mk(
        "d",
        &[(Validated, PendingApproval), (PendingApproval, Denied)],
    );

    // discard_validated: removes only its own validated row, and is a no-op on every other state.
    s.discard_validated(&pending).unwrap();
    s.discard_validated(&approved).unwrap();
    s.discard_validated(&denied).unwrap();
    assert_eq!(s.get(&pending).unwrap().unwrap().state, PendingApproval);
    assert_eq!(s.get(&approved).unwrap().unwrap().state, Approved);
    assert_eq!(s.get(&denied).unwrap().unwrap().state, Denied);
    s.discard_validated(&validated).unwrap();
    assert!(s.get(&validated).unwrap().is_none());

    // recover: same boundary, and running it again changes nothing. The approved row is kept but
    // ended: nothing resumes it.
    let validated2 = mk("v2", &[]);
    s.recover().unwrap();
    assert!(s.get(&validated2).unwrap().is_none());
    s.recover().unwrap();
    assert_eq!(s.get(&pending).unwrap().unwrap().state, PendingApproval);
    assert_eq!(s.get(&approved).unwrap().unwrap().state, ApprovalExpired);
    assert_eq!(s.get(&denied).unwrap().unwrap().state, Denied);
}

#[test]
fn recover_marks_executing_rows_outcome_unknown_and_is_idempotent() {
    use State::*;
    let (_t, s) = store();
    let l = BrokerLimits::default();
    let k = key("alice", "r1");
    submit(&s, "alice", "r1", &"b".repeat(40), t0(), &l).unwrap();
    ok(&s, &k, Validated, PendingApproval);
    ok(&s, &k, PendingApproval, Approved);
    ok(&s, &k, Approved, Executing);
    s.recover().unwrap();
    assert_eq!(s.get(&k).unwrap().unwrap().state, OutcomeUnknown);
    s.recover().unwrap();
    assert_eq!(s.get(&k).unwrap().unwrap().state, OutcomeUnknown);
}

/// A store written before audit rows carried a `request_id` opens, keeps its old rows, and
/// records the id from then on.
#[test]
fn an_old_audit_table_gains_request_id_on_open() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("pending.sqlite");
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE audit (id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL,
                                 agent_id TEXT NOT NULL, ts INTEGER NOT NULL);
             INSERT INTO audit (kind, agent_id, ts) VALUES ('queue_full', 'alice', 1);",
        )
        .unwrap();
    }
    let s = PendingStore::open(&path).unwrap();
    assert_eq!(s.audit_count("alice", "queue_full").unwrap(), 1);
    s.audit(&key("alice", "r1"), "probe", t0()).unwrap();
    assert_eq!(s.audit_trail(&key("alice", "r1")).unwrap(), vec!["probe"]);
    drop(s);
    PendingStore::open(&path).expect("reopening an upgraded store is a no-op");
}

/// Spec §7.11: a store with the pre-change audit schema (it has `request_id` but no `credential`)
/// gains the column once; old rows read back with no role; new rows survive close and reopen.
#[test]
fn an_old_audit_table_gains_the_credential_column_once_and_keeps_its_rows() {
    use mur_git_broker::credential_role::CredentialRole;
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("pending.sqlite");
    let k = key("alice", "r1");
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE audit (id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL,
                                 agent_id TEXT NOT NULL, ts INTEGER NOT NULL, request_id TEXT);
             INSERT INTO audit (kind, agent_id, ts, request_id)
                 VALUES ('prefetch_with_credential', 'alice', 1, 'r1');",
        )
        .unwrap();
    }
    let column_count = |p: &std::path::Path| -> i64 {
        rusqlite::Connection::open(p)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('audit') WHERE name='credential'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(column_count(&path), 0, "fixture is the old schema");
    let s = PendingStore::open(&path).unwrap();
    assert_eq!(column_count(&path), 1);
    let old = s.audit_events(&k).unwrap();
    assert_eq!(old.len(), 1);
    assert_eq!(old[0].kind, "prefetch_with_credential");
    assert_eq!(old[0].credential, None);
    for (kind, role) in [
        ("a", CredentialRole::Read),
        ("b", CredentialRole::Write),
        ("c", CredentialRole::Shared),
    ] {
        s.audit_with_role(&k, kind, role, t0()).unwrap();
    }
    s.audit(&k, "plain", t0()).unwrap();
    drop(s);
    let s = PendingStore::open(&path).expect("reopening twice adds nothing");
    assert_eq!(column_count(&path), 1);
    let got: Vec<_> = s
        .audit_events(&k)
        .unwrap()
        .into_iter()
        .map(|e| (e.kind, e.credential))
        .collect();
    assert_eq!(
        got,
        vec![
            ("prefetch_with_credential".to_string(), None),
            ("a".into(), Some(CredentialRole::Read)),
            ("b".into(), Some(CredentialRole::Write)),
            ("c".into(), Some(CredentialRole::Shared)),
            ("plain".into(), None),
        ]
    );
    // `audit_trail` still reports kinds only.
    assert_eq!(s.audit_trail(&k).unwrap().len(), 5);
}

/// An unknown stored role is a storage error, not a silent `None`.
#[test]
fn an_unknown_stored_credential_role_fails_closed() {
    let (t, s) = store();
    let k = key("alice", "r1");
    s.audit(&k, "x", t0()).unwrap();
    drop(s);
    rusqlite::Connection::open(t.path().join("pending.sqlite"))
        .unwrap()
        .execute("UPDATE audit SET credential='admin'", [])
        .unwrap();
    let s = PendingStore::open(&t.path().join("pending.sqlite")).unwrap();
    assert!(matches!(
        s.audit_events(&k).unwrap_err(),
        BrokerError::Storage(_)
    ));
}

/// Requests are identified by `(agent_id, task_id, request_id)`; two tasks of the same agent
/// reusing a request id must not share an audit trail, through either reader.
#[test]
fn audit_trails_are_isolated_per_task() {
    use mur_git_broker::credential_role::CredentialRole;
    let (_t, s) = store();
    let a = key("alice", "r1");
    let mut b = key("alice", "r1");
    b.task_id = "t2".into();
    assert_ne!(a.task_id, b.task_id, "fixture needs two distinct tasks");
    s.audit(&a, "rejected", t0()).unwrap();
    s.audit_with_role(&b, "push_with_credential", CredentialRole::Write, t0())
        .unwrap();
    assert_eq!(s.audit_trail(&a).unwrap(), vec!["rejected"]);
    assert_eq!(s.audit_trail(&b).unwrap(), vec!["push_with_credential"]);
    let events = s.audit_events(&b).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].credential, Some(CredentialRole::Write));
}

/// An intake refusal is audited under the refused request's task, not its siblings'.
#[test]
fn an_intake_refusal_is_audited_under_its_own_task() {
    let (_t, s) = store();
    let l = BrokerLimits {
        max_pending_per_agent: 1,
        ..BrokerLimits::default()
    };
    submit(&s, "alice", "r0", &"b".repeat(40), t0(), &l).unwrap();
    let _ = submit(&s, "alice", "r1", &"b".repeat(40), t0(), &l);
    let refused = key("alice", "r1");
    let mut sibling = key("alice", "r1");
    sibling.task_id = "t2".into();
    assert_eq!(s.audit_trail(&refused).unwrap(), vec!["queue_full"]);
    assert!(s.audit_trail(&sibling).unwrap().is_empty());
}

/// A store whose audit rows predate `task_id` gains the column once on open. Its old rows
/// cannot be attributed to a task, so they stay visible under that agent and request id
/// (history is never dropped); rows written afterwards are attributed to their own task only.
#[test]
fn an_audit_table_without_task_id_gains_it_and_keeps_old_rows_visible() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("pending.sqlite");
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE audit (id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL,
                                 agent_id TEXT NOT NULL, ts INTEGER NOT NULL, request_id TEXT,
                                 credential TEXT);
             INSERT INTO audit (kind, agent_id, ts, request_id)
                 VALUES ('ended:succeeded', 'alice', 1, 'r1');",
        )
        .unwrap();
    }
    let task_id_columns = |p: &std::path::Path| -> i64 {
        rusqlite::Connection::open(p)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('audit') WHERE name='task_id'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(task_id_columns(&path), 0, "fixture is the old schema");
    let s = PendingStore::open(&path).unwrap();
    assert_eq!(task_id_columns(&path), 1);
    let a = key("alice", "r1");
    let mut b = key("alice", "r1");
    b.task_id = "t2".into();
    assert_eq!(s.audit_count("alice", "ended:succeeded").unwrap(), 1);
    s.audit(&a, "probe", t0()).unwrap();
    assert_eq!(s.audit_trail(&a).unwrap(), vec!["ended:succeeded", "probe"]);
    assert_eq!(s.audit_trail(&b).unwrap(), vec!["ended:succeeded"]);
    drop(s);
    PendingStore::open(&path).expect("reopening an upgraded store is a no-op");
    assert_eq!(task_id_columns(&path), 1);
}
