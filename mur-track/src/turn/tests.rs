use super::*;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) {
    let st = Command::new("git")
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(st.success(), "git {args:?} failed in {}", dir.display());
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).unwrap()
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

/// A repo with one commit, then a dirty tracked file and an untracked one —
/// the state a user's checkout is usually in when a turn starts.
fn dirty_repo() -> tempfile::TempDir {
    let td = tempfile::tempdir().unwrap();
    git(td.path(), &["init", "-q"]);
    std::fs::write(td.path().join(".gitignore"), "target/\n.worktrees/\n").unwrap();
    std::fs::write(td.path().join("keep.txt"), "keep").unwrap();
    std::fs::write(td.path().join("gone.txt"), "gone").unwrap();
    std::fs::create_dir(td.path().join("src")).unwrap();
    std::fs::write(td.path().join("src/lib.rs"), "fn a() {}").unwrap();
    git(td.path(), &["add", "."]);
    git(td.path(), &["commit", "-q", "-m", "init"]);
    // Dirty state the turn must inherit but never report.
    std::fs::write(td.path().join("keep.txt"), "keep-dirty").unwrap();
    std::fs::write(td.path().join("untracked.txt"), "new").unwrap();
    // Ignored build output must not be part of the tree clone.
    std::fs::create_dir(td.path().join("target")).unwrap();
    std::fs::write(td.path().join("target/big.o"), "bin").unwrap();
    td
}

/// `tempdir` on macOS lives under /var → /private/var; canonicalize so paths
/// compare equal with what git reports.
fn root(td: &tempfile::TempDir) -> PathBuf {
    super::canonicalize(td.path()).unwrap()
}

#[test]
fn create_clones_dirty_tree_and_shares_git() {
    let td = dirty_repo();
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-a", TreeClone::Copy).unwrap();
    let p = track.path();
    assert_eq!(p, project.join(WORKTREES_DIR).join("turn-a"));
    assert_eq!(
        read(&p.join("keep.txt")),
        "keep-dirty",
        "dirty state inherited"
    );
    assert_eq!(read(&p.join("untracked.txt")), "new", "untracked inherited");
    assert!(
        p.join(".git").is_file(),
        ".git is a worktree pointer, not a clone"
    );
    assert!(
        !p.join("target").exists(),
        "ignored build output is not cloned by the tree copy"
    );
    // Shared object store: the track resolves the same HEAD as the project.
    assert_eq!(
        git_out(p, &["rev-parse", "HEAD"]),
        git_out(&project, &["rev-parse", "HEAD"])
    );
    assert!(
        track.diff_files().unwrap().is_empty(),
        "nothing changed yet, so nothing is reported — including pre-existing dirt"
    );
}

#[test]
fn diff_reports_only_the_turns_edits_relative_to_project() {
    let td = dirty_repo();
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-b", TreeClone::Copy).unwrap();
    let p = track.path().to_path_buf();
    std::fs::write(p.join("src/lib.rs"), "fn a() { changed }").unwrap();
    std::fs::write(p.join("brand-new.txt"), "hi").unwrap();
    std::fs::remove_file(p.join("gone.txt")).unwrap();
    // Touching ignored output must stay invisible.
    std::fs::create_dir_all(p.join("target")).unwrap();
    std::fs::write(p.join("target/x.o"), "x").unwrap();

    let mut got = track.diff_files().unwrap();
    got.sort();
    assert_eq!(
        got,
        vec![
            PathBuf::from("brand-new.txt"),
            PathBuf::from("gone.txt"),
            PathBuf::from("src/lib.rs"),
        ]
    );
}

#[test]
fn promote_propagates_edits_and_deletions() {
    let td = dirty_repo();
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-c", TreeClone::Copy).unwrap();
    let p = track.path().to_path_buf();
    std::fs::write(p.join("src/lib.rs"), "fn a() { changed }").unwrap();
    std::fs::write(p.join("brand-new.txt"), "hi").unwrap();
    std::fs::remove_file(p.join("gone.txt")).unwrap();

    let out = track.promote().unwrap();
    assert!(out.conflicts.is_empty());
    assert_eq!(out.promoted.len(), 3);
    assert_eq!(read(&project.join("src/lib.rs")), "fn a() { changed }");
    assert_eq!(read(&project.join("brand-new.txt")), "hi");
    assert!(!project.join("gone.txt").exists(), "deletion propagated");
    // Untouched dirt is left exactly as the user had it.
    assert_eq!(read(&project.join("keep.txt")), "keep-dirty");
    assert_eq!(read(&project.join("untracked.txt")), "new");
}

