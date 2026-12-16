use super::*;

fn fleet(steps: &str) -> Fleet {
    serde_yaml::from_str(&format!(
        "name: council\nchannel_id: fleet-council\nmembers: [a, b]\nprocedure:\n{steps}"
    ))
    .unwrap()
}

#[test]
fn flags_task_mention_missing_from_depends_on() {
    let f = fleet(
        "  - {id: tally-1, member: a}\n  - {id: rev, member: b}\n  - {id: tally-2, member: a, depends_on: [rev], task: 'If tally-1 says PASS, skip.'}\n",
    );
    assert_eq!(
        f.undeclared_step_refs(),
        vec![UndeclaredStepRefs {
            step: "tally-2".into(),
            missing: vec!["tally-1".into()],
        }]
    );
}

#[test]
fn declared_dependency_is_clean() {
    let f = fleet(
        "  - {id: tally-1, member: a}\n  - {id: tally-2, member: a, depends_on: [tally-1], task: 'If tally-1 says PASS, skip.'}\n",
    );
    assert!(f.undeclared_step_refs().is_empty());
}

#[test]
fn matches_whole_ids_only() {
    let f = fleet(
        "  - {id: tally-1, member: a}\n  - {id: s, member: b, task: 'see tally-10 and pre-tally-1 and tally_1'}\n",
    );
    assert!(f.undeclared_step_refs().is_empty());
}

#[test]
fn matches_id_next_to_punctuation() {
    let f =
        fleet("  - {id: p1, member: a}\n  - {id: s, member: b, task: 'read (p1), then: p1.'}\n");
    assert_eq!(f.undeclared_step_refs()[0].missing, vec!["p1"]);
}

#[test]
fn forward_reference_to_a_dependent_is_not_flagged() {
    // `draft` mentions `review`, but `review` depends on `draft`: declaring it
    // would be a cycle, so it is not a missing edge.
    let f = fleet(
        "  - {id: draft, member: a, task: 'review will check this'}\n  - {id: mid, member: b, depends_on: [draft]}\n  - {id: review, member: b, depends_on: [mid]}\n",
    );
    assert!(f.undeclared_step_refs().is_empty());
}

#[test]
fn self_mention_and_empty_procedure_are_clean() {
    let f = fleet("  - {id: p1, member: a, task: 'you are p1'}\n");
    assert!(f.undeclared_step_refs().is_empty());
    let f: Fleet = serde_yaml::from_str("name: c\nchannel_id: fleet-c\nmembers: [a]\n").unwrap();
    assert!(f.undeclared_step_refs().is_empty());
}

#[test]
fn reports_every_missing_id_in_procedure_order() {
    let f = fleet(
        "  - {id: b1, member: a}\n  - {id: a1, member: a}\n  - {id: s, member: b, task: 'a1 then b1'}\n",
    );
    assert_eq!(f.undeclared_step_refs()[0].missing, vec!["b1", "a1"]);
}
