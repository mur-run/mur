//! What a pull does to this device's own edits and to the manifest.

use super::{ApplyReport, FleetManifest, device_local, hash, model_url};
use super::{profile_for_upload, profile_slug};
use crate::cmd::sync_cmd::reinstalls_skill;
use crate::store::user_files;
use anyhow::Result;
use mur_common::model::ModelEntry;
use mur_common::sync_types::{FleetEntity, FleetEntityType};
use std::path::{Path, PathBuf};

/// Holds the versions of this device that `--force-remote` replaced.
const CONFLICTS_DIR: &str = "sync-conflicts";

const TWO_VERSIONS: &str = "this device and the server each have their own version";

const LOGIN_LOST: &str = "the server's version would remove a login that only this device has";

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

/// Why a pull left the server's version of an entity where it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Hold {
    /// Both sides have their own, and the user can choose one. Older builds did not
    /// record why, and a pull finds out again before anything is uploaded.
    #[default]
    Choice,
    /// It could not be applied, for example because it needs a newer MUR.
    Failed,
    /// An agent has one name here and another one on the server. Only the names can
    /// settle that, no version is the better one.
    Renamed,
}

/// An entity that a pull left as it was on this device.
#[derive(Debug)]
pub struct Skipped {
    pub id: String,
    pub hold: Hold,
    pub reason: String,
}

/// Tell the user which of the `pulled` entities replaced an edit, and which were
/// not applied and why.
pub(super) fn print_report(
    etype: FleetEntityType,
    pulled: &[FleetEntity],
    report: &ApplyReport,
    prefer: Prefer,
) {
    let label = |id: &str| {
        let entity = pulled.iter().find(|e| e.logical_id == id);
        label(etype, id, entity.and_then(|e| e.payload.as_deref()))
    };
    for (id, copy) in &report.saved {
        eprintln!(
            "  {}: took the server's version, yours is saved at {}",
            label(id),
            copy.display()
        );
    }
    for Skipped { id, hold, reason } in &report.skipped {
        let label = label(id);
        if prefer == Prefer::Local && *hold == Hold::Choice {
            eprintln!("  {label}: keeping this device's version");
        } else {
            eprintln!("  ⚠ {label}: not downloaded, yours is unchanged: {reason}");
        }
    }
    let mut holds = report.skipped.iter().map(|s| s.hold);
    if prefer == Prefer::Neither && holds.any(|hold| hold == Hold::Choice) {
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

/// What this device has of an entity, read while nobody else can change it.
pub(super) struct Local {
    /// All of it, to save a copy.
    text: String,
    /// Every hash that a build may have recorded for it.
    hashes: Vec<String>,
}

impl Local {
    pub(super) fn profile(text: &str) -> Result<Self> {
        let (shared, _) = profile_for_upload(text.to_string())?;
        Ok(Self {
            text: text.to_string(),
            hashes: vec![device_local::shared_hash(&shared)?, hash(&shared)],
        })
    }

    pub(super) fn model(entry: &ModelEntry) -> Result<Self> {
        let text = serde_yaml_ng::to_string(entry)?;
        let mut shared = entry.clone();
        shared.base_url = shared
            .base_url
            .map(|url| model_url::shareable(&url).unwrap_or(url));
        let hashes = vec![hash(&serde_yaml_ng::to_string(&shared)?), hash(&text)];
        Ok(Self { text, hashes })
    }

    pub(super) fn skill(text: &str) -> Self {
        Self {
            text: text.to_string(),
            hashes: vec![hash(text)],
        }
    }

    fn has(&self, hash: &str) -> bool {
        self.hashes.iter().any(|own| own == hash)
    }
}

/// What to do with a pulled entity that this device already has.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Decision {
    /// Replace this device's. If that was edited, a copy of it is at this path.
    Apply(Option<PathBuf>),
    /// The server has nothing new. This device's may be a new edit.
    Keep,
    /// Leave both as they are, for this reason.
    Leave(Hold, String),
}

/// Decides between this device's version of an entity and the server's.
///
/// It is asked under the lock of the file that is about to be written. An answer
/// from before that would not know of an edit saved in between.
pub(super) struct Resolver<'a> {
    pub(super) mur_dir: &'a Path,
    pub(super) etype: FleetEntityType,
    pub(super) manifest: &'a FleetManifest,
    pub(super) prefer: Prefer,
}

