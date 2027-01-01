//! Whole git syncs of devices that share one remote.

use super::DeviceSyncDirection::{self, Both, Pull, Push};
use super::git_sync::sync;
use super::transport::run_git_in;
use std::path::{Path, PathBuf};

const MARKER: &str = "workflows/demo.synced";
const WORKFLOW: &str = "workflows/demo.yaml";

fn git(dir: &Path, args: &[&str]) -> String {
    run_git_in(dir, args).unwrap().trim().to_string()
}

struct Devices {
    root: tempfile::TempDir,
}

impl Devices {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        git(
            root.path(),
            &["init", "-q", "--bare", "-b", "main", "r.git"],
        );
        Self { root }
    }

    fn device(&self, name: &str) -> Device {
        let dir = self.root.path().join(name);
        let remote = self.root.path().join("r.git");
        let remote = remote.to_string_lossy().into_owned();
        std::fs::create_dir(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["remote", "add", "origin", &remote]);
        for (key, value) in [
            ("user.name", "t"),
            ("user.email", "t@example.com"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
            ("core.editor", "true"),
        ] {
            git(&dir, &["config", key, value]);
        }
        Device { dir, remote }
    }

    /// Two devices with a marker that an earlier MUR committed.
    fn with_committed_marker() -> (Self, Device, Device) {
        let devices = Self::new();
        let a = devices.device("a");
        for dir in ["skills", "workflows"] {
            std::fs::create_dir(a.dir.join(dir)).unwrap();
        }
        a.write("skills/s.md", "s\n");
        a.write("config.yaml", "{}\n");
        a.write(mur_open_items::LOG_FILE, "");
        super::transport::ensure_union_merge(&a.dir).unwrap();
        a.write(WORKFLOW, "v1\n");
        a.write(MARKER, "old\n");
        a.commit_all();
        git(&a.dir, &["push", "-q", "origin", "main"]);
        let b = devices.device("b");
        git(&b.dir, &["pull", "-q", "origin", "main"]);
        (devices, a, b)
    }
}

struct Device {
    dir: PathBuf,
    remote: String,
}

impl Device {
    async fn sync(&self, direction: DeviceSyncDirection) -> anyhow::Result<()> {
        sync(&self.dir, &self.remote, direction, true).await
    }

    fn write(&self, path: &str, body: &str) {
        std::fs::write(self.dir.join(path), body).unwrap();
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join(path)).ok()
    }

    /// As an earlier MUR did.
    fn commit_all(&self) {
        git(&self.dir, &["add", "."]);
        git(&self.dir, &["commit", "-qm", "earlier MUR"]);
    }

    fn head(&self) -> String {
        git(&self.dir, &["rev-parse", "HEAD"])
    }

    fn remote_files(&self) -> String {
        git(&self.dir, &["fetch", "-q", "origin", "main"]);
        git(&self.dir, &["ls-tree", "-r", "--name-only", "FETCH_HEAD"])
    }

    fn remote_workflow(&self) -> String {
        git(&self.dir, &["fetch", "-q", "origin", "main"]);
        git(&self.dir, &["show", &format!("FETCH_HEAD:{WORKFLOW}")])
    }
}

#[tokio::test]
async fn a_pulled_removal_keeps_the_workflow_and_the_lock_file() {
    let (_devices, a, b) = Devices::with_committed_marker();
    a.sync(Both).await.unwrap();
    assert_eq!(a.read(MARKER).as_deref(), Some("old\n"));
    assert!(!a.remote_files().contains("synced"));

    let lock = super::workflow_lock::lock_path(&b.dir.join("workflows"));
    b.sync(Pull).await.unwrap();
    assert_eq!(b.read(MARKER), None);
    assert_eq!(b.read(WORKFLOW).as_deref(), Some("v1\n"));
    assert!(lock.exists());
    b.write(WORKFLOW, "v2\n");
    b.sync(Push).await.unwrap();
    assert_eq!(b.remote_workflow(), "v2");
    assert!(!b.remote_files().contains("lock"));
}

/// The first pull does not start, because of the changes.
#[tokio::test]
async fn uncommitted_changes_reach_the_remote_after_a_removal() {
    let (_devices, a, b) = Devices::with_committed_marker();
    a.sync(Both).await.unwrap();
    b.write(MARKER, "new\n");
    b.write(WORKFLOW, "v2\n");
    b.sync(Both).await.unwrap();
    assert_eq!(b.read(MARKER).as_deref(), Some("new\n"));
    // The remote refused the push. The next one has nothing new to commit.
    assert_eq!(b.remote_workflow(), "v1");
    b.sync(Pull).await.unwrap();
    b.sync(Push).await.unwrap();
    assert_eq!(b.remote_workflow(), "v2");
    assert!(!b.remote_files().contains("synced"));
}

#[tokio::test]
async fn a_conflict_stops_every_sync_until_the_user_resolves_it() {
    let (_devices, a, b) = Devices::with_committed_marker();
    a.sync(Both).await.unwrap();
    b.write(MARKER, "new\n");
    b.write(WORKFLOW, "v2\n");
    b.commit_all();

    let error = b.sync(Both).await.unwrap_err().to_string();
    assert!(error.contains("is not finished"), "{error}");
    let head = b.head();
    let status = git(&b.dir, &["status", "--porcelain"]);
    assert!(status.contains(MARKER), "{status}");
    for direction in [Pull, Push, Both] {
        b.sync(direction).await.unwrap_err();
        assert_eq!(b.head(), head);
        assert_eq!(git(&b.dir, &["status", "--porcelain"]), status);
    }

    // What the message says.
    git(&b.dir, &["rm", "-q", "--cached", "workflows/*.synced*"]);
    git(&b.dir, &["rebase", "--continue"]);
    assert_eq!(b.read(MARKER).as_deref(), Some("new\n"));
    assert_eq!(b.read(WORKFLOW).as_deref(), Some("v2\n"));
    b.sync(Push).await.unwrap();
    assert_eq!(b.remote_workflow(), "v2");
    assert!(!b.remote_files().contains("synced"));
}