/// #2987: a file changed in the project after the track was created and
/// changed differently in the track is a conflict — the project keeps its
/// content, the other files still promote.
#[test]
fn promote_never_overwrites_a_file_the_project_changed_meanwhile() {
    let td = dirty_repo();
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-x", TreeClone::Copy).unwrap();
    let p = track.path().to_path_buf();
    std::fs::write(p.join("src/lib.rs"), "fn a() { turn }").unwrap();
    std::fs::write(p.join("brand-new.txt"), "hi").unwrap();
    std::fs::write(project.join("src/lib.rs"), "fn a() { user }").unwrap();

    let out = track.promote().unwrap();
    assert_eq!(out.conflicts, vec![PathBuf::from("src/lib.rs")]);
    assert_eq!(out.promoted, vec![PathBuf::from("brand-new.txt")]);
    assert_eq!(read(&project.join("src/lib.rs")), "fn a() { user }");
    assert_eq!(read(&project.join("brand-new.txt")), "hi");
    assert_eq!(
        read(&p.join("src/lib.rs")),
        "fn a() { turn }",
        "track keeps its side"
    );
}

/// #2987, the real incident: dirty base, `git checkout -- f` in the track
/// (restores HEAD, not the base), the real edit lands in the project.
#[test]
fn promote_keeps_project_work_when_the_track_reverted_to_head() {
    let td = dirty_repo();
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-r", TreeClone::Copy).unwrap();
    let p = track.path().to_path_buf();
    git(&p, &["checkout", "--", "keep.txt"]);
    assert_eq!(read(&p.join("keep.txt")), "keep");
    std::fs::write(project.join("keep.txt"), "keep-wip4").unwrap();

    let out = track.promote().unwrap();
    assert_eq!(out.conflicts, vec![PathBuf::from("keep.txt")]);
    assert_eq!(read(&project.join("keep.txt")), "keep-wip4");
}

/// The project already holds exactly what the track has: nothing to copy,
/// and not a conflict.
#[test]
fn promote_treats_identical_concurrent_change_as_done() {
    let td = dirty_repo();
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-s", TreeClone::Copy).unwrap();
    std::fs::write(track.path().join("src/lib.rs"), "same").unwrap();
    std::fs::write(project.join("src/lib.rs"), "same").unwrap();

    let out = track.promote().unwrap();
    assert!(out.conflicts.is_empty());
    assert_eq!(out.promoted, vec![PathBuf::from("src/lib.rs")]);
}

#[test]
fn destroy_removes_dir_and_registration_but_keeps_branch_commits() {
    let td = dirty_repo();
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-d", TreeClone::Copy).unwrap();
    let p = track.path().to_path_buf();
    // The agent's intended workflow: branch → commit inside the track.
    git(&p, &["checkout", "-q", "-b", "feat/from-track"]);
    std::fs::write(p.join("src/lib.rs"), "fn a() { committed }").unwrap();
    git(&p, &["add", "-A"]);
    git(&p, &["commit", "-q", "-m", "from track"]);

    track.destroy().unwrap();
    assert!(!p.exists());
    assert!(
        !git_out(&project, &["worktree", "list"]).contains("turn-d"),
        "worktree registration removed"
    );
    let msg = git_out(&project, &["log", "-1", "--format=%s", "feat/from-track"]);
    assert_eq!(msg.trim(), "from track", "branch survives the worktree");
}

#[test]
fn create_refuses_unsafe_names_and_non_repos() {
    let td = tempfile::tempdir().unwrap();
    let err = TurnTrack::create(td.path(), "turn-x", TreeClone::Copy).unwrap_err();
    // A temp dir nested inside some repo (e.g. TMPDIR under ~/.mur) is not a
    // repo root rather than not a repo; both are the refusal under test.
    let msg = err.to_string();
    assert!(
        msg.contains("not a git repository") || msg.contains("repository root"),
        "{err}"
    );
    assert!(!td.path().join(WORKTREES_DIR).exists());

    let td = dirty_repo();
    for evil in ["../up", "a/b", "UPPER", ""] {
        let err = TurnTrack::create(&root(&td), evil, TreeClone::Copy).unwrap_err();
        assert!(
            err.to_string().contains("invalid track name"),
            "{evil}: {err}"
        );
    }
}

