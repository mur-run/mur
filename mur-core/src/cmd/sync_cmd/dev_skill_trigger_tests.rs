/// Every dev-discipline keyword trigger must be a valid regex — the
/// runtime trigger matcher compiles them with `regex::Regex::new`.
#[test]
fn dev_skill_keyword_triggers_compile() {
    let yamls: &[&str] = &[
        include_str!("../../skills/mur_dev.yaml"),
        include_str!("../../skills/mur_grilling.yaml"),
        include_str!("../../skills/mur-brainstorm/skill.yaml"),
        include_str!("../../skills/mur_domain_modeling.yaml"),
        include_str!("../../skills/mur_writing_plans.yaml"),
        include_str!("../../skills/mur_tickets.yaml"),
        include_str!("../../skills/mur_executing_plans.yaml"),
        include_str!("../../skills/mur_delegate_dev.yaml"),
        include_str!("../../skills/mur_worktree.yaml"),
        include_str!("../../skills/mur_tdd.yaml"),
        include_str!("../../skills/mur_debugging.yaml"),
        include_str!("../../skills/mur_code_review.yaml"),
        include_str!("../../skills/mur_receiving_review.yaml"),
        include_str!("../../skills/mur_verification.yaml"),
        include_str!("../../skills/mur_finishing_branch.yaml"),
        include_str!("../../skills/mur_merge_conflicts.yaml"),
        include_str!("../../skills/mur_skill_authoring.yaml"),
    ];
    for y in yamls {
        let m = mur_common::skill::parse_canonical(y).expect("parse");
        for t in &m.triggers {
            if let Some(p) = &t.pattern {
                regex::Regex::new(p)
                    .unwrap_or_else(|e| panic!("{}: trigger regex fails to compile: {e}", m.name));
            }
        }
    }
}

/// `mur-code-review` must fire on how people actually ask for a review, in
/// both languages: `審 PR 2711` / `審核 PR 2711` used to miss entirely, and
/// `review PR 2711` only worked because the model followed mur-dev's routing
/// table — the keyword regex itself was case-sensitive and demanded
/// "this|the|my" before the noun.
#[test]
fn code_review_keyword_trigger_matches_zh_and_en_review_requests() {
    let m = mur_common::skill::parse_canonical(include_str!("../../skills/mur_code_review.yaml"))
        .expect("parse");
    let rx = m
        .triggers
        .iter()
        .find(|t| matches!(t.kind, mur_common::skill::TriggerKind::Keyword))
        .and_then(|t| t.pattern.as_deref())
        .map(|p| regex::Regex::new(p).expect("trigger regex compiles"))
        .expect("mur-code-review has a keyword trigger");
    for p in [
        "審 PR 2711",
        "審PR 2711",
        "審核 PR 2711",
        "審核這個 diff",
        "審查 PR 2711",
        "幫我審一下 PR #2711",
        "review PR 2711",
        "Review PR #2711",
        "please review this diff",
        "幫我review PR 2711",
        "code review please",
    ] {
        assert!(rx.is_match(p), "should fire: {p}");
    }
    for p in [
        "hi",
        "今天天氣如何",
        "幫我寫一封信",
        "preview the page",
        "open PR 2711",
    ] {
        assert!(!rx.is_match(p), "should not fire: {p}");
    }
}
