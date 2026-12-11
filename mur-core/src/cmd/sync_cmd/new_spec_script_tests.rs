//! Spec 2026-12-11 §7 (`new-spec.sh`) and the §8 end-to-end row.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/skills/mur-brainstorm/scripts/new-spec.sh"
);
const DEFAULT_SPECS_DIR: &str = "docs/superpowers/specs";

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn run_in(cwd: &Path, args: &[&str]) -> Output {
    Command::new("sh")
        .arg(SCRIPT)
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}

fn stderr(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).unwrap()
}

fn project() -> (tempfile::TempDir, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let specs = t.path().join(DEFAULT_SPECS_DIR);
    std::fs::create_dir_all(&specs).unwrap();
    (t, specs)
}

#[test]
fn creates_dated_skeleton_and_prints_only_its_path() {
    let (t, _) = project();
    let o = run_in(t.path(), &["Builtin Skill Bundles!"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let want = format!(
        "{DEFAULT_SPECS_DIR}/{}-builtin-skill-bundles-design.md",
        today()
    );
    assert_eq!(stdout(&o), format!("{want}\n"));
    let body = std::fs::read_to_string(t.path().join(&want)).unwrap();
    for section in [
        "# Builtin Skill Bundles!",
        "**Date:**",
        "**Status:**",
        "## Problem",
        "## Decisions",
        "## Design",
        "## Testing",
        "## Non-goals",
    ] {
        assert!(body.contains(section), "skeleton missing {section:?}");
    }
}

#[test]
fn explicit_specs_dir_is_used() {
    let t = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(t.path().join("specs")).unwrap();
    let o = run_in(t.path(), &["a  b--c", "specs"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), format!("specs/{}-a-b-c-design.md\n", today()));
}

#[test]
fn refuses_to_overwrite() {
    let (t, specs) = project();
    let path = specs.join(format!("{}-x-design.md", today()));
    std::fs::write(&path, "mine").unwrap();
    let o = run_in(t.path(), &["x"]);
    assert!(!o.status.success());
    assert_eq!(stdout(&o), "");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
}

#[test]
fn empty_topic_fails() {
    let (t, _) = project();
    let o = run_in(t.path(), &[""]);
    assert!(!o.status.success());
    assert_eq!(stdout(&o), "");
}

#[test]
fn chinese_only_topic_fails_and_says_why() {
    let (t, specs) = project();
    let o = run_in(t.path(), &["技能套件"]);
    assert!(!o.status.success());
    assert!(
        stderr(&o).contains("ASCII"),
        "message must explain: {}",
        stderr(&o)
    );
    assert_eq!(std::fs::read_dir(specs).unwrap().count(), 0);
}

#[test]
fn missing_specs_dir_fails_and_is_not_created() {
    let t = tempfile::tempdir().unwrap();
    let o = run_in(t.path(), &["topic"]);
    assert!(!o.status.success());
    assert!(!t.path().join(DEFAULT_SPECS_DIR).exists());
}

#[test]
fn wrong_usage_fails() {
    let (t, _) = project();
    assert!(!run_in(t.path(), &[]).status.success());
    assert!(!run_in(t.path(), &["a", "b", "c"]).status.success());
}

#[test]
fn script_is_posix_sh_with_a_shebang_and_no_local_paths() {
    let src = std::fs::read_to_string(SCRIPT).unwrap();
    assert!(src.starts_with("#!/bin/sh\n"));
    for bad in ["/Users/", "/home/", "bash -", "[[", "local "] {
        assert!(
            !src.contains(bad),
            "script must stay POSIX and machine-independent: {bad:?}"
        );
    }
}

#[test]
fn end_to_end_install_puts_an_executable_working_script_on_disk() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let (home, root) = (tmp.path().join("home"), tmp.path().join("root"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    super::ensure_mur_skill(&home, &root).unwrap();
    let installed = root.join("skills/mur-brainstorm/scripts/new-spec.sh");
    let mode = std::fs::metadata(&installed).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755);
    let (proj, _) = project();
    let o = Command::new(&installed)
        .arg("e2e")
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(proj.path().join(stdout(&o).trim()).is_file());
}
