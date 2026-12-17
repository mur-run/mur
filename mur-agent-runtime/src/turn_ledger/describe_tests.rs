use super::*;

#[test]
fn describe_target_picks_the_identifying_argument() {
    let bash = serde_json::json!({"command": "cargo test", "timeout_secs": 600});
    assert_eq!(describe_target("bash", &bash, None), "cargo test");
    let edit = serde_json::json!({"path": "src/lib.rs", "old_string": "x"});
    assert_eq!(describe_target("edit_file", &edit, None), "src/lib.rs");
    // Unknown tool: fall back to the whole input rather than an empty cell.
    assert!(!describe_target("mcp__media__x", &serde_json::json!({"q": 1}), None).is_empty());
    // Long commands are cut so the table stays a table.
    let long = serde_json::json!({"command": "x".repeat(RUNAWAY_BACKSTOP + 1)});
    assert!(describe_target("bash", &long, None).chars().count() <= RUNAWAY_BACKSTOP);
    // Newlines would break the row.
    let multi = serde_json::json!({"command": "a\nb"});
    assert_eq!(describe_target("bash", &multi, None), "a b");
}

#[test]
fn dispatched_fleet_target_keeps_its_recoverable_run_id() {
    let input = serde_json::json!({"fleet": "deep-research", "goal": "research it"});
    let output = serde_json::json!({
        "run_id": "fleet-deep-research-01a0bd40",
        "status": "dispatched"
    })
    .to_string();

    assert_eq!(
        describe_target_with_result("fleet_run", &input, &output, None),
        "deep-research → fleet-deep-research-01a0bd40"
    );
}

#[test]
fn fleet_target_ignores_missing_or_non_dispatched_handles() {
    let input = serde_json::json!({"fleet": "deep-research", "goal": "research it"});
    assert_eq!(
        describe_target_with_result("fleet_run", &input, "not json", None),
        "deep-research"
    );
    assert_eq!(
        describe_target_with_result(
            "fleet_run",
            &input,
            &serde_json::json!({"run_id": "old-run", "status": "failed"}).to_string(),
            None,
        ),
        "deep-research"
    );
}

#[test]
fn describe_target_drops_empty_args() {
    // `{}` is punctuation, not a target — the card line reads better bare.
    assert_eq!(
        describe_target("mcp__media__stats", &serde_json::json!({}), None),
        ""
    );
    assert_eq!(
        describe_target("mcp__media__stats", &serde_json::Value::Null, None),
        ""
    );
}

/// #2917 review I1: a value with surrounding whitespace sits at the edge of
/// the command. Trimming first would strip that whitespace, `mask` would no
/// longer match the stored value, and the whole secret would be saved.
#[test]
fn a_secret_with_edge_whitespace_is_masked_before_the_trim() {
    for (name, value, cmd) in [
        ("TRAIL", "sk-trail-abcdefgh\n", "echo sk-trail-abcdefgh\n"),
        ("LEAD", " sk-lead-abcdefgh", " sk-lead-abcdefgh | wc -c"),
    ] {
        let vault = crate::secrets::SecretVault::new();
        vault.set(name, value).unwrap();
        let target = describe_target("bash", &serde_json::json!({"command": cmd}), Some(&vault));
        let bare = value.trim();
        assert!(!target.contains(bare), "{name}: secret kept: {target:?}");
        assert!(
            target.contains(&format!("[SECRET:{name}]")),
            "{name}: not masked: {target:?}"
        );
    }
}
