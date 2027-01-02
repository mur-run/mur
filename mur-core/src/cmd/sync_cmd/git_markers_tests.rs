use super::git_markers::{ignore, untrack};
use super::transport::run_git_in;
use super::{workflow_base, workflow_lock, workflow_pull, workflow_sent};
use std::path::{Path, PathBuf};

fn git(dir: &Path, args: &[&str]) -> String {
    run_git_in(dir, args).unwrap()
}

fn configure(dir: &Path) {
    git(dir, &["config", "user.name", "t"]);
    git(dir, &["config", "user.email", "t@example.com"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    git(dir, &["config", "core.autocrlf", "false"]);
}

fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    configure(dir.path());
    std::fs::create_dir(dir.path().join("workflows")).unwrap();
    dir
}

/// Every file the sync code keeps for this device, by the paths it uses.
fn device_files(mur_dir: &Path) -> Vec<PathBuf> {
    let workflows = mur_dir.join("workflows");
    vec![
        workflow_pull::synced_path(&workflows, "demo"),
        workflow_base::base_path(&workflows, "demo"),
        workflow_sent::sent_path(&workflows, "demo"),
        workflow_lock::lock_path(&workflows),
    ]
}

fn write_all(mur_dir: &Path) {
    std::fs::write(mur_dir.join("workflows/demo.yaml"), "v1\n").unwrap();
    for path in device_files(mur_dir) {
        std::fs::write(path, "x\n").unwrap();
    }
}

fn tracked(mur_dir: &Path) -> String {
    git(mur_dir, &["ls-files"]).trim().to_string()
}

#[test]
fn only_the_workflow_is_added() {
    let dir = repo();
    write_all(dir.path());
    ignore(dir.path()).unwrap();
    git(dir.path(), &["add", "workflows/"]);
    assert_eq!(tracked(dir.path()), "workflows/demo.yaml");
    assert!(!dir.path().join(".gitignore").exists());
}

#[test]
fn rules_are_added_once_and_keep_the_users_lines() {
    let dir = repo();
    let exclude = dir.path().join(".git/info/exclude");
    std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    std::fs::write(&exclude, "mine").unwrap();
    ignore(dir.path()).unwrap();
    let once = std::fs::read_to_string(&exclude).unwrap();
    ignore(dir.path()).unwrap();
    assert_eq!(std::fs::read_to_string(&exclude).unwrap(), once);
    assert!(once.starts_with("mine\n/workflows/"), "{once}");
}

#[test]
fn committed_markers_leave_git_but_stay_on_the_device() {
    let dir = repo();
    write_all(dir.path());
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "earlier MUR"]);
    // Changed since, as after a cloud sync.
    std::fs::write(&device_files(dir.path())[0], "y\n").unwrap();

    ignore(dir.path()).unwrap();
    git(dir.path(), &["add", "workflows/"]);
    untrack(dir.path()).unwrap();
    git(dir.path(), &["commit", "-qm", "sync"]);

    assert_eq!(tracked(dir.path()), "workflows/demo.yaml");
    assert_eq!(git(dir.path(), &["status", "--porcelain"]), "");
    for path in device_files(dir.path()) {
        assert!(path.exists(), "{}", path.display());
    }
    // Nothing left to remove is not an error.
    untrack(dir.path()).unwrap();
}

/// Both devices stop tracking markers whose content differs.
#[test]
fn two_devices_can_both_untrack() {
    let a = repo();
    write_all(a.path());
    git(a.path(), &["add", "."]);
    git(a.path(), &["commit", "-qm", "earlier MUR"]);
    let b = tempfile::tempdir().unwrap();
    let source = a.path().to_string_lossy().to_string();
    git(b.path(), &["clone", "-q", &source, "."]);
    configure(b.path());

    for (dir, marker) in [(a.path(), "a\n"), (b.path(), "b\n")] {
        std::fs::write(&device_files(dir)[0], marker).unwrap();
        ignore(dir).unwrap();
        git(dir, &["add", "workflows/"]);
        untrack(dir).unwrap();
        git(dir, &["commit", "-qm", "sync"]);
    }
    git(b.path(), &["pull", "-q", "--rebase", "origin", "main"]);

    assert_eq!(tracked(b.path()), "workflows/demo.yaml");
    assert_eq!(git(b.path(), &["status", "--porcelain"]), "");
}

#[cfg(unix)]
#[test]
fn a_linked_exclude_file_stays_a_link() {
    use std::os::unix::fs::PermissionsExt;
    let dir = repo();
    let target = dir.path().join("my-excludes");
    std::fs::write(&target, "mine\n").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    let exclude = dir.path().join(".git/info/exclude");
    std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&exclude);
    std::os::unix::fs::symlink(&target, &exclude).unwrap();
    ignore(dir.path()).unwrap();
    assert!(exclude.is_symlink());
    let body = std::fs::read_to_string(&target).unwrap();
    assert!(body.starts_with("mine\n/workflows/"), "{body}");
    let mode = std::fs::metadata(&target).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644);
}