impl Resolver<'_> {
    /// What both sides last agreed on. Empty after `forget_refused`.
    fn base(&self, e: &FleetEntity) -> Option<&str> {
        let base = self.manifest.get(&e.logical_id);
        let base = base.map(|m| m.content_hash.as_str());
        base.filter(|hash| !hash.is_empty())
    }

    /// For an agent whose name leads to another place here, see
    /// `device_local::name_clash`. Writing it would mix up two agents.
    pub(super) fn decide_renamed(&self, e: &FleetEntity, reason: String) -> Decision {
        if self.base(e) == Some(e.content_hash.as_str()) {
            return Decision::Keep;
        }
        Decision::Leave(Hold::Renamed, reason)
    }

    /// `loses_login` says that applying `e` would remove a login from `local`
    /// which is not uploaded, so that no other device has it.
    pub(super) fn decide(
        &self,
        e: &FleetEntity,
        local: &Local,
        loses_login: bool,
    ) -> Result<Decision> {
        let base = self.base(e);
        let known = local.has(&e.content_hash) || base == Some(e.content_hash.as_str());
        // A deletion is new, whatever hash it comes with.
        if known && !e.deleted {
            return Ok(Decision::Keep);
        }
        let reinstalled =
            self.etype == FleetEntityType::Skill && reinstalls_skill(self.mur_dir, &e.logical_id);
        let reason = if !reinstalled && !base.is_some_and(|base| local.has(base)) {
            TWO_VERSIONS
        } else if loses_login {
            LOGIN_LOST
        } else {
            return Ok(Decision::Apply(None));
        };
        if self.prefer != Prefer::Server {
            return Ok(Decision::Leave(Hold::Choice, reason.to_string()));
        }
        let label = label(self.etype, &e.logical_id, e.payload.as_deref());
        let copy = save_copy(self.mur_dir, &label, &local.text)?;
        Ok(Decision::Apply(Some(copy)))
    }
}

/// Private, because a profile or a model can hold a login.
fn save_copy(mur_dir: &Path, label: &str, text: &str) -> Result<PathBuf> {
    // A model key such as `qwen3:14b` is not a file name on every system.
    let name = label.replace(|c: char| !c.is_alphanumeric() && !"-_.".contains(c), "-");
    user_files::save_copy(
        &mur_dir.join(CONFLICTS_DIR),
        &name,
        ".yaml",
        text.as_bytes(),
    )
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

/// Record what the server holds for each entity a pull applied, so the next
/// push does not send it back as a change of this device.
pub(super) fn record_pulled(
    manifest: &mut FleetManifest,
    pulled: &[FleetEntity],
    skipped: &[Skipped],
) {
    for e in pulled {
        if e.deleted || e.payload.is_none() || skipped.iter().any(|s| s.id == e.logical_id) {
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
    use super::super::{FleetManifestEntry, apply};
    use super::*;
    use mur_common::model::ModelRegistry;
    use mur_common::sync_types::SkillFleetPayload;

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
        let resolver = Resolver {
            mur_dir: mur.path(),
            etype,
            manifest: &manifest,
            prefer: Prefer::Neither,
        };
        let report = apply::apply_pulled(&[pulled], &resolver).unwrap();
        [report.written > 0, !report.skipped.is_empty()]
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

    /// The deletion comes with the hash that both sides know already.
    #[test]
    fn a_model_deleted_elsewhere_goes_unless_it_was_edited_here() {
        let entry = |model: &str| ModelEntry {
            provider: "openai".into(),
            model: model.into(),
            ..Default::default()
        };
        let content_hash = hash(&serde_yaml_ng::to_string(&entry("synced")).unwrap());
        let known = FleetManifestEntry {
            content_hash: content_hash.clone(),
            version: 1,
            ..Default::default()
        };
        let manifest = FleetManifest::from([("m".to_string(), known)]);
        let deletion = [FleetEntity {
            logical_id: "m".into(),
            content_hash,
            version: 2,
            deleted: true,
            payload: None,
        }];
        for (ours, stays) in [("synced", false), ("edited", true)] {
            let mur = tempfile::tempdir().unwrap();
            let path = mur.path().join("models.yaml");
            let mut reg = ModelRegistry::default();
            reg.models.insert("m".into(), entry(ours));
            reg.save_to(&path).unwrap();
            let resolver = Resolver {
                mur_dir: mur.path(),
                etype: FleetEntityType::ModelBinding,
                manifest: &manifest,
                prefer: Prefer::Neither,
            };
            let report = apply::apply_pulled(&deletion, &resolver).unwrap();
            let left = ModelRegistry::load_from(&path).unwrap();
            assert_eq!(left.models.contains_key("m"), stays, "{ours}");
            assert_eq!(report.skipped.len(), usize::from(stays), "{ours}");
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
