//! Uploads from this device whose outcome is not known.
//!
//! The server can store an upload and the reply still get lost. The markers
//! then name an older version, so the next edit would look like a conflict
//! with this device's own upload. `<name>.synced-sent` holds the SHA-256 of
//! each upload since the last sync, next to the `.synced` hash it belongs to:
//! like the base, it counts only while the two agree.

use super::workflow_base::{is_sha256, mark_base};
use super::workflow_pull::synced_path;
use anyhow::Result;
use mur_common::skill::hash::sha256_hex;
use std::path::{Path, PathBuf};

/// Every one can cost a request when an upload is refused.
const MAX_SENT: usize = 8;

/// Stands for the `.synced` hash of a workflow that was never synced.
const NEVER_SYNCED: &str = "-";

fn sent_path(workflows_dir: &Path, name: &str) -> PathBuf {
    workflows_dir.join(format!("{name}.synced-sent"))
}

fn marker(workflows_dir: &Path, name: &str) -> String {
    let synced = std::fs::read_to_string(synced_path(workflows_dir, name)).unwrap_or_default();
    match synced.trim() {
        "" => NEVER_SYNCED.to_string(),
        hash => hash.to_string(),
    }
}

/// The uploads that may have been stored, oldest first.
pub(super) fn sent(workflows_dir: &Path, name: &str) -> Vec<String> {
    let line = std::fs::read_to_string(sent_path(workflows_dir, name)).unwrap_or_default();
    let mut fields = line.split_whitespace();
    if fields.next() != Some(marker(workflows_dir, name).as_str()) {
        return Vec::new();
    }
    fields
        .filter(|sha| is_sha256(sha))
        .map(str::to_string)
        .collect()
}

/// Note that `content` is about to be uploaded. Done before the request, so
/// that it also holds if this process is stopped while it waits.
pub(super) fn record(workflows_dir: &Path, name: &str, content: &str) {
    let sha = sha256_hex(content.as_bytes());
    let mut all = sent(workflows_dir, name);
    all.retain(|s| *s != sha);
    all.push(sha);
    let excess = all.len().saturating_sub(MAX_SENT);
    set(workflows_dir, name, &all[excess..]);
}

/// Only logs a failure: without the record a lost reply can end in a conflict,
/// which saves the local version.
pub(super) fn set(workflows_dir: &Path, name: &str, all: &[String]) {
    let path = sent_path(workflows_dir, name);
    let result = if all.is_empty() {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    } else {
        let line = format!("{} {}\n", marker(workflows_dir, name), all.join(" "));
        std::fs::write(&path, line)
    };
    if let Err(e) = result {
        tracing::warn!("Failed to update {}: {e}", path.display());
    }
}

/// If the server's `content` is an upload from here, record it as synced: the
/// local file was edited from it. The other uploads can still arrive, so they
/// stay on record.
pub(super) fn adopt(workflows_dir: &Path, name: &str, content: &str) -> Result<bool> {
    let mut all = sent(workflows_dir, name);
    let sha = sha256_hex(content.as_bytes());
    let Some(at) = all.iter().position(|s| *s == sha) else {
        return Ok(false);
    };
    all.remove(at);
    mark_base(workflows_dir, name, content)?;
    set(workflows_dir, name, &all);
    Ok(true)
}

#[cfg(test)]
#[path = "workflow_sent_tests.rs"]
mod tests;