#[test]
fn open_resumes_an_existing_track_with_its_base() {
    let td = dirty_repo();
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-e", TreeClone::Copy).unwrap();
    std::fs::write(track.path().join("brand-new.txt"), "hi").unwrap();
    let reopened = TurnTrack::open(&project, "turn-e").unwrap();
    assert_eq!(
        reopened.diff_files().unwrap(),
        vec![PathBuf::from("brand-new.txt")]
    );
}

#[test]
fn display_path_maps_track_paths_back_to_the_project() {
    let td = dirty_repo();
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-f", TreeClone::Copy).unwrap();
    let inside = track.path().join("src/lib.rs");
    assert_eq!(track.display_path(&inside), project.join("src/lib.rs"));
    let outside = PathBuf::from("/elsewhere/x");
    assert_eq!(track.display_path(&outside), outside);
}

#[cfg(target_os = "macos")]
#[test]
fn apfs_clone_produces_the_same_tree_as_copy() {
    let td = dirty_repo();
    let project = root(&td);
    // A symlink and a nested dir, the two shapes `cp -c` handles differently
    // from a naive copy.
    std::fs::create_dir_all(project.join("src/deep")).unwrap();
    std::fs::write(project.join("src/deep/x.rs"), "x").unwrap();
    std::os::unix::fs::symlink("keep.txt", project.join("link.txt")).unwrap();

    let track = TurnTrack::create(&project, "turn-apfs", TreeClone::ApfsClone).unwrap();
    let p = track.path();
    assert_eq!(read(&p.join("keep.txt")), "keep-dirty");
    assert_eq!(read(&p.join("untracked.txt")), "new");
    assert_eq!(read(&p.join("src/deep/x.rs")), "x");
    assert!(
        p.join("link.txt").is_symlink(),
        "symlink preserved as symlink"
    );
    assert!(
        p.join(".git").is_file(),
        "worktree pointer kept, not overwritten"
    );
    assert!(!p.join("target").exists(), "skip dirs honoured");
    assert!(track.diff_files().unwrap().is_empty());
    // Still copy-on-write: editing the track must not touch the project.
    std::fs::write(p.join("keep.txt"), "track-side").unwrap();
    assert_eq!(read(&project.join("keep.txt")), "keep-dirty");
    assert_eq!(track.diff_files().unwrap(), vec![PathBuf::from("keep.txt")]);
}

#[test]
fn detect_picks_a_method_that_works_here() {
    let td = dirty_repo();
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-detect", TreeClone::detect()).unwrap();
    assert_eq!(read(&track.path().join("keep.txt")), "keep-dirty");
}

/// Manual: `cargo test -p mur-track --lib bench_turn_track -- --ignored --nocapture`
/// from inside a real checkout. Prints create / diff / destroy wall time.
#[test]
#[ignore]
fn bench_turn_track() {
    use std::time::Instant;
    let project =
        super::canonicalize(Path::new(&std::env::var("MUR_BENCH_PROJECT").unwrap())).unwrap();
    for method in [TreeClone::detect(), TreeClone::Copy] {
        let t0 = Instant::now();
        let track = TurnTrack::create(&project, "bench-turn", method).unwrap();
        let create = t0.elapsed();
        let t1 = Instant::now();
        let n = track.diff_files().unwrap().len();
        let diff = t1.elapsed();
        let t2 = Instant::now();
        track.destroy().unwrap();
        let destroy = t2.elapsed();
        eprintln!("{method:?}: create {create:?}  diff {diff:?} ({n} files)  destroy {destroy:?}");
    }
}

