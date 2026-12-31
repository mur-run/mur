//! What a cloud pull does to the workflows on this device.
//!
//! `<name>.synced` holds the hash of the content this device and the server
//! last agreed on. Comparing both sides with it tells an edit made here from
//! one made elsewhere, so a pull never discards an edit that was not uploaded.

use super::transport::md5_simple;
use super::workflow_base::{ensure_base, mark_base, mark_synced};
use super::workflow_lock::WorkflowLock;
use super::workflow_sent;
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Holds the local versions a pull had to replace. Outside `workflows/`, so
/// they are neither loaded nor uploaded as workflows.
const CONFLICTS_DIR: &str = "workflow-conflicts";

/// The workflows a push must not upload after a pull, because that could
/// replace a newer version on the server.
#[derive(Debug, Default)]
pub(super) enum HeldBack {
    #[default]
    Nothing,
    Names(HashSet<String>),
    /// The server's list was not read, so any of them could be older.
    All,
}

impl HeldBack {
    fn holds(&self, name: &str) -> bool {
        match self {
            Self::Nothing => false,
            Self::Names(names) => names.contains(name),
            Self::All => true,
        }
    }

    /// Whether the push must skip `name`, which is due for upload. Notes it
    /// in `held` so the user can be told.
    pub fn hold(&self, name: &str, held: &mut Vec<String>) -> bool {
        let holds = self.holds(name);
        if holds {
            held.push(name.to_string());
        }
        holds
    }

    /// What to tell the user about the uploads skipped in `held`. Says nothing
    /// about the local files: the same pull may have replaced some of them.
    pub fn notice(&self, held: &[String]) -> Option<String> {
        if held.is_empty() {
            return None;
        }
        let why = match self {
            Self::All => "the server's workflows could not be pulled",
            _ => "their pull could not be completed safely",
        };
        Some(format!(
            "  ⚠ Did not upload {} workflow(s), because {why}: {}",
            held.len(),
            held.join(", "),
        ))
    }
}

/// Does not suggest `mur workflow delete`: that removes the local file too,
/// and the server's content may only need a newer MUR.
pub(super) const UNREADABLE_HELP: &str = "    These server versions were not written locally. A newer \
     MUR may have written them: run `mur update`, then `mur sync`. If that does not help, fix \
     them on the device that uploaded them.";

#[derive(Debug, Default)]
pub(super) struct PullReport {
    /// Workflows written from the server.
    pub pulled: usize,
    /// Edited only here: left alone for the next push.
    pub kept: Vec<String>,
    /// Edited on both sides: the server's version is in place and the local
    /// one is saved at this path.
    pub conflicts: Vec<(String, PathBuf)>,
    /// Server content that does not parse: name and reason.
    pub rejected: Vec<(String, String)>,
    /// The rejected ones that an upload from here would replace. The push must
    /// skip these: the content may come from a newer MUR.
    pub rejected_own: Vec<String>,
    /// Could not be read, saved or written here: name and reason. The push
    /// must skip these, or it could replace a newer version on the server.
    pub failed: Vec<(String, String)>,
    /// Used by several people, with no way to tell which one is the user's
    /// own: left alone. The push must skip these too.
    pub ambiguous: Vec<String>,
}

impl PullReport {
    /// Names the push must not upload.
    pub fn not_applied(&self) -> impl Iterator<Item = String> + '_ {
        let failed = self.failed.iter().map(|(name, _)| name);
        failed
            .chain(&self.ambiguous)
            .chain(&self.rejected_own)
            .cloned()
    }

    /// `quiet` hides what needs no action now.
    pub fn print(&self, quiet: bool) {
        if !quiet && self.pulled > 0 {
            eprintln!("  ✓ Pulled {} workflow(s) from server.", self.pulled);
        }
        if !quiet && !self.kept.is_empty() {
            eprintln!(
                "  ✎ Kept {} workflow(s) edited here and not uploaded yet: {}",
                self.kept.len(),
                self.kept.join(", "),
            );
        }
        // Said even when quiet: the file in use changed.
        for (name, saved) in &self.conflicts {
            eprintln!(
                "  ⚠ Workflow {name} was edited both here and elsewhere. \
                 The server's version is now in use; yours is saved at {}",
                saved.display(),
            );
        }
        for (name, reason) in &self.failed {
            eprintln!("  ⚠ Workflow {name} was not synced: {reason}");
        }
        if !quiet && !self.ambiguous.is_empty() {
            eprintln!(
                "  ⚠ Not synced, because several people use the same name: {}. \
                 Run `mur auth login` again so MUR can tell which one is yours.",
                self.ambiguous.join(", "),
            );
        }
        // Report rather than write. Silence here would reproduce the old
        // failure in a new place: the workflow would simply be missing, with
        // no more explanation than before.
        if !self.rejected.is_empty() {
            eprintln!(
                "  ⚠ Skipped {} workflow(s) from the server that this MUR cannot read:",
                self.rejected.len(),
            );
            for (name, reason) in &self.rejected {
                eprintln!("      {name} ({reason})");
            }
            eprintln!("{UNREADABLE_HELP}");
        }
    }
}

