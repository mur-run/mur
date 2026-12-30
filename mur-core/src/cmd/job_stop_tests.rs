//! #3313: what `mur job stop` does to the record, and what it tells the operator.

use super::*;
use crate::run_status::{RUN_SCHEMA, RunKind, RunState};

/// A run recorded as `state`, beating now, hosted by `pid`.
fn save(home: &Path, kind: RunKind, state: State, pid: u32) {
    let now = chrono::Utc::now();
    let run = RunState {
        schema: RUN_SCHEMA,
        run_id: "r".into(),
        channel_id: (kind == RunKind::Fleet).then(|| "fleet-dev".to_string()),
        kind,
        label: "l".into(),
        pid,
        started_at: now,
        last_heartbeat_at: Some(now),
        state,
        steps: vec![],
        blocked_on: None,
        binary_version: "0.0.0-test".into(),
        build_sha: "deadbee".into(),
    };
    store::save(home, &run).unwrap();
}

fn state(home: &Path) -> State {
    store::load(home, "r").unwrap().unwrap().state
}

#[test]
fn stopping_a_live_run_marks_it_and_says_what_still_finishes() {
    for kind in [RunKind::Job, RunKind::Workflow] {
        let home = tempfile::tempdir().unwrap();
        save(home.path(), kind, State::Running, std::process::id());
        let said = stop(home.path(), "r").unwrap();
        assert!(said.contains("is stopping"), "{said}");
        assert!(said.contains("shell step already running"), "{said}");
        assert_eq!(state(home.path()), State::Stopped);
    }
}

#[test]
fn a_live_or_paused_fleet_run_is_left_alone_and_the_command_is_named() {
    for before in [State::Running, State::Paused] {
        let home = tempfile::tempdir().unwrap();
        save(home.path(), RunKind::Fleet, before, std::process::id());
        let err = stop(home.path(), "r").unwrap_err().to_string();
        assert!(err.contains("`mur fleet stop dev`"), "{err}");
        assert_eq!(state(home.path()), before);
    }
}

/// Nothing else closes the record of a run whose process died, a fleet's too.
#[test]
fn a_run_whose_process_is_gone_can_still_be_closed() {
    for kind in [RunKind::Job, RunKind::Fleet] {
        let home = tempfile::tempdir().unwrap();
        save(home.path(), kind, State::Running, tests::dead_pid());
        let said = stop(home.path(), "r").unwrap();
        assert!(said.contains("already gone"), "{said}");
        assert_eq!(state(home.path()), State::Stopped);
    }
}

#[test]
fn a_finished_run_keeps_its_result() {
    let home = tempfile::tempdir().unwrap();
    save(home.path(), RunKind::Job, State::Done, std::process::id());
    assert_eq!(stop(home.path(), "r").unwrap(), "run r already done");
    assert_eq!(state(home.path()), State::Done);
    assert!(stop(home.path(), "ghost").is_err());
}
