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
            mutual: vec![],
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

#[test]
fn transitive_upstream_mention_is_still_flagged() {
    // `c` runs after `a` (via `b`) but only `b`'s output is threaded in, so a
    // mention of `a` is still a missing edge.
    let f = fleet(
        "  - {id: a, member: a}\n  - {id: b, member: b, depends_on: [a]}\n  - {id: c, member: a, depends_on: [b], task: 'compare a with b'}\n",
    );
    assert_eq!(
        f.undeclared_step_refs(),
        vec![UndeclaredStepRefs {
            step: "c".into(),
            missing: vec!["a".into()],
            mutual: vec![],
        }]
    );
}

#[test]
fn mutual_mentions_are_marked_so_both_edges_are_not_added() {
    let f = fleet(
        "  - {id: x, member: a, task: 'agree with y'}\n  - {id: y, member: b, task: 'agree with x'}\n",
    );
    let refs = f.undeclared_step_refs();
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0].mutual, vec!["y"]);
    assert_eq!(refs[1].mutual, vec!["x"]);
}

#[test]
fn prefix_id_is_found_beside_a_longer_one() {
    let f = fleet(
        "  - {id: tally-1, member: a}\n  - {id: tally-10, member: a}\n  - {id: s, member: b, task: 'tally-10 then tally-1'}\n",
    );
    assert_eq!(
        f.undeclared_step_refs()[0].missing,
        vec!["tally-1", "tally-10"]
    );
}

#[test]
fn id_inside_a_longer_mentioned_id_is_not_matched() {
    // Ids have no format rule, so `build.v2` is legal; a mention of it must
    // not also count as a mention of `build`.
    let f = fleet(
        "  - {id: build, member: a}\n  - {id: build.v2, member: a}\n  - {id: s, member: b, task: 'use build.v2 output'}\n",
    );
    assert_eq!(f.undeclared_step_refs()[0].missing, vec!["build.v2"]);
}

#[test]
fn non_ascii_letters_are_separators() {
    // Pinned on purpose: an id written inside a CJK sentence with no spaces
    // must still match, at the cost of `éplan` also matching `plan`.
    let f = fleet("  - {id: plan, member: a}\n  - {id: s, member: b, task: '先看plan的結果'}\n");
    assert_eq!(f.undeclared_step_refs()[0].missing, vec!["plan"]);
}

#[test]
fn overlapping_longer_id_still_hides_the_shorter_one() {
    // `match_indices` does not report overlapping hits: in `a.a.a.a` it finds
    // `a.a.a` at 0 only, so the `a.a` at 4 must still count as inside the
    // overlapping `a.a.a` at 2.
    let f = fleet(
        "  - {id: a.a, member: a}\n  - {id: a.a.a, member: a}\n  - {id: s, member: b, depends_on: [a.a.a], task: 'see a.a.a.a'}\n",
    );
    assert!(
        f.undeclared_step_refs().is_empty(),
        "{:?}",
        f.undeclared_step_refs()
    );
}

#[test]
fn separate_mentions_of_short_and_long_id_both_count() {
    let f = fleet(
        "  - {id: build, member: a}\n  - {id: build.v2, member: a}\n  - {id: s, member: b, task: 'use build.v2 then compare build'}\n",
    );
    assert_eq!(
        f.undeclared_step_refs(),
        vec![UndeclaredStepRefs {
            step: "s".into(),
            missing: vec!["build".into(), "build.v2".into()],
            mutual: vec![],
        }]
    );
}

#[test]
fn declared_longer_id_does_not_expose_the_shorter_one() {
    // Containment is resolved before `depends_on` is applied: `build` inside
    // the declared `build.v2` is not a mention of `build`.
    let f = fleet(
        "  - {id: build, member: a}\n  - {id: build.v2, member: a}\n  - {id: s, member: b, depends_on: [build.v2], task: 'use build.v2'}\n",
    );
    assert!(
        f.undeclared_step_refs().is_empty(),
        "{:?}",
        f.undeclared_step_refs()
    );
}

#[test]
fn overlapping_multibyte_ids_step_whole_characters() {
    // The overlap scan must advance by a full character: stepping one byte
    // would slice `猫` mid-character and panic.
    let f = fleet(
        "  - {id: 猫.猫, member: a}\n  - {id: 猫.猫.猫, member: a}\n  - {id: s, member: b, depends_on: [猫.猫.猫], task: 'see 猫.猫.猫.猫'}\n",
    );
    assert!(
        f.undeclared_step_refs().is_empty(),
        "{:?}",
        f.undeclared_step_refs()
    );
}