pub(super) fn content_hash(content: &str) -> String {
    format!("{:x}", md5_simple(content))
}

pub(super) fn synced_path(workflows_dir: &Path, name: &str) -> PathBuf {
    workflows_dir.join(format!("{name}.synced"))
}

/// The name a pull stores the server's workflow `name` under here, or `None`
/// if it skips it. Prevents path traversal.
fn local_name(name: &str) -> Option<String> {
    let name = name.replace(['/', '\\', '~'], "_");
    (!name.contains("..") && !name.starts_with('-')).then_some(name)
}

/// Whether a pull can update the local workflow `name`. If not, `mur sync`
/// cannot settle a refused upload of it.
pub(super) fn can_be_pulled(name: &str) -> bool {
    local_name(name).as_deref() == Some(name)
}

/// Read the server's workflows and apply them. The list is read under the lock:
/// one read before it could be older than what another process just pulled.
pub(super) async fn pull_workflows(
    mur_dir: &Path,
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
    user_id: Option<&str>,
) -> Result<PullReport> {
    let workflows_dir = mur_dir.join("workflows");
    std::fs::create_dir_all(&workflows_dir)?;
    let _lock = WorkflowLock::acquire(&workflows_dir).await?;
    let data = crate::cmd::remote_workflows::fetch_all(client, server_url, token).await?;
    apply_pulled(mur_dir, &data, user_id)
}

