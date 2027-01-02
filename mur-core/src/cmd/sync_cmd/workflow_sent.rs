//! Uploads from this device whose outcome is not known.
//!
//! The server can store an upload and the reply still get lost. The markers
//! then name an older version, so the next edit would look like a conflict
//! with this device's own upload. `<name>.synced-sent` holds the SHA-256 of
//! each upload since the last sync, next to the `.synced` hash it belongs to:
//! like the base, it counts only while the two agree.

use super::workflow_base::{is_sha256, mark_base};
use super::workflow_pull::{content_hash, synced_path};
use anyhow::{Context, Result};
use mur_common::skill::hash::sha256_hex;
use std::path::{Path, PathBuf};

/// Every one can cost a request when an upload is refused.
const MAX_SENT: usize = 8;

/// Stands for the `.synced` hash of a workflow that was never synced.
const NEVER_SYNCED: &str = "-";

pub(super) fn sent_path(workflows_dir: &Path, name: &str) -> PathBuf {
    workflows_dir.join(format!("{name}.synced-sent"))
}

fn marker(workflows_dir: &Path, name: &str) -> String {
    let synced = std::fs::read_to_string(synced_path(workflows_dir, name)).unwrap_or_default();
    match synced.trim() {
        "" => NEVER_SYNCED.to_string(),
        hash => hash.to_string(),
    }
}

/// The uploads that may have been stored, and the marker they belong to.
#[derive(Debug, Clone)]
pub(super) struct Sent {
    marker: String,
    /// SHA-256 of each, oldest first.
    uploads: Vec<String>,
}

impl Sent {
    /// A push reads this before the workflow and saves with the marker found
    /// here. If an older MUR, which takes no lock, syncs in between, what the
    /// push saves carries the old marker and does not count for the new version.
    pub fn read(workflows_dir: &Path, name: &str) -> Self {
        let marker = marker(workflows_dir, name);
        let line = std::fs::read_to_string(sent_path(workflows_dir, name)).unwrap_or_default();
        let mut fields = line.split_whitespace();
        let uploads = if fields.next() == Some(marker.as_str()) {
            fields
                .filter(|sha| is_sha256(sha))
                .map(str::to_string)
                .collect()
        } else {
            Vec::new()
        };
        Self { marker, uploads }
    }

    /// With `content` added, which is about to be uploaded.
    pub fn with(&self, content: &str) -> Self {
        let sha = sha256_hex(content.as_bytes());
        let mut all = self.clone();
        all.uploads.retain(|s| *s != sha);
        all.uploads.push(sha);
        let excess = all.uploads.len().saturating_sub(MAX_SENT);
        all.uploads.drain(..excess);
        all
    }

    /// Bases to try after the server refused `content` on top of `base`,
    /// newest first.
    pub fn other_bases(&self, base: &str, content: &str) -> Vec<String> {
        let sha = sha256_hex(content.as_bytes());
        let other = |s: &&String| **s != base && **s != sha;
        self.uploads.iter().rev().filter(other).cloned().collect()
    }

    /// A push only logs a failure: without the record a lost reply can end in
    /// a conflict, which saves the local version.
    pub fn save_or_warn(&self, workflows_dir: &Path, name: &str) {
        if let Err(e) = self.save(workflows_dir, name) {
            tracing::warn!("Failed to record an upload: {e:#}");
        }
    }

    pub fn save(&self, workflows_dir: &Path, name: &str) -> Result<()> {
        if self.uploads.is_empty() {
            return clear(workflows_dir, name);
        }
        let path = sent_path(workflows_dir, name);
        let line = format!("{} {}\n", self.marker, self.uploads.join(" "));
        std::fs::write(&path, line).with_context(|| format!("write {}", path.display()))
    }
}

pub(super) fn clear(workflows_dir: &Path, name: &str) -> Result<()> {
    let path = sent_path(workflows_dir, name);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// If the server's `content` is an upload from here, record it as synced: the
/// local file was edited from it. The other uploads can still arrive, so they
/// stay on record.
///
/// The marker goes first. If this stops before the record is written, the base
/// is right and the old record does not count, which is at worst a conflict.
/// The other way round, nothing would show that `content` came from here.
pub(super) fn adopt(workflows_dir: &Path, name: &str, content: &str) -> Result<bool> {
    let mut sent = Sent::read(workflows_dir, name);
    let sha = sha256_hex(content.as_bytes());
    let Some(at) = sent.uploads.iter().position(|s| *s == sha) else {
        return Ok(false);
    };
    sent.uploads.remove(at);
    mark_base(workflows_dir, name, content)?;
    sent.marker = content_hash(content);
    sent.save_or_warn(workflows_dir, name);
    Ok(true)
}

#[cfg(test)]
#[path = "workflow_sent_tests.rs"]
mod tests;
