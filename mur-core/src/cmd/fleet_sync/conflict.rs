//! What a pull does to this device's own edits and to the manifest.

use super::{FleetManifest, device_local, hash, model_url, profile_for_upload, profile_slug};
use super::{read_if_exists, write_atomic};
use crate::cmd::sync_cmd::reinstalls_skill;
use anyhow::{Context, Result};
use mur_common::model::ModelRegistry;
use mur_common::sync_types::{FleetEntity, FleetEntityType, SkillFleetPayload};
use std::path::{Path, PathBuf};

/// Holds the versions of this device that `--force-remote` replaced.
const CONFLICTS_DIR: &str = "sync-conflicts";

const TWO_VERSIONS: &str = "this device and the server each have their own version";

const HOW_TO_SETTLE: &str = "    Both are kept until you choose. For all of them at once, \
    `mur sync fleet --force-local` keeps yours and `mur sync fleet --force-remote` takes the \
    server's, after saving a copy of yours.";

/// Which version to use when this device and the server each have their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prefer {
    /// Keep both and tell the user how to choose.
    Neither,
    /// This device's. The push that follows uploads it.
    Local,
    /// The server's, after a copy of this device's is saved.
    Server,
}

/// Entities a pull did not apply, as `(logical_id, reason)`.
type Skipped = Vec<(String, String)>;

/// Tell the user which of the `pulled` entities were not applied, and why.
pub(super) fn print_skipped(
    etype: FleetEntityType,
    pulled: &[FleetEntity],
    skipped: &[(String, String)],
    prefer: Prefer,
) {
    let is_clash = |reason: &str| reason == TWO_VERSIONS;
    for (id, reason) in skipped {
        let entity = pulled.iter().find(|e| e.logical_id == *id);
        let label = label(etype, id, entity.and_then(|e| e.payload.as_deref()));
        if prefer == Prefer::Local && is_clash(reason) {
            eprintln!("  {label}: keeping this device's version");
        } else {
            eprintln!("  ⚠ {label}: not downloaded, yours is unchanged: {reason}");
        }
    }
    if prefer == Prefer::Neither && skipped.iter().any(|(_, reason)| is_clash(reason)) {
        eprintln!("{HOW_TO_SETTLE}");
    }
}

/// How to name an entity to the user, who does not know the id of an agent.
pub(super) fn label(etype: FleetEntityType, id: &str, payload: Option<&str>) -> String {
    match etype {
        FleetEntityType::AgentProfile => {
            format!("agent {}", payload.map_or(id.to_string(), profile_slug))
        }
        FleetEntityType::ModelBinding => format!("model {id}"),
        FleetEntityType::Skill => format!("skill {id}"),
    }
}

/// What this device has of an entity.
struct Local {
    text: String,
    /// Every hash that a build may have recorded for `text`.
    hashes: Vec<String>,
}

impl Local {
    /// `None` when there is nothing here that `pulled` would replace.
    fn of(mur_dir: &Path, etype: FleetEntityType, pulled: &FleetEntity) -> Result<Option<Self>> {
        let (text, hashes) = match etype {
            FleetEntityType::AgentProfile => {
                // By name, which decides the path. Ids differ between devices.
                let Some(name) = pulled.payload.as_deref().map(profile_slug) else {
                    return Ok(None);
                };
                let path = mur_dir.join("agents").join(name).join("profile.yaml");
                // Applying it reports one that cannot be read or checked, and
                // leaves it alone.
                let Ok(Some(text)) = read_if_exists(&path) else {
                    return Ok(None);
                };
                let Ok((shared, _)) = profile_for_upload(text.clone()) else {
                    return Ok(None);
                };
                let hashes = vec![device_local::shared_hash(&shared)?, hash(&shared)];
                (text, hashes)
            }
            FleetEntityType::ModelBinding => {
                let reg = ModelRegistry::load_from(&mur_dir.join("models.yaml"))?;
                let Some(entry) = reg.models.get(&pulled.logical_id) else {
                    return Ok(None);
                };
                let text = serde_yaml_ng::to_string(entry)?;
                let mut shared = entry.clone();
                shared.base_url = shared
                    .base_url
                    .map(|url| model_url::shareable(&url).unwrap_or(url));
                let hashes = vec![hash(&serde_yaml_ng::to_string(&shared)?), hash(&text)];
                (text, hashes)
            }
            FleetEntityType::Skill => {
                let dir = mur_dir.join("skills").join(&pulled.logical_id);
                let Some(text) = read_if_exists(&dir.join("skill.yaml"))? else {
                    return Ok(None);
                };
                let hashes = vec![hash(&text)];
                (text, hashes)
            }
        };
        Ok(Some(Self { text, hashes }))
    }

    fn has(&self, hash: &str) -> bool {
        self.hashes.iter().any(|own| own == hash)
    }
}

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

