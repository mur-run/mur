//! What a cloud pull does to the workflows on this device.
//!
//! `<name>.synced` holds the hash of the content this device and the server
//! last agreed on. Comparing both sides with it tells an edit made here from
//! one made elsewhere, so a pull never discards an edit that was not uploaded.

use super::transport::md5_simple;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Holds the local versions a pull had to replace. Outside `workflows/`, so
/// they are neither loaded nor uploaded as workflows.
const CONFLICTS_DIR: &str = "workflow-conflicts";

#[derive(Debug, Default)]
pub(super) struct PullReport {
    /// Workflows written from the server.
    pub pulled: usize,
    /// Edited only here: left alone for the next push.
    pub kept: Vec<String>,
    /// Edited on both sides: the server's version is in place and the local
    /// one is saved at this path.
    pub conflicts: Vec<(String, PathBuf)>,
    /// Server content that does not parse, with the reason.
    pub rejected: Vec<String>,
}

pub(super) fn content_hash(content: &str) -> String {
    format!("{:x}", md5_simple(content))
}

pub(super) fn synced_path(workflows_dir: &Path, name: &str) -> PathBuf {
    workflows_dir.join(format!("{name}.synced"))
}

/// Apply the `data` array of `GET /api/v1/workflows`.
///
/// The list also holds workflows that teammates shared, so a name can occur
/// twice while there is one local file for it. The entry of `user_id` wins;
/// otherwise the first one, which is the most recently updated.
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
    let mut seen = std::collections::HashSet::new();
    for item in own.into_iter().chain(shared) {
        let field = |key: &str| item.get(key).and_then(|v| v.as_str()).unwrap_or_default();
        let (name, content) = (field("name"), field("yaml_content"));
        if name.is_empty() || content.is_empty() {
            continue;
        }
        // Sanitize name to prevent path traversal
        let name = name.replace(['/', '\\', '~'], "_");
        if name.contains("..") || name.starts_with('-') {
            continue;
        }
        if !workflows_dir
            .join(format!("{name}.yaml"))
            .starts_with(&workflows_dir)
        {
            continue;
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        // Parse before writing. The name and path checks above stop a
        // malicious filename; nothing stopped content that cannot load. An
        // unparseable workflow written here is rewritten on every sync and
        // warns forever from the store, naming a file the user cannot fix and
        // did not create (#803).
        if let Err(e) = serde_yaml_ng::from_str::<mur_common::workflow::Workflow>(content) {
            report.rejected.push(format!("{name} ({e})"));
            continue;
        }
        apply_one(mur_dir, &workflows_dir, name, content, &mut report)?;
    }
    Ok(report)
}

fn apply_one(
    mur_dir: &Path,
    workflows_dir: &Path,
    name: String,
    content: &str,
    report: &mut PullReport,
) -> Result<()> {
    let path = workflows_dir.join(format!("{name}.yaml"));
    let marker = synced_path(workflows_dir, &name);
    let server_hash = content_hash(content);
    let synced = std::fs::read_to_string(&marker).unwrap_or_default();
    let synced = synced.trim();
    // Any other read error stops here: what cannot be read cannot be saved.
    let local = match std::fs::read_to_string(&path) {
        Ok(local) => Some(local),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };

    if local.as_deref() != Some(content) {
        if let Some(local) = &local {
            let local_hash = content_hash(local);
            if local_hash != synced {
                if server_hash == synced {
                    report.kept.push(name);
                    return Ok(());
                }
                let saved = save_conflict(mur_dir, &name, &local_hash, local)?;
                report.conflicts.push((name, saved));
            }
        }
        crate::yaml_edit::write_atomic(&path, content.as_bytes())?;
        report.pulled += 1;
    }
    // Identical content is not rewritten: a new mtime makes the index look
    // stale and every sync would reindex (#2326).
    if synced != server_hash {
        std::fs::write(&marker, &server_hash)
            .with_context(|| format!("write {}", marker.display()))?;
    }
    Ok(())
}

/// Named by content, so a later conflict never replaces an earlier copy.
fn save_conflict(mur_dir: &Path, name: &str, hash: &str, content: &str) -> Result<PathBuf> {
    let dir = mur_dir.join(CONFLICTS_DIR);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(format!("{name}.{hash}.yaml"));
    crate::yaml_edit::write_atomic(&path, content.as_bytes())?;
    Ok(path)
}

#[cfg(test)]
#[path = "workflow_pull_tests.rs"]
mod tests;
