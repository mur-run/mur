//! Which server version a workflow on this device is based on.
//!
//! `<name>.synced` tells this device whether a file changed, but its hash is
//! one only this program computes. The server needs a SHA-256 to refuse an
//! upload that would replace a version this device has not seen, so
//! `<name>.synced-base` holds one next to the `.synced` hash it belongs to. It
//! counts only while the two agree: an older MUR rewrites `.synced` alone.

use super::workflow_pull::{can_be_pulled, content_hash, synced_path};
use anyhow::{Context, Result};
use mur_common::skill::hash::sha256_hex;
use std::path::{Path, PathBuf};

/// Hex digits in a SHA-256. The server answers 400 to any other length.
const SHA256_HEX_LEN: usize = 64;

pub(super) fn base_path(workflows_dir: &Path, name: &str) -> PathBuf {
    workflows_dir.join(format!("{name}.synced-base"))
}

/// The SHA-256 of the content last synced, or `""` if it is not known. The
/// server accepts `""` only where the upload replaces no other content.
pub(super) fn base_sha256(workflows_dir: &Path, name: &str) -> String {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    let base = read(base_path(workflows_dir, name));
    let synced = read(synced_path(workflows_dir, name));
    match base.split_whitespace().collect::<Vec<_>>()[..] {
        [marker, sha] if marker == synced.trim() && is_sha256(sha) => sha.to_string(),
        _ => String::new(),
    }
}

pub(super) fn is_sha256(s: &str) -> bool {
    s.len() == SHA256_HEX_LEN && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Record that this device and the server now agree on `content`. The server
/// refuses an earlier upload that arrives after this, unless the version that
/// one was based on is stored again.
///
/// The recorded uploads go first. Left behind, they would count again once
/// `.synced` returns to the hash they belong to; so if they cannot be removed,
/// the markers stay as they are.
pub(super) fn mark_synced(workflows_dir: &Path, name: &str, content: &str) -> Result<()> {
    super::workflow_sent::clear(workflows_dir, name)?;
    mark_base(workflows_dir, name, content)
}

/// Record that the local file is based on `content`. `.synced` is written
/// last: a pull compares its time with that of the workflow.
pub(super) fn mark_base(workflows_dir: &Path, name: &str, content: &str) -> Result<()> {
    write_base(workflows_dir, name, content);
    let marker = synced_path(workflows_dir, name);
    std::fs::write(&marker, content_hash(content))
        .with_context(|| format!("write {}", marker.display()))
}

/// Add the base where `.synced` already matches `content`, the server's
/// version. An older MUR, which wrote no base, leaves it like that.
pub(super) fn ensure_base(workflows_dir: &Path, name: &str, content: &str) {
    if base_sha256(workflows_dir, name) != sha256_hex(content.as_bytes()) {
        write_base(workflows_dir, name, content);
    }
}

/// Only logs a failure: without a base the server refuses an upload it should
/// have taken, and the next pull writes the base again. Nothing is lost.
fn write_base(workflows_dir: &Path, name: &str, content: &str) {
    let path = base_path(workflows_dir, name);
    let line = format!(
        "{} {}\n",
        content_hash(content),
        sha256_hex(content.as_bytes())
    );
    if let Err(e) = std::fs::write(&path, line) {
        tracing::warn!("Failed to write {}: {e}", path.display());
    }
}

/// The workflows that were due for upload and did not get there.
#[derive(Debug, Default)]
pub(super) struct NotPushed {
    /// Kept back after the pull; see `HeldBack`.
    pub held: Vec<String>,
    /// Refused, because the server stores other content than the base sent.
    /// That is a version this device has not seen, or the base is not known.
    pub refused: Vec<String>,
}

impl NotPushed {
    pub fn refused_notice(&self) -> Option<String> {
        if self.refused.is_empty() {
            return None;
        }
        let mut notice = format!(
            "  ⚠ Did not upload {} workflow(s), because the server may have a version this \
             device has not seen: {}. Your local version is unchanged.",
            self.refused.len(),
            self.refused.join(", "),
        );
        let (settled, stuck): (Vec<&str>, Vec<&str>) = self
            .refused
            .iter()
            .map(String::as_str)
            .partition(|name| can_be_pulled(name));
        if !settled.is_empty() {
            notice.push_str(" Run `mur sync`.");
        }
        if !stuck.is_empty() {
            notice.push_str(&format!(
                "\n    `mur sync` cannot update a workflow whose name contains `..`, `~` or \
                 `\\`, or starts with `-`: {}. To upload yours, rename its file and change \
                 `name:` in it to match.",
                stuck.join(", "),
            ));
        }
        Some(notice)
    }
}

#[cfg(test)]
#[path = "workflow_base_tests.rs"]
mod tests;