/// Split pulled entities into the ones to apply and the ones to leave out,
/// because this device has an edit of its own that was not uploaded.
///
/// With [`Prefer::Server`] those are applied too, after a copy of the edit is saved.
pub(super) fn resolve(
    mur_dir: &Path,
    etype: FleetEntityType,
    pulled: &[FleetEntity],
    manifest: &FleetManifest,
    prefer: Prefer,
) -> Result<(Vec<FleetEntity>, Skipped)> {
    let is_skill = etype == FleetEntityType::Skill;
    let mut apply = Vec::new();
    let mut skipped = Vec::new();
    for e in pulled {
        let Some(local) = Local::of(mur_dir, etype, e)? else {
            apply.push(e.clone());
            continue;
        };
        // What both sides last agreed on. Empty after `forget_refused`.
        let base = manifest.get(&e.logical_id).map(|m| m.content_hash.as_str());
        let base = base.filter(|hash| !hash.is_empty());
        if local.has(&e.content_hash) || base == Some(e.content_hash.as_str()) {
            // Nothing new there, except maybe events of a skill.
            if is_skill {
                apply.push(with_manifest_of(e, &local)?);
            }
        } else if base.is_some_and(|base| local.has(base))
            || (is_skill && reinstalls_skill(mur_dir, &e.logical_id))
        {
            apply.push(e.clone());
        } else if prefer == Prefer::Server {
            let label = label(etype, &e.logical_id, e.payload.as_deref());
            let saved = save_copy(mur_dir, &label, &local.text)?;
            eprintln!(
                "  {label}: taking the server's version, yours is saved at {}",
                saved.display()
            );
            apply.push(e.clone());
        } else {
            skipped.push((e.logical_id.clone(), TWO_VERSIONS.to_string()));
        }
    }
    Ok((apply, skipped))
}

/// Named by content, so a later copy never replaces an earlier one.
fn save_copy(mur_dir: &Path, label: &str, text: &str) -> Result<PathBuf> {
    let dir = mur_dir.join(CONFLICTS_DIR);
    // Private, because a profile can hold a secret.
    mur_common::hitl::approval_token::create_private_dir(&dir)
        .with_context(|| format!("create {}", dir.display()))?;
    // A model key such as `qwen3:14b` is not a file name on every system.
    let name = label.replace(|c: char| !c.is_alphanumeric() && !"-_.".contains(c), "-");
    let path = dir.join(format!("{name}.{}.yaml", &hash(text)[..12]));
    write_atomic(&path, text.as_bytes())?;
    Ok(path)
}

/// `pulled` with this device's skill.yaml, so that applying it only merges events.
fn with_manifest_of(pulled: &FleetEntity, local: &Local) -> Result<FleetEntity> {
    let mut entity = pulled.clone();
    if let Some(payload) = &pulled.payload {
        let theirs: SkillFleetPayload =
            serde_json::from_str(payload).context("parse skill fleet payload")?;
        entity.payload = Some(serde_json::to_string(&SkillFleetPayload {
            manifest_yaml: local.text.clone(),
            content_sha256: hash(&local.text),
            ..theirs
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

#[cfg(test)]
mod tests {
    use super::super::FleetManifestEntry;
    use super::*;

    /// Whether a pull applies and whether it skips the server's `theirs`, on a
    /// device that has `ours` and was last in step with the server at `base`.
    fn pull(etype: FleetEntityType, id: &str, base: &str, ours: &str, theirs: &str) -> [bool; 2] {
        let mur = tempfile::tempdir().unwrap();
        let is_skill = etype == FleetEntityType::Skill;
        let text = |note: &str| format!("id: {id}\nname: {id}\nnote: {note}\n");
        let hash_of = |note: &str| match is_skill {
            true => hash(&text(note)),
            false => device_local::shared_hash(&text(note)).unwrap(),
        };
        let (dir, file) = match is_skill {
            true => ("skills", "skill.yaml"),
            false => ("agents", "profile.yaml"),
        };
        let dir = mur.path().join(dir).join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), text(ours)).unwrap();
        let payload = match is_skill {
            true => serde_json::to_string(&SkillFleetPayload {
                manifest_yaml: text(theirs),
                events_jsonl: String::new(),
                content_sha256: hash_of(theirs),
                stats_json: String::new(),
            })
            .unwrap(),
            false => text(theirs),
        };
        let pulled = FleetEntity {
            logical_id: id.into(),
            content_hash: hash_of(theirs),
            version: 2,
            deleted: false,
            payload: Some(payload),
        };
        let mut manifest = FleetManifest::new();
        if !base.is_empty() {
            let content_hash = hash_of(base);
            let entry = FleetManifestEntry {
                content_hash,
                version: 1,
                ..Default::default()
            };
            manifest.insert(id.into(), entry);
        }
        let (apply, skipped) =
            resolve(mur.path(), etype, &[pulled], &manifest, Prefer::Neither).unwrap();
        [!apply.is_empty(), !skipped.is_empty()]
    }

    #[test]
    fn every_way_two_versions_can_differ() {
        const TAKE_THEIRS: [bool; 2] = [true, false];
        const KEEP_OURS: [bool; 2] = [false, false];
        const CONFLICT: [bool; 2] = [false, true];
        for (base, ours, theirs, expected) in [
            ("1", "1", "2", TAKE_THEIRS),
            ("1", "2", "1", KEEP_OURS),
            ("1", "2", "2", KEEP_OURS),
            ("1", "2", "3", CONFLICT),
            ("", "1", "1", KEEP_OURS),
            ("", "1", "2", CONFLICT),
        ] {
            let got = pull(FleetEntityType::AgentProfile, "x", base, ours, theirs);
            assert_eq!(got, expected, "base {base:?}, ours {ours}, theirs {theirs}");
        }
    }

    /// `mur sync` replaces those anyway, and they differ between two versions of
    /// MUR. Asking the user about each of them would hide the real conflicts.
    #[test]
    fn a_skill_that_mur_reinstalls_is_never_a_conflict() {
        let conflicts = |id| pull(FleetEntityType::Skill, id, "", "1", "2")[1];
        assert!(!conflicts("mur-context"));
        assert!(conflicts("my-own-skill"));
        // Shipped too, but the one on this device is the user's own.
        assert!(conflicts("mur-tdd"));
    }
}
