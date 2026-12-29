//! `mur agent doctor <name> --fix`: undo what a profile from another device
//! left behind, using only records this device already trusts.

use super::Check;
use crate::cmd::fleet_sync::device_local::is_absolute_on_any_os;
use anyhow::{Context, Result, bail};
use mur_common::agent::{AgentProfile, IdentityConfig};
use mur_common::{entitlements_pin, identity_pin};
use std::path::Path;

/// This device's record of who the agent is.
struct OwnIdentity {
    /// The agent id its key was issued for; unknown without a rotation record.
    id: Option<String>,
    pubkey: String,
    key_version: u32,
}

/// From the identity pin, else the agent's own files, which is also what the
/// runtime pins on first start. `None` when neither exists.
fn own_identity(mur_home: &Path, name: &str) -> Result<Option<OwnIdentity>> {
    if let Some(pin) = identity_pin::load_pin(mur_home, name)? {
        if pin.fail_closed {
            bail!(
                "no key of '{name}' is trusted; reset it with `mur agent rekey {name} --emergency`"
            );
        }
        return Ok(Some(OwnIdentity {
            id: pin.chain.last().map(|r| r.uuid.clone()),
            pubkey: pin.pubkey,
            key_version: pin.key_version,
        }));
    }
    let home = mur_home.join("agents").join(name);
    let read = |file: &str| -> Result<Option<String>> {
        let path = home.join(file);
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    };
    let Some(pubkey) = read(identity_pin::PUBKEY_FILE)? else {
        return Ok(None);
    };
    let pubkey = pubkey.trim().to_string();
    let chain = identity_pin::parse_chain(&read(identity_pin::CHAIN_FILE)?.unwrap_or_default())
        .with_context(|| format!("{} cannot be parsed", identity_pin::CHAIN_FILE))?;
    let head = chain.last();
    if head.is_some_and(|r| r.new_pubkey != pubkey) {
        bail!(
            "{} does not lead to {}",
            identity_pin::CHAIN_FILE,
            identity_pin::PUBKEY_FILE
        );
    }
    Ok(Some(OwnIdentity {
        id: head.map(|r| r.uuid.clone()),
        key_version: head.map_or(0, |r| r.new_key_version),
        pubkey,
    }))
}

/// Restore the agent's id, key and pinned entitlements in `profile`. Returns
/// one line per change.
fn restore(mur_home: &Path, name: &str, profile: &mut AgentProfile) -> Result<Vec<String>> {
    let mut changes = Vec::new();
    if let Some(own) = own_identity(mur_home, name)? {
        if let Some(id) = own.id.filter(|id| !id.is_empty() && *id != profile.id) {
            changes.push(format!("id: {} -> {id}", profile.id));
            profile.id = id;
        }
        let now = &profile.identity;
        if now.pubkey != own.pubkey || now.key_version != own.key_version {
            changes.push(format!(
                "identity: key_version {} -> {}, public key of this device",
                now.key_version, own.key_version
            ));
            // The rotation fields describe the other device's key: drop them.
            profile.identity = IdentityConfig {
                pubkey: own.pubkey,
                key_version: own.key_version,
                owner: now.owner.clone(),
                ..Default::default()
            };
        }
    }
    if let Some(pinned) = entitlements_pin::load_pin(mur_home, name)? {
        let changed = entitlements_pin::changed_entitlements(&pinned, &profile.entitlements);
        if !changed.is_empty() {
            changes.push(format!(
                "entitlements: {} back to what was last approved here",
                changed.join(", ")
            ));
            profile.entitlements = pinned;
        }
    }
    Ok(changes)
}

/// Remove filesystem grants for absolute paths that do not exist. Others, such
/// as `{{agent_home}}` templates, cannot be judged from here.
fn remove_dead_grants(profile: &mut AgentProfile) -> Vec<String> {
    let fs = &mut profile.entitlements.filesystem;
    let mut changes = Vec::new();
    for (kind, list) in [("read", &mut fs.read), ("write", &mut fs.write)] {
        list.retain(|raw| {
            let path = mur_agent_runtime::sandbox::policy::expand_entitlement_path(raw);
            // Only "not there" counts: a denied stat says nothing.
            let dead = is_absolute_on_any_os(&path.to_string_lossy())
                && std::fs::metadata(&path)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            if dead {
                changes.push(format!("removed {kind} grant, no such path: {raw}"));
            }
            !dead
        });
    }
    changes
}

/// A failed row when the profile does not match this device's records.
pub(super) fn check(mur_home: &Path, name: &str, profile: &AgentProfile) -> Option<Check> {
    let detail = match restore(mur_home, name, &mut profile.clone()) {
        Ok(changes) if changes.is_empty() => return None,
        Ok(changes) => format!(
            "profile.yaml does not match this device's records: {}. Restore with \
             `mur agent doctor {name} --fix`; if you changed the entitlements yourself, \
             approve them with `mur agent perm reseal {name}` first",
            changes.join("; ")
        ),
        Err(e) => format!("this device's records cannot be read: {e:#}"),
    };
    Some(Check::new("device_records", false, detail))
}

/// Repair `<mur_home>/agents/<name>/profile.yaml` and return what was done.
pub(super) fn fix(mur_home: &Path, name: &str) -> Result<Vec<String>> {
    let _lock = entitlements_pin::lock_profile(mur_home, name, || {
        eprintln!("waiting for another command changing '{name}' to finish…");
    })?;
    let (path, mut profile) = crate::cmd::agent::load_profile_at(mur_home, name)?;
    let mut lines = restore(mur_home, name, &mut profile)?;
    lines.extend(remove_dead_grants(&mut profile));
    if lines.is_empty() {
        return Ok(vec!["nothing to fix".into()]);
    }

    let now = chrono::Utc::now();
    let backup = path.with_file_name(format!(
        "profile.yaml.bak-{}",
        now.format("%Y%m%dT%H%M%S%3fZ")
    ));
    std::fs::copy(&path, &backup).with_context(|| format!("write {}", backup.display()))?;
    profile.updated_at = now.to_rfc3339();
    let yaml = serde_yaml_ng::to_string(&profile).context("serialize profile.yaml")?;
    crate::cmd::agent::write_atomic(&path, yaml.as_bytes())?;
    // These are the pinned entitlements minus dead paths, so moving the pin
    // approves nothing new. An agent without a pin gets one at its next start.
    if entitlements_pin::load_pin(mur_home, name)?.is_some() {
        entitlements_pin::write_pin(mur_home, name, &profile.entitlements)?;
    }
    lines.push(format!("backup: {}", backup.display()));
    lines.push(format!(
        "if '{name}' is running, apply this with `mur agent restart {name}`"
    ));
    Ok(lines)
}

#[cfg(test)]
mod tests;
