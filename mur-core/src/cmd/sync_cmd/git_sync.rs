//! Device sync through a git remote: `~/.mur` is the repository.

use super::DeviceSyncDirection;
use super::git_markers;
use super::transport::{detect_git_branch, ensure_union_merge, run_git_in};
use super::workflow_lock::WorkflowLock;
use anyhow::{Context, Result, bail};
use std::path::Path;

/// What git leaves in its directory while an operation waits for the user.
const UNFINISHED: [&str; 5] = [
    "rebase-merge",
    "rebase-apply",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
];

pub(super) async fn sync(
    mur_dir: &Path,
    remote: &str,
    direction: DeviceSyncDirection,
    quiet: bool,
) -> Result<()> {
    // Another process that is in the middle of its rebase would look like one
    // that stopped on a conflict.
    let workflows_dir = mur_dir.join("workflows");
    std::fs::create_dir_all(&workflows_dir)?;
    let _lock = WorkflowLock::acquire(&workflows_dir).await?;

    // Initialize git repo in ~/.mur if needed
    if !mur_dir.join(".git").exists() {
        run_git_in(mur_dir, &["init"])?;
        run_git_in(mur_dir, &["remote", "add", "origin", remote])?;
    }
    stop_if_unfinished(mur_dir)?;

    // Both directions need this in place, and pull needs it most: the
    // open-items log is append-only and both machines append at EOF,
    // so an ordinary three-way merge conflicts on every single sync.
    // `merge=union` keeps both sides' lines instead, which is only safe
    // because the fold is upsert-by-id in timestamp order — duplicated
    // and interleaved lines reach the same answer either way.
    if let Err(e) = ensure_union_merge(mur_dir)
        && !quiet
    {
        eprintln!("  ⚠ could not write .gitattributes: {e}");
    }
    // Only a warning: a push removes the markers from the index anyway.
    if let Err(e) = git_markers::ignore(mur_dir)
        && !quiet
    {
        eprintln!("  ⚠ could not exclude sync markers from git: {e:#}");
    }

    if matches!(
        direction,
        DeviceSyncDirection::Pull | DeviceSyncDirection::Both
    ) {
        pull(mur_dir, quiet)?;
    }
    if matches!(
        direction,
        DeviceSyncDirection::Push | DeviceSyncDirection::Both
    ) {
        push(mur_dir, quiet)?;
    }
    Ok(())
}

/// A pull that never started is only a warning. It fails for uncommitted
/// changes and for an empty remote, and the push that follows is what clears
/// both.
fn pull(mur_dir: &Path, quiet: bool) -> Result<()> {
    let branch = detect_git_branch(mur_dir);
    if !quiet {
        eprintln!("  📥 Git pull...");
    }
    match run_git_in(mur_dir, &["pull", "--rebase", "origin", &branch]) {
        Ok(_) => {
            // Git also reports success when the changes it stashed for the
            // pull (`rebase.autoStash`) conflict with what it pulled.
            stop_if_unfinished(mur_dir)?;
            if !quiet {
                eprintln!("  ✓ Git pull complete.");
            }
        }
        Err(e) => {
            if !quiet {
                eprintln!("  ⚠ Git pull failed: {}", e);
            }
            stop_if_unfinished(mur_dir)?;
        }
    }
    Ok(())
}

fn push(mur_dir: &Path, quiet: bool) -> Result<()> {
    let branch = detect_git_branch(mur_dir);
    if !quiet {
        eprintln!("  📤 Git push...");
    }
    let _ = run_git_in(
        mur_dir,
        &[
            "add",
            "skills/",
            "workflows/",
            "config.yaml",
            ".gitattributes",
            mur_open_items::LOG_FILE,
        ],
    );
    git_markers::untrack(mur_dir)
        .context("nothing was committed: could not remove sync markers from git")?;
    // Commit may fail if nothing changed — that's fine
    if run_git_in(mur_dir, &["commit", "-m", "mur: auto-sync patterns"]).is_ok() {
        match run_git_in(mur_dir, &["push", "origin", &branch]) {
            Ok(_) => {
                if !quiet {
                    eprintln!("  ✓ Git push complete.");
                }
            }
            Err(e) => {
                if !quiet {
                    eprintln!("  ⚠ Git push failed: {}", e);
                }
            }
        }
    } else if !quiet {
        eprintln!("  ✓ Nothing to push (no changes).");
    }
    Ok(())
}

/// Adding and committing now would record a conflict as resolved, with the
/// conflict markers in the file or on a commit that is not on the branch. Only
/// the user can finish or cancel it.
fn stop_if_unfinished(mur_dir: &Path) -> Result<()> {
    for name in UNFINISHED {
        if git_markers::git_path(mur_dir, name)?.exists() {
            bail!(
                "git sync stopped: a rebase, merge, cherry-pick or revert in {} is not \
                 finished. Run `git status` there, then finish or cancel it and sync again. \
                 If a rebase stopped on `workflows/*.synced*` files, run \
                 `git rm --cached 'workflows/*.synced*'` and `git rebase --continue`, \
                 each time it stops",
                mur_dir.display()
            );
        }
    }
    if !run_git_in(mur_dir, &["ls-files", "--unmerged"])?.is_empty() {
        bail!(
            "git sync stopped: files in {} have unresolved conflicts. Run `git status` \
             there, resolve them, `git add` them and sync again. `git stash list` shows \
             whether git also kept your version",
            mur_dir.display()
        );
    }
    Ok(())
}
