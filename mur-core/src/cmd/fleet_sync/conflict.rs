//! What a pull does to this device's own edits and to the manifest.

use super::FleetManifest;
use anyhow::{Context, Result};
use mur_common::sync_types::{FleetChange, FleetEntity, FleetEntityType, SkillFleetPayload};

const EDITED_ON_BOTH: &str = "edited both here and on another device; the next pull takes the \
                              server's version, a push with --force-local keeps this one";

/// Entities a pull did not apply, as `(logical_id, reason)`.
type Skipped = Vec<(String, String)>;

/// Drop the entities this device already synced in this version. Applying one
/// again would only undo what was edited here since. A skill stays: its events
/// can be new while its hash, which is of skill.yaml, is not.
pub(super) fn drop_known(
    etype: FleetEntityType,
    pulled: &mut Vec<FleetEntity>,
    manifest: &FleetManifest,
) {
    if etype == FleetEntityType::Skill {
        return;
    }
    pulled.retain(|e| {
        manifest
            .get(&e.logical_id)
            .is_none_or(|m| m.held || e.deleted || m.content_hash != e.content_hash)
    });
}

/// Forget the uploads that an older build recorded although the server refused
/// them. It took the `version: 0` of a conflict for the new version, and no
/// stored entity has that one. Without this they would never be uploaded.
pub(super) fn forget_refused(manifest: &mut FleetManifest) {
    for entry in manifest.values_mut().filter(|m| m.version == 0) {
        entry.content_hash.clear();
        entry.events_tail = 0;
    }
}

/// Split what a pull returned after a push conflict into the entities to apply
/// and the ones to skip.
///
/// `local` is what the push wanted to send. The user asked to upload those
/// edits, so the pull that resolves the conflict must not overwrite them.
pub(super) fn split_for_push(
    etype: FleetEntityType,
    pulled: &[FleetEntity],
    local: &[FleetChange],
    manifest: &FleetManifest,
) -> Result<(Vec<FleetEntity>, Skipped)> {
    let mut apply = Vec::new();
    let mut skipped = Vec::new();
    for e in pulled {
        let synced = manifest.get(&e.logical_id).map(|m| m.content_hash.as_str());
        let edit = local.iter().find(|c| {
            c.logical_id == e.logical_id
                && c.content_hash != e.content_hash
                && Some(c.content_hash.as_str()) != synced
        });
        let Some(edit) = edit else {
            apply.push(e.clone());
            continue;
        };
        if synced != Some(e.content_hash.as_str()) {
            skipped.push((e.logical_id.clone(), EDITED_ON_BOTH.to_string()));
        } else if etype == FleetEntityType::Skill {
            // Only this device changed skill.yaml, but the events may be new.
            apply.push(with_manifest_of(e, edit)?);
        }
    }
    Ok((apply, skipped))
}

/// `pulled` with the skill.yaml of `edit`, so that applying it only merges events.
fn with_manifest_of(pulled: &FleetEntity, edit: &FleetChange) -> Result<FleetEntity> {
    let parse = |payload: &Option<String>| -> Result<SkillFleetPayload> {
        serde_json::from_str(payload.as_deref().unwrap_or_default())
            .context("parse skill fleet payload")
    };
    let mut entity = pulled.clone();
    if pulled.payload.is_some() {
        let ours = parse(&edit.payload)?;
        entity.payload = Some(serde_json::to_string(&SkillFleetPayload {
            manifest_yaml: ours.manifest_yaml,
            content_sha256: edit.content_hash.clone(),
            ..parse(&pulled.payload)?
        })?);
    }
    Ok(entity)
}

/// Record what the server holds for each entity a pull applied, so the next
/// push does not send it back as a change of this device.
pub(super) fn record_pulled(
    manifest: &mut FleetManifest,
    pulled: &[FleetEntity],
    skipped: &[(String, String)],
) {
    for e in pulled {
        if e.deleted || e.payload.is_none() || skipped.iter().any(|(id, _)| *id == e.logical_id) {
            continue;
        }
        let entry = manifest.entry(e.logical_id.clone()).or_default();
        entry.version = e.version;
        if entry.content_hash != e.content_hash {
            entry.content_hash = e.content_hash.clone();
            // A new skill.yaml is uploaded with its whole event log.
            entry.events_tail = 0;
        }
    }
}