/// A project that does NOT ignore `.worktrees/` or `target/` (no .gitignore
/// at all) lists them as untracked. They are skipped by the clone, so they
/// must be skipped by the base too — or the turn would look like it deleted
/// them, and `promote` would make that real.
#[test]
fn skipped_dirs_in_the_project_are_never_reported_or_deleted() {
    let td = tempfile::tempdir().unwrap();
    git(td.path(), &["init", "-q"]);
    std::fs::write(td.path().join("a.txt"), "a").unwrap();
    git(td.path(), &["add", "."]);
    git(td.path(), &["commit", "-q", "-m", "init"]);
    let project = root(&td);
    std::fs::create_dir_all(project.join("target/debug")).unwrap();
    std::fs::write(project.join("target/debug/bin"), "bin").unwrap();
    std::fs::create_dir_all(project.join("sub/node_modules/x")).unwrap();
    std::fs::write(project.join("sub/node_modules/x/i.js"), "js").unwrap();
    // A track from an earlier turn, kept for review.
    std::fs::create_dir_all(project.join(".worktrees/turn-old")).unwrap();
    std::fs::write(project.join(".worktrees/turn-old/a.txt"), "old").unwrap();

    let track = TurnTrack::create(&project, "turn-g", TreeClone::Copy).unwrap();
    assert!(track.diff_files().unwrap().is_empty());
    assert!(track.promote().unwrap().promoted.is_empty());
    assert!(project.join("target/debug/bin").exists());
    assert!(project.join("sub/node_modules/x/i.js").exists());
    assert!(project.join(".worktrees/turn-old/a.txt").exists());
    // And the project's own status no longer lists tracks as untracked —
    // the repo-local exclude was written, the user's .gitignore untouched.
    let st = git_out(&project, &["status", "--porcelain"]);
    assert!(!st.contains(".worktrees"), "{st}");
    assert!(!project.join(".gitignore").exists());
}

/// A build dir under any name (`CARGO_TARGET_DIR=.cargo-target-qa`) carries
/// a `CACHEDIR.TAG`; it is skipped like `target/` — never cloned, reported or
/// deleted (#2330). A tag without the spec's signature is ordinary content.
#[test]
fn cachedir_tagged_dirs_are_skipped_whatever_their_name() {
    let td = tempfile::tempdir().unwrap();
    git(td.path(), &["init", "-q"]);
    std::fs::write(td.path().join("a.txt"), "a").unwrap();
    git(td.path(), &["add", "."]);
    git(td.path(), &["commit", "-q", "-m", "init"]);
    let project = root(&td);
    let tag = "Signature: 8a477f597d28d172789f06886806bc55\n# cargo\n";
    for dir in [".cargo-target-qa", "sub/build-out"] {
        std::fs::create_dir_all(project.join(dir).join("debug")).unwrap();
        std::fs::write(project.join(dir).join("CACHEDIR.TAG"), tag).unwrap();
        std::fs::write(project.join(dir).join("debug/bin"), "bin").unwrap();
    }
    std::fs::create_dir_all(project.join("notes")).unwrap();
    std::fs::write(project.join("notes/CACHEDIR.TAG"), "not a real tag").unwrap();
    std::fs::write(project.join("notes/n.md"), "keep").unwrap();

    let track = TurnTrack::create(&project, "turn-c", TreeClone::Copy).unwrap();
    let t = track.path();
    assert!(!t.join(".cargo-target-qa").exists());
    assert!(!t.join("sub/build-out").exists());
    assert_eq!(read(&t.join("notes/n.md")), "keep");
    assert!(track.diff_files().unwrap().is_empty());
    assert!(track.promote().unwrap().promoted.is_empty());
    assert!(project.join(".cargo-target-qa/debug/bin").exists());
    assert!(project.join("sub/build-out/debug/bin").exists());
}