/// Git reports success for this pull and leaves no rebase behind.
#[tokio::test]
async fn a_conflict_with_stashed_changes_is_not_pushed() {
    let (_devices, a, b) = Devices::with_committed_marker();
    a.write(WORKFLOW, "a\n");
    a.sync(Both).await.unwrap();
    git(&b.dir, &["config", "rebase.autoStash", "true"]);
    b.write(WORKFLOW, "b\n");

    let error = b.sync(Both).await.unwrap_err().to_string();
    assert!(error.contains("unresolved conflicts"), "{error}");
    let head = b.head();
    assert!(b.read(WORKFLOW).unwrap().contains("<<<<<<<"));
    b.sync(Push).await.unwrap_err();
    assert_eq!(b.head(), head);
    assert_eq!(b.remote_workflow(), "a");

    b.write(WORKFLOW, "both\n");
    git(&b.dir, &["add", WORKFLOW]);
    b.sync(Push).await.unwrap();
    assert_eq!(b.remote_workflow(), "both");
}

#[tokio::test]
async fn nothing_is_committed_when_the_markers_cannot_be_removed() {
    let (_devices, a, _b) = Devices::with_committed_marker();
    a.write(WORKFLOW, "v2\n");
    let head = a.head();
    let index_lock = a.dir.join(".git/index.lock");
    std::fs::write(&index_lock, "").unwrap();
    let error = a.sync(Push).await.unwrap_err().to_string();
    assert!(error.contains("nothing was committed"), "{error}");
    assert_eq!(a.head(), head);

    std::fs::remove_file(index_lock).unwrap();
    a.sync(Push).await.unwrap();
    assert_eq!(a.remote_workflow(), "v2");
    assert!(!a.remote_files().contains("synced"));
}

/// An empty remote has no branch to pull yet.
#[tokio::test]
async fn the_first_sync_fills_an_empty_remote() {
    let devices = Devices::new();
    let a = devices.device("a");
    for dir in ["skills", "workflows"] {
        std::fs::create_dir(a.dir.join(dir)).unwrap();
    }
    a.write("skills/s.md", "s\n");
    a.write("config.yaml", "{}\n");
    a.write(mur_open_items::LOG_FILE, "");
    a.write(WORKFLOW, "v1\n");
    a.sync(Both).await.unwrap();
    assert_eq!(a.remote_workflow(), "v1");
}

/// The removal of the marker alone must not pass for a complete sync.
#[tokio::test]
async fn an_edit_reaches_the_remote_when_other_synced_paths_are_missing() {
    let devices = Devices::new();
    let a = devices.device("a");
    std::fs::create_dir(a.dir.join("workflows")).unwrap();
    a.write(WORKFLOW, "v1\n");
    a.write(MARKER, "old\n");
    a.commit_all();
    a.write(WORKFLOW, "v2\n");
    a.sync(Push).await.unwrap();
    assert_eq!(a.remote_workflow(), "v2");
    assert!(!a.remote_files().contains("synced"));
}

#[tokio::test]
async fn paths_the_user_ignores_stay_out_and_do_not_stop_the_sync() {
    let (_devices, a, _b) = Devices::with_committed_marker();
    git(&a.dir, &["rm", "-q", "--cached", "config.yaml"]);
    a.write(".gitignore", "config.yaml\nskills/\n");
    a.write("skills/s.md", "s2\n");
    a.write("skills/new.md", "n\n");
    a.write(WORKFLOW, "v2\n");
    a.sync(Push).await.unwrap();
    assert_eq!(a.remote_workflow(), "v2");
    let files = a.remote_files();
    assert!(!files.contains("config.yaml"), "{files}");
    assert!(!files.contains("new.md"), "{files}");
    // Still tracked, so the ignore rule does not apply to it.
    assert_eq!(git(&a.dir, &["show", "FETCH_HEAD:skills/s.md"]), "s2");
}

#[tokio::test]
async fn a_change_git_cannot_add_or_commit_is_an_error() {
    let (_devices, a, _b) = Devices::with_committed_marker();
    a.write(WORKFLOW, "v2\n");
    let head = a.head();
    // Git cannot add a repository that has no commit.
    git(&a.dir, &["init", "-q", "skills/empty"]);
    let error = format!("{:#}", a.sync(Push).await.unwrap_err());
    assert!(error.contains("nothing was committed"), "{error}");
    assert!(error.contains("skills/"), "{error}");
    assert_eq!(a.head(), head);
    std::fs::remove_dir_all(a.dir.join("skills/empty")).unwrap();

    git(&a.dir, &["config", "commit.gpgsign", "true"]);
    git(&a.dir, &["config", "gpg.program", "no-such-program"]);
    let error = a.sync(Push).await.unwrap_err().to_string();
    assert!(error.contains("could not commit"), "{error}");
    assert_eq!(a.remote_workflow(), "v1");

    git(&a.dir, &["config", "commit.gpgsign", "false"]);
    a.sync(Push).await.unwrap();
    assert_eq!(a.remote_workflow(), "v2");
}
