use super::*;
use mur_common::fleet::{Fleet, FleetStep};

fn step(id: &str, deps: &[&str]) -> FleetStep {
    FleetStep {
        id: id.into(),
        member: "m".into(),
        task: String::new(),
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
        on_failure: Default::default(),
    }
}

fn fleet(procedure: Vec<FleetStep>) -> Fleet {
    Fleet {
        name: "dev".into(),
        display_name: String::new(),
        goal: "standing goal".into(),
        router: None,
        members: vec!["m".into()],
        team_id: None,
        channel_id: "fleet-dev".into(),
        procedure,
        rules: vec![],
        skills: vec![],
        loop_cfg: None,
        parallel: None,
        hitl: None,
        requires_programs: vec![],
        limits: None,
        needs: vec![],
    }
}

fn req(steps: &[&str], downstream: bool) -> RerunRequest {
    RerunRequest {
        steps: steps.iter().map(|s| s.to_string()).collect(),
        downstream,
    }
}

fn sorted(s: HashSet<String>) -> Vec<String> {
    let mut v: Vec<String> = s.into_iter().collect();
    v.sort();
    v
}

fn diamond() -> Fleet {
    fleet(vec![
        step("a", &[]),
        step("b", &["a"]),
        step("c", &[]),
        step("deliver", &["b", "c"]),
    ])
}

#[test]
fn rerun_takes_only_the_named_steps() {
    assert_eq!(
        sorted(expand(&diamond(), &req(&["b"], false)).unwrap()),
        ["b"]
    );
}

#[test]
fn downstream_adds_every_transitive_dependent() {
    assert_eq!(
        sorted(expand(&diamond(), &req(&["a"], true)).unwrap()),
        ["a", "b", "deliver"]
    );
}

#[test]
fn an_unknown_step_is_refused_with_the_real_ids() {
    let err = format!(
        "{:#}",
        expand(&diamond(), &req(&["nope"], false)).unwrap_err()
    );
    assert!(err.contains("no step `nope`"), "{err}");
    assert!(err.contains("a, b, c, deliver"), "{err}");
}

#[test]
fn a_fleet_without_a_procedure_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let err = resolve(tmp.path(), &fleet(vec![]), None, &req(&["a"], false)).unwrap_err();
    assert!(format!("{err:#}").contains("no `procedure:`"), "{err:#}");
}

#[test]
fn a_rerun_with_no_recorded_run_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let err = resolve(tmp.path(), &diamond(), None, &req(&["a"], false)).unwrap_err();
    assert!(format!("{err:#}").contains("no recorded run"), "{err:#}");
}