/// A tagged dir that holds TRACKED files is cloned like any other: skipped,
/// its files would read as deleted in the track and `promote` would delete
/// them from the project (#2332 review). Its edits still promote.
#[test]
fn cachedir_tagged_dir_with_tracked_files_is_cloned_and_kept() {
    let td = tempfile::tempdir().unwrap();
    git(td.path(), &["init", "-q"]);
    std::fs::create_dir_all(td.path().join("cache")).unwrap();
    std::fs::write(
        td.path().join("cache/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    std::fs::write(td.path().join("cache/data"), "tracked").unwrap();
    std::fs::write(td.path().join("a.txt"), "a").unwrap();
    git(td.path(), &["add", "."]);
    git(td.path(), &["commit", "-q", "-m", "init"]);
    let project = root(&td);

    let track = TurnTrack::create(&project, "turn-t", TreeClone::Copy).unwrap();
    assert_eq!(read(&track.path().join("cache/data")), "tracked");
    assert!(track.diff_files().unwrap().is_empty());
    std::fs::write(track.path().join("cache/data"), "edited").unwrap();
    track.promote().unwrap();
    assert_eq!(read(&project.join("cache/data")), "edited");
    assert!(project.join("cache/CACHEDIR.TAG").exists());
}

/// Windows: `std::fs::canonicalize` returns `\\?\C:\...`, which git rejects
/// in `worktree add` and which never matches the shell's view of a path.
#[cfg(windows)]
#[test]
fn canonicalize_strips_the_verbatim_prefix() {
    let td = tempfile::tempdir().unwrap();
    let p = super::canonicalize(td.path()).unwrap();
    assert!(!p.to_string_lossy().starts_with(r"\\?\"), "{}", p.display());
    assert_eq!(
        p,
        std::fs::canonicalize(&p)
            .map(super::strip_verbatim)
            .unwrap()
    );
}

/// A repo with `n` committed files under `src/`.
fn repo_with_files(n: usize) -> tempfile::TempDir {
    let td = tempfile::tempdir().unwrap();
    git(td.path(), &["init", "-q"]);
    std::fs::create_dir(td.path().join("src")).unwrap();
    for i in 0..n {
        std::fs::write(td.path().join(format!("src/f{i}.rs")), format!("{i}")).unwrap();
    }
    git(td.path(), &["add", "."]);
    git(td.path(), &["commit", "-q", "-m", "init"]);
    td
}

/// The 2026-10-26 incident: another turn ran `git worktree remove --force`
/// on a live track; the working tree was emptied but the registration
/// survived, and promote poured 2136 deletions into the project.
#[test]
fn promote_refuses_an_emptied_track() {
    let td = repo_with_files(MASS_DELETE_MIN * 2);
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-h", TreeClone::Copy).unwrap();
    std::fs::remove_dir_all(track.path().join("src")).unwrap();

    let err = track.promote().unwrap_err().to_string();
    assert!(err.contains("refusing to promote"), "{err}");
    assert_eq!(
        std::fs::read_dir(project.join("src")).unwrap().count(),
        MASS_DELETE_MIN * 2,
        "project untouched"
    );
    assert!(track.path().exists(), "track kept for review");
}

#[test]
fn promote_refuses_a_track_without_its_git_pointer() {
    let td = dirty_repo();
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-i", TreeClone::Copy).unwrap();
    std::fs::remove_file(track.path().join("gone.txt")).unwrap();
    std::fs::remove_file(track.path().join(".git")).unwrap();

    assert!(track.promote().is_err());
    assert!(project.join("gone.txt").exists(), "nothing promoted");
}

#[test]
fn promote_allows_deleting_a_minority_of_a_large_repo() {
    let td = repo_with_files(MASS_DELETE_MIN * 3);
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-j", TreeClone::Copy).unwrap();
    for i in 0..MASS_DELETE_MIN {
        std::fs::remove_file(track.path().join(format!("src/f{i}.rs"))).unwrap();
    }
    assert_eq!(track.promote().unwrap().promoted.len(), MASS_DELETE_MIN);
    assert!(!project.join("src/f0.rs").exists());
}

#[test]
fn promote_allows_a_small_repo_to_delete_most_of_itself() {
    let td = repo_with_files(4);
    let project = root(&td);
    let track = TurnTrack::create(&project, "turn-k", TreeClone::Copy).unwrap();
    for i in 0..3 {
        std::fs::remove_file(track.path().join(format!("src/f{i}.rs"))).unwrap();
    }
    assert_eq!(track.promote().unwrap().promoted.len(), 3);
}

/// A turn track that has replaced the committed file `gone.txt`.
fn replaced(td: &tempfile::TempDir, with: impl FnOnce(&Path)) -> TurnTrack {
    let track = TurnTrack::create(&root(td), "turn-swap", TreeClone::Copy).unwrap();
    let at = track.path().join("gone.txt");
    std::fs::remove_file(&at).unwrap();
    with(&at);
    track
}

fn swap_and_undo(with: impl FnOnce(&Path), after: impl FnOnce(&Path)) {
    let td = dirty_repo();
    let project = root(&td);
    let track = replaced(&td, with);
    let agent = tempfile::tempdir().unwrap();
    let store = crate::UndoStore::new(agent.path());
    let files = track.diff_files().unwrap();
    let mut m = store.snapshot("t", &project, track.path(), &files).unwrap();
    let out = track.promote().unwrap();
    assert!(out.conflicts.is_empty(), "{:?}", out.conflicts);
    after(&project);
    assert_eq!(store.drift(&m).unwrap(), []);
    store.undo(&mut m).unwrap();
    assert_eq!(read(&project.join("gone.txt")), "gone");
    assert_eq!(read(&project.join("keep.txt")), "keep-dirty");
}

#[test]
fn a_file_replaced_by_a_directory_is_promoted_and_undone() {
    swap_and_undo(
        |at| {
            std::fs::create_dir_all(at.join("deep")).unwrap();
            std::fs::write(at.join("deep/n"), "n").unwrap();
        },
        |project| assert_eq!(read(&project.join("gone.txt/deep/n")), "n"),
    );
    swap_and_undo(
        |at| std::fs::create_dir(at).unwrap(),
        |project| assert!(project.join("gone.txt").is_dir()),
    );
}

#[cfg(unix)]
#[test]
fn a_file_replaced_by_a_symlink_is_promoted_and_undone() {
    swap_and_undo(
        |at| std::os::unix::fs::symlink("keep.txt", at).unwrap(),
        |project| assert!(project.join("gone.txt").is_symlink()),
    );
}

/// The refusal must come before the project's file is removed.
#[test]
fn promote_refuses_a_nested_repository_and_keeps_the_file() {
    let td = dirty_repo();
    let track = replaced(&td, |at| {
        let repo = at.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        std::fs::write(repo.join("f"), "f").unwrap();
    });
    let err = track.promote().unwrap_err();
    assert!(format!("{err:#}").contains("nested"), "{err:#}");
    assert_eq!(read(&root(&td).join("gone.txt")), "gone");
}

#[test]
fn a_conflict_covers_what_the_turn_put_below_it() {
    let td = dirty_repo();
    let project = root(&td);
    let track = replaced(&td, |at| {
        std::fs::create_dir(at).unwrap();
        std::fs::write(at.join("n"), "n").unwrap();
    });
    std::fs::write(project.join("gone.txt"), "user edit").unwrap();
    let out = track.promote().unwrap();
    assert_eq!(out.conflicts, ["gone.txt", "gone.txt/n"].map(PathBuf::from));
    assert_eq!(read(&project.join("gone.txt")), "user edit");
}

/// Turn replaces the committed directory `src` using `with`.
fn replaced_dir(td: &tempfile::TempDir, with: impl FnOnce(&Path)) -> TurnTrack {
    let track = TurnTrack::create(&root(td), "turn-dir", TreeClone::Copy).unwrap();
    let at = track.path().join("src");
    std::fs::remove_dir_all(&at).unwrap();
    with(&at);
    track
}

fn snapshot(track: &TurnTrack, agent: &Path) -> (crate::UndoStore, crate::TurnManifest) {
    let store = crate::UndoStore::new(agent);
    let files = track.diff_files().unwrap();
    let m = store
        .snapshot("t", track.project(), track.path(), &files)
        .unwrap();
    (store, m)
}

#[test]
fn a_directory_replaced_by_a_file_is_promoted_and_undone() {
    let td = dirty_repo();
    let project = root(&td);
    let track = replaced_dir(&td, |at| std::fs::write(at, "file").unwrap());
    let agent = tempfile::tempdir().unwrap();
    let (store, mut m) = snapshot(&track, agent.path());
    assert!(track.promote().unwrap().conflicts.is_empty());
    assert_eq!(read(&project.join("src")), "file");
    assert_eq!(store.drift(&m).unwrap(), []);
    store.undo(&mut m).unwrap();
    assert_eq!(read(&project.join("src/lib.rs")), "fn a() {}");
}

/// The link's target holds a file of the same name as one in the directory.
#[cfg(unix)]
#[test]
fn a_directory_replaced_by_a_symlink_never_touches_the_target() {
    let td = dirty_repo();
    let project = root(&td);
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("lib.rs"), "outside").unwrap();
    let track = replaced_dir(&td, |at| {
        std::os::unix::fs::symlink(outside.path(), at).unwrap()
    });
    let agent = tempfile::tempdir().unwrap();
    let (store, mut m) = snapshot(&track, agent.path());
    assert!(track.promote().unwrap().conflicts.is_empty());
    assert!(project.join("src").is_symlink());
    assert_eq!(read(&outside.path().join("lib.rs")), "outside");
    assert_eq!(store.drift(&m).unwrap(), []);

    store.undo(&mut m).unwrap();
    assert!(!project.join("src").is_symlink());
    assert_eq!(read(&project.join("src/lib.rs")), "fn a() {}");
    assert_eq!(read(&outside.path().join("lib.rs")), "outside");
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
}

/// Neither an ignored file nor an edit made during the turn is in the undo.
#[test]
fn promote_keeps_a_directory_holding_files_the_turn_did_not_see() {
    for (file, bytes) in [("src/x.o", "ignored"), ("src/lib.rs", "user edit")] {
        let td = dirty_repo();
        let project = root(&td);
        std::fs::write(project.join(".git/info/exclude"), "*.o\n").unwrap();
        let track = replaced_dir(&td, |at| std::fs::write(at, "file").unwrap());
        std::fs::write(project.join(file), bytes).unwrap();
        let out = track.promote().unwrap();
        assert_eq!(out.conflicts, ["src", "src/lib.rs"].map(PathBuf::from));
        assert_eq!(read(&project.join(file)), bytes);
    }
}

/// The user put the link there while the turn ran.
#[cfg(unix)]
#[test]
fn promote_does_not_write_through_a_symlink_in_the_project() {
    let td = dirty_repo();
    let project = root(&td);
    let outside = tempfile::tempdir().unwrap();
    let track = TurnTrack::create(&project, "turn-new", TreeClone::Copy).unwrap();
    std::fs::create_dir(track.path().join("new")).unwrap();
    std::fs::write(track.path().join("new/f"), "f").unwrap();
    std::os::unix::fs::symlink(outside.path(), project.join("new")).unwrap();
    let out = track.promote().unwrap();
    assert_eq!(out.conflicts, [PathBuf::from("new/f")]);
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn undo_refuses_to_restore_through_a_symlink_made_after_the_turn() {
    let td = dirty_repo();
    let project = root(&td);
    let outside = tempfile::tempdir().unwrap();
    let track = TurnTrack::create(&project, "turn-late", TreeClone::Copy).unwrap();
    std::fs::write(track.path().join("gone.txt"), "edited").unwrap();
    std::fs::write(track.path().join("src/lib.rs"), "edited").unwrap();
    let agent = tempfile::tempdir().unwrap();
    let (store, mut m) = snapshot(&track, agent.path());
    track.promote().unwrap();
    std::fs::rename(project.join("src"), project.join("moved")).unwrap();
    std::os::unix::fs::symlink(outside.path(), project.join("src")).unwrap();

    let err = store.undo(&mut m).unwrap_err().to_string();
    assert!(err.contains("src is not a directory now"), "{err}");
    assert_eq!(read(&project.join("gone.txt")), "edited", "nothing undone");
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
}

/// Files below a directory the turn replaced with a symlink are deletions,
/// even when the link's target has files of the same names.
#[cfg(unix)]
#[test]
fn mass_delete_guard_counts_files_behind_a_symlinked_parent() {
    let n = MASS_DELETE_MIN * 2;
    let td = dirty_repo();
    let project = root(&td);
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.join("many")).unwrap();
    for i in 0..n {
        std::fs::write(project.join(format!("many/f{i}")), "in").unwrap();
        std::fs::write(outside.path().join(format!("f{i}")), "out").unwrap();
    }
    git(&project, &["add", "many"]);
    git(&project, &["commit", "-q", "-m", "many"]);

    let track = TurnTrack::create(&project, "turn-link", TreeClone::Copy).unwrap();
    std::fs::remove_dir_all(track.path().join("many")).unwrap();
    std::os::unix::fs::symlink(outside.path(), track.path().join("many")).unwrap();

    let err = track.promote().unwrap_err().to_string();
    assert!(err.contains("looks emptied"), "{err}");
    for i in 0..n {
        assert_eq!(read(&project.join(format!("many/f{i}"))), "in");
        assert_eq!(read(&outside.path().join(format!("f{i}"))), "out");
    }
}
