use super::*;

/// The smallest flat workflow YAML that loads. Everything else in
/// `KnowledgeBase` carries a serde default — including `schema`, which
/// fills in as 3. Pinned as a test because hand-writing this file is
/// otherwise a guessing game against a `#[serde(flatten)]` struct.
#[test]
fn minimal_flat_workflow_yaml_loads() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("workflows");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("probe.yaml"),
        "name: probe\n\
             description: two shell steps\n\
             content: what this workflow is for\n\
             steps:\n\
             - order: 1\n  description: first\n  command: echo one\n\
             - order: 2\n  description: second\n  command: echo two\n",
    )
    .unwrap();

    let store = WorkflowYamlStore::new(dir).unwrap();
    let w = store.get("probe").unwrap();
    assert_eq!(w.steps.len(), 2);
    assert_eq!(w.base.schema, 3, "schema defaults, it is not required");
    assert_eq!(w.steps[0].command.as_deref(), Some("echo one"));
}

/// Negative control: what the user actually sees when a required field is
/// missing. `#[serde(flatten)]` is known to degrade serde's missing-field
/// messages, so assert the message still names the field.
#[test]
fn missing_required_field_names_the_field() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("workflows");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("probe.yaml"),
        "name: probe\ndescription: d\nsteps:\n- order: 1\n  description: s\n",
    )
    .unwrap();

    let err = format!(
        "{:#}",
        WorkflowYamlStore::new(dir)
            .unwrap()
            .get("probe")
            .unwrap_err()
    );
    assert!(
        err.contains("content"),
        "error should name the missing field, got: {err}"
    );
}

/// Write a skill.yaml under `<home>/skills/<name>/`.
fn write_skill(home: &std::path::Path, name: &str, category: &str, procedure: bool) {
    let dir = home.join("skills").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let proc_block = if procedure {
        "\n  procedure:\n    steps:\n    - description: echo hi\n      id: s1\n      command: echo hi\n"
    } else {
        "\n"
    };
    std::fs::write(
        dir.join("skill.yaml"),
        format!(
            "name: {name}\nversion: 1.0.0\npublisher: human:test\n\
                 description: test skill\ncategory: {category}\nprovenance: human\n\
                 content:\n  abstract: t{proc_block}"
        ),
    )
    .unwrap();
}

#[test]
fn find_workflow_skill_matches_exact_runnable_only() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    write_skill(home, "nightly-scan", "workflow", true);
    write_skill(home, "no-procedure", "workflow", false);
    write_skill(home, "not-a-workflow", "context", true);

    // A runnable workflow skill resolves.
    assert!(find_workflow_skill(home, "nightly-scan").unwrap().is_some());
    // category:Workflow without a procedure has nothing to execute.
    assert!(find_workflow_skill(home, "no-procedure").unwrap().is_none());
    // Other categories are not workflows.
    assert!(
        find_workflow_skill(home, "not-a-workflow")
            .unwrap()
            .is_none()
    );
    // Exact only — a schedule fires without a TTY, and a fuzzy match
    // would be refused at run time, making the schedule a silent no-op.
    assert!(find_workflow_skill(home, "nightly").unwrap().is_none());
    assert!(
        find_workflow_skill(home, "nightly-scan-extra")
            .unwrap()
            .is_none()
    );
    // Missing skills dir is not an error.
    assert!(
        find_workflow_skill(tmp.path().join("nope").as_path(), "x")
            .unwrap()
            .is_none()
    );
}

#[test]
fn create_draft_workflow_persists_draft() {
    let tmp = tempfile::tempdir().unwrap();
    let store =
        crate::store::workflow_yaml::WorkflowYamlStore::new(tmp.path().join("workflows")).unwrap();
    create_draft_workflow_in(
        &store,
        "test-then-commit",
        "Run tests then commit",
        "after editing code",
        &["s1".into(), "s2".into()],
    )
    .unwrap();
    assert!(store.exists("test-then-commit"));
    let wf = store.get("test-then-commit").unwrap();
    assert_eq!(wf.base.maturity, mur_common::knowledge::Maturity::Draft);
    assert_eq!(wf.trigger, "after editing code");
}

#[test]
fn a_fuzzy_match_prompt_cannot_hide_the_workflow_name() {
    let name = "wipe\r\u{1b}[2K\u{1b}[8m\nRun \"tests\"? \u{202e}";
    let (found, question) = fuzzy_prompt(
        "test\u{1b}[8m",
        name,
        Some(name),
        "semantic search",
        Some(0.71),
    );
    for text in [&found, &question] {
        assert!(!text.chars().any(char::is_control), "{text:?}");
        assert!(!text.contains('\u{202e}'), "{text:?}");
        assert!(text.contains("wipe"), "{text:?}");
    }
}

#[test]
fn a_fuzzy_match_prompt_shows_an_ordinary_name_as_is() {
    let (found, question) = fuzzy_prompt(
        "部署",
        "部署 staging",
        Some("部署 staging"),
        "semantic search",
        Some(0.71),
    );
    assert_eq!(
        found,
        "⚠ No workflow named \"部署\". Closest match (via semantic search, 71% similar): \"部署 staging\"."
    );
    assert_eq!(question, "Run \"部署 staging\"? [y/N] ");
}

#[test]
fn a_fuzzy_match_prompt_names_a_file_that_differs_from_the_name() {
    // Two files can both say `name: deploy`, so the name alone is not enough.
    let (found, question) = fuzzy_prompt("dep", "deploy", Some("foo\r"), "keyword match", None);
    for text in [&found, &question] {
        assert!(text.contains("\"deploy\" (foo"), "{text:?}");
        assert!(!text.contains('\r'), "{text:?}");
    }
}

#[test]
fn a_skill_that_does_not_parse_is_not_a_missing_skill() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    write_skill(home, "nightly", "workflow", true);
    write_skill(home, "broken", "workflow", true);
    std::fs::write(home.join("skills/broken/skill.yaml"), "name: [").unwrap();

    let err = format!("{:#}", find_workflow_skill(home, "broken").unwrap_err());
    assert!(err.contains("skill.yaml"), "{err}");
    // It does not stop the others.
    assert!(find_workflow_skill(home, "nightly").unwrap().is_some());
    assert!(find_workflow_skill(home, "absent").unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn a_skill_that_is_off_limits_is_not_a_missing_skill() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    write_skill(home, "nightly", "workflow", true);
    let dir = home.join("skills/nightly");
    let chmod = |mode| {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    chmod(0o000);
    let off_limits = std::fs::read_dir(&dir).is_err(); // Not for root.
    let found = find_workflow_skill(home, "nightly");
    chmod(0o755);
    assert_eq!(found.is_err(), off_limits);
}

#[test]
fn a_schedule_takes_only_what_a_run_would_take() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let store = WorkflowYamlStore::new(home.join("workflows")).unwrap();
    write_skill(home, "nightly", "workflow", true);
    ensure_runnable(&store, home, "nightly").unwrap();
    assert!(ensure_runnable(&store, home, "absent").is_err());

    // A run takes the file before the skill, so a broken file cannot be scheduled.
    std::fs::write(home.join("workflows/nightly.yaml"), "name: [").unwrap();
    let err = format!(
        "{:#}",
        ensure_runnable(&store, home, "nightly").unwrap_err()
    );
    assert!(err.contains("Failed to parse workflow YAML"), "{err}");
}
