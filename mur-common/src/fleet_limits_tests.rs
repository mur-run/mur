use super::*;

fn fleet(loop_cfg: Option<FleetLoop>, limits: Option<crate::limits::Limits>) -> Fleet {
    Fleet {
        name: "dev".into(),
        display_name: String::new(),
        goal: "g".into(),
        router: None,
        team_id: None,
        members: vec![],
        channel_id: "fleet-dev".into(),
        procedure: vec![],
        rules: vec![],
        skills: vec![],
        loop_cfg,
        parallel: None,
        hitl: None,
        requires_programs: vec![],
        limits,
        needs: vec![],
    }
}

/// §6: a fleet written before `limits:` existed keeps its bound — the old
/// loop.deadline / loop.budget_usd are read as limits until it is
/// rewritten. An explicit `limits:` block wins outright, even if empty.
#[test]
fn legacy_loop_fields_are_read_as_limits_only_when_the_block_is_absent() {
    let lc = FleetLoop {
        trigger: "manual".into(),
        max_iterations: 8,
        budget_usd: 5.0,
        deadline: "2h".into(),
        done_when: String::new(),
        min_synthesis_chars: None,
        max_unsourced_reports: None,
    };
    let legacy = fleet(Some(lc.clone()), None)
        .limits_or_legacy()
        .expect("derived");
    assert_eq!(legacy.deadline.as_deref(), Some("2h"));
    assert_eq!(legacy.cost_usd, Some(5.0));
    assert_eq!(legacy.stuck, None, "the old loop had no stuck setting");

    // Zero / empty legacy values are absence, not a value.
    let zero = FleetLoop {
        budget_usd: 0.0,
        deadline: String::new(),
        ..lc.clone()
    };
    assert_eq!(fleet(Some(zero), None).limits_or_legacy(), None);

    // An explicit block, even empty, is authoritative.
    let explicit = fleet(Some(lc), Some(crate::limits::Limits::default())).limits_or_legacy();
    assert_eq!(explicit, Some(crate::limits::Limits::default()));

    // Round trip: a fleet without limits serialises without the key.
    let yaml = serde_yaml_ng::to_string(&fleet(None, None)).unwrap();
    assert!(!yaml.contains("limits"), "{yaml}");
}

/// `needs:` round-trips and is absent from the YAML when empty — a fleet
/// that declares nothing gets no preflight and no new key.
#[test]
fn needs_round_trip_and_stay_absent_when_empty() {
    let mut f = fleet(None, None);
    assert!(!serde_yaml_ng::to_string(&f).unwrap().contains("needs"));
    f.needs = vec!["write_file".into(), "bash".into()];
    let yaml = serde_yaml_ng::to_string(&f).unwrap();
    assert!(yaml.contains("needs:"), "{yaml}");
    let back: Fleet = serde_yaml_ng::from_str(&yaml).unwrap();
    assert_eq!(
        back.needs,
        vec!["write_file".to_string(), "bash".to_string()]
    );
}

fn proc_fleet(extra: &str) -> Fleet {
    serde_yaml::from_str(&format!(
        "name: council\nchannel_id: fleet-council\nmembers: [a, b]\n{extra}"
    ))
    .unwrap()
}

#[test]
fn procedure_absent_is_empty_and_not_serialized() {
    let f = proc_fleet("");
    assert!(f.procedure.is_empty());
    assert!(f.validate_procedure().is_ok());
    assert!(!serde_yaml::to_string(&f).unwrap().contains("procedure"));
}

#[test]
fn procedure_parses_and_keeps_dep_order() {
    let f = proc_fleet(
        "procedure:\n  - {id: p1, member: a, task: one}\n  - {id: p2, member: b}\n  - {id: r, member: a, task: rev, depends_on: [p2, p1]}\n",
    );
    assert_eq!(f.procedure.len(), 3);
    assert_eq!(f.procedure[1].task, "");
    assert_eq!(f.procedure[2].depends_on, vec!["p2", "p1"]);
    assert!(f.validate_procedure().is_ok());
}

#[test]
fn procedure_rejects_unknown_member() {
    let f = proc_fleet("procedure:\n  - {id: p1, member: ghost}\n");
    let err = f.validate_procedure().unwrap_err();
    assert!(err.contains("ghost"), "{err}");
}

#[test]
fn procedure_rejects_duplicate_and_empty_ids() {
    let f = proc_fleet("procedure:\n  - {id: p1, member: a}\n  - {id: p1, member: b}\n");
    assert!(f.validate_procedure().unwrap_err().contains("p1"));
    let f = proc_fleet("procedure:\n  - {id: '  ', member: a}\n");
    assert!(f.validate_procedure().is_err());
}

#[test]
fn procedure_rejects_missing_dep() {
    let f = proc_fleet("procedure:\n  - {id: p1, member: a, depends_on: [nope]}\n");
    let err = f.validate_procedure().unwrap_err();
    assert!(err.contains("nope"), "{err}");
}

#[test]
fn procedure_rejects_oversize() {
    let steps: String = (0..=FLEET_PROCEDURE_MAX_STEPS)
        .map(|i| format!("  - {{id: s{i}, member: a}}\n"))
        .collect();
    let f = proc_fleet(&format!("procedure:\n{steps}"));
    assert!(f.validate_procedure().is_err());
}

#[test]
fn procedure_and_parallel_are_exclusive() {
    let mut f = proc_fleet("procedure:\n  - {id: p1, member: a}\n");
    f.parallel = Some(serde_yaml::from_str("judge:\n  model: m\ntracks: []\n").unwrap());
    let err = f.validate_procedure().unwrap_err();
    assert!(err.contains("parallel"), "{err}");
}