/// Apply every entry of `GET /api/v1/workflows`.
///
/// The list also holds workflows that teammates shared, so a name can occur
/// twice while there is one local file for it. The entry of `user_id` wins;
/// otherwise the first one, which is the most recently updated. Without a
/// `user_id`, a name that several people use is skipped.
pub(super) fn apply_pulled(
    mur_dir: &Path,
    data: &[serde_json::Value],
    user_id: Option<&str>,
) -> Result<PullReport> {
    let workflows_dir = mur_dir.join("workflows");
    std::fs::create_dir_all(&workflows_dir)?;
    let mut report = PullReport::default();
    let is_own = |item: &&serde_json::Value| {
        user_id.is_some() && item.get("user_id").and_then(|v| v.as_str()) == user_id
    };
    let (own, shared): (Vec<_>, Vec<_>) = data.iter().partition(is_own);
    let mut seen = HashSet::new();
    let owners = |name: &str| {
        data.iter()
            .filter(|i| i.get("name").and_then(|v| v.as_str()) == Some(name))
            .map(|i| i.get("user_id").and_then(|v| v.as_str()))
            .collect::<HashSet<_>>()
            .len()
    };
    for item in own.into_iter().chain(shared) {
        let field = |key: &str| item.get(key).and_then(|v| v.as_str()).unwrap_or_default();
        let (name, content) = (field("name"), field("yaml_content"));
        if name.is_empty() || content.is_empty() {
            continue;
        }
        let ambiguous = user_id.is_none() && owners(name) > 1;
        let Some(name) = local_name(name) else {
            continue;
        };
        if !workflows_dir
            .join(format!("{name}.yaml"))
            .starts_with(&workflows_dir)
        {
            continue;
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        if ambiguous {
            report.ambiguous.push(name);
            continue;
        }
        // Parse before writing. The name and path checks above stop a
        // malicious filename; nothing stopped content that cannot load. An
        // unparseable workflow written here is rewritten on every sync and
        // warns forever from the store, naming a file the user cannot fix and
        // did not create (#803).
        if let Err(e) = serde_yaml_ng::from_str::<mur_common::workflow::Workflow>(content) {
            // Uploaded from here and edited since, so the edit is the fix.
            if edited_since_sent(&workflows_dir, &name, content) {
                report.kept.push(name);
                continue;
            }
            // The same if it was last synced here.
            if edited_since_synced(&workflows_dir, &name, content) {
                ensure_base(&workflows_dir, &name, content);
                report.kept.push(name);
                continue;
            }
            // A teammate's entry is a separate one on the server, so it does
            // not hold back the user's own workflow of the same name.
            if user_id.is_none() || is_own(&item) {
                report.rejected_own.push(name.clone());
            }
            report.rejected.push((name, e.to_string()));
            continue;
        }
        // One bad file must not stop the others, nor hide their conflicts.
        if let Err(e) = apply_one(mur_dir, &workflows_dir, &name, content, &mut report) {
            report.failed.push((name, format!("{e:#}")));
        }
    }
    Ok(report)
}

/// Whether the server still has the version this device last synced, while the
/// local file has changed. Uploading that file replaces nothing unseen.
fn edited_since_synced(workflows_dir: &Path, name: &str, server: &str) -> bool {
    let synced = std::fs::read_to_string(synced_path(workflows_dir, name));
    let local = std::fs::read_to_string(workflows_dir.join(format!("{name}.yaml")));
    matches!((synced, local), (Ok(synced), Ok(local))
        if synced.trim() == content_hash(server) && local != server)
}

/// The same for a version this device uploaded without getting the reply.
fn edited_since_sent(workflows_dir: &Path, name: &str, server: &str) -> bool {
    let local = std::fs::read_to_string(workflows_dir.join(format!("{name}.yaml")));
    local.is_ok_and(|local| local != server)
        && workflow_sent::adopt(workflows_dir, name, server).unwrap_or_else(|e| {
            tracing::warn!("Failed to record the upload of {name}: {e:#}");
            false
        })
}

fn apply_one(
    mur_dir: &Path,
    workflows_dir: &Path,
    name: &str,
    content: &str,
    report: &mut PullReport,
) -> Result<()> {
    let path = workflows_dir.join(format!("{name}.yaml"));
    let marker = synced_path(workflows_dir, name);
    let server_hash = content_hash(content);
    let synced = std::fs::read_to_string(&marker).unwrap_or_default();
    let synced = synced.trim();
    // Any other read error stops here: what cannot be read cannot be saved.
    let local = match std::fs::read_to_string(&path) {
        Ok(local) => Some(local),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };

    let touched = modified_after(&path, &marker);

    if local.as_deref() != Some(content) {
        let mut backup = None;
        if let Some(local) = &local {
            let local_hash = content_hash(local);
            if server_hash == synced {
                ensure_base(workflows_dir, name, content);
                report.kept.push(name.to_string());
                return Ok(());
            }
            if workflow_sent::adopt(workflows_dir, name, content)? {
                report.kept.push(name.to_string());
                return Ok(());
            }
            // `touched` catches an edit that put the last synced content back.
            if local_hash != synced || touched {
                backup = Some(save_conflict(mur_dir, name, local.as_bytes())?);
            }
        }
        // First, because the new file is not edited from any of them. If this
        // stops before the marker is written, they must not count. For the
        // same reason the file stays as it is if they cannot be removed.
        let replaced = workflow_sent::clear(workflows_dir, name)
            .and_then(|()| replace(mur_dir, name, &path, content, local.as_deref()));
        // A conflict says the server's version is in use, so it is reported
        // only once that is true. A failure still names the saved copy.
        let raced = match &backup {
            Some(saved) => replaced
                .with_context(|| format!("a copy of your version is at {}", saved.display()))?,
            None => replaced?,
        };
        for saved in backup.into_iter().chain(raced) {
            report.conflicts.push((name.to_string(), saved));
        }
        report.pulled += 1;
    }
    // Identical content is not rewritten: a new mtime makes the index look
    // stale and every sync would reindex (#2326).
    if synced != server_hash {
        mark_synced(workflows_dir, name, content)?;
    } else if touched {
        // An edit was undone. If it was uploaded, it can still arrive.
        mark_base(workflows_dir, name, content)?;
    } else {
        ensure_base(workflows_dir, name, content);
    }
    Ok(())
}

/// Whether the workflow was saved after its marker was written. A pull and a
/// push both write the marker last.
fn modified_after(path: &Path, marker: &Path) -> bool {
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    matches!((modified(path), modified(marker)), (Some(p), Some(m)) if p > m)
}

/// Put `content` at `path`, where `seen` was read earlier. An edit saved since
/// then is moved to the conflicts directory, and its path there returned.
fn replace(
    mur_dir: &Path,
    name: &str,
    path: &Path,
    content: &str,
    seen: Option<&str>,
) -> Result<Option<PathBuf>> {
    // Another `mur` process may have pulled the same content meanwhile.
    let is_new_edit =
        |found: &[u8]| Some(found) != seen.map(str::as_bytes) && found != content.as_bytes();

    let tmp = path.with_extension(format!("yaml.{}.tmp", std::process::id()));
    std::fs::write(&tmp, content).with_context(|| format!("write {}", tmp.display()))?;

    match swap_in(&tmp, path) {
        Swap::Created => Ok(None),
        // `tmp` now holds whatever was at `path` at the moment of the swap.
        Swap::Exchanged => {
            let saved = std::fs::read(&tmp)
                .map_err(anyhow::Error::from)
                .and_then(|found| {
                    is_new_edit(&found)
                        .then(|| save_conflict(mur_dir, name, &found))
                        .transpose()
                })
                // Not removed: it is the only copy of that edit.
                .with_context(|| format!("your edit is left at {}", tmp.display()))?;
            let _ = std::fs::remove_file(&tmp);
            Ok(saved)
        }
        // The filesystem cannot swap: look once more, then rename.
        Swap::Unsupported => {
            let save = |found: &[u8]| {
                is_new_edit(found)
                    .then(|| save_conflict(mur_dir, name, found))
                    .transpose()
            };
            let result = rename_over(&tmp, path, save);
            if result.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            result
        }
    }
}

/// Move `tmp` to `path`, passing what is there to `save` first. Returns where
/// that was saved, if it was; an error after saving names the copy.
fn rename_over(
    tmp: &Path,
    path: &Path,
    save: impl FnOnce(&[u8]) -> Result<Option<PathBuf>>,
) -> Result<Option<PathBuf>> {
    let saved = match std::fs::read(path) {
        Ok(found) => save(&found)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let renamed = std::fs::rename(tmp, path).with_context(|| format!("write {}", path.display()));
    match &saved {
        Some(copy) => renamed
            .with_context(|| format!("a copy of your latest edit is at {}", copy.display()))?,
        None => renamed?,
    }
    Ok(saved)
}

enum Swap {
    /// Nothing was at the target.
    Created,
    /// The two files changed places.
    Exchanged,
    Unsupported,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn swap_in(tmp: &Path, path: &Path) -> Swap {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    let rename = |flags| renameat_with(CWD, tmp, CWD, path, flags);
    // Twice: the file can appear between the two calls.
    for _ in 0..2 {
        match rename(RenameFlags::EXCHANGE) {
            Ok(()) => return Swap::Exchanged,
            Err(rustix::io::Errno::NOENT) => {}
            Err(_) => return Swap::Unsupported,
        }
        match rename(RenameFlags::NOREPLACE) {
            Ok(()) => return Swap::Created,
            Err(rustix::io::Errno::EXIST) => {}
            Err(_) => return Swap::Unsupported,
        }
    }
    Swap::Unsupported
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn swap_in(_tmp: &Path, _path: &Path) -> Swap {
    Swap::Unsupported
}

/// Named by content, so a later conflict never replaces an earlier copy.
fn save_conflict(mur_dir: &Path, name: &str, content: &[u8]) -> Result<PathBuf> {
    let hash = content_hash(&String::from_utf8_lossy(content));
    let dir = mur_dir.join(CONFLICTS_DIR);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(format!("{name}.{hash}.yaml"));
    crate::yaml_edit::write_atomic(&path, content)?;
    Ok(path)
}

#[cfg(test)]
#[path = "workflow_pull_tests.rs"]
mod tests;
