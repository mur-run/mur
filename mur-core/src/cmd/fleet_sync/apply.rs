//! Writing what a pull downloaded into this device's files.
//!
//! Whether an entity may replace what is here is decided under the lock of its
//! file, on what the file holds at that moment. The download took a while, and an
//! edit that another command saved meanwhile must not get lost.

use super::conflict::{Decision, Hold, Local, Prefer, Resolver, Skipped};
use super::profile_secrets::{loses_fetch_login, profile_for_device};
use super::{FleetManifest, device_local, model_url, profile_slug, read_if_exists};
use crate::store::{entitlements_pin, user_files};
use anyhow::{Context, Result, bail};
use chrono::Utc;
use mur_common::identity::AgentIdentity;
use mur_common::model::{ModelEntry, ModelRegistry};
use mur_common::skill::event_log::{
    apply_new_events_to_stats, event_log_path, parse_events_jsonl, union_events,
};
use mur_common::skill::stats::SkillStats;
use mur_common::sync_types::{FleetEntity, FleetEntityType, SkillFleetPayload};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Default, Debug)]
pub struct ApplyReport {
    pub written: usize,
    pub keys_generated: usize,
    /// logical_ids whose model-binding secret-ref does not resolve locally.
    pub unresolved_secrets: Vec<String>,
    /// Entities left as they were on this device.
    pub skipped: Vec<Skipped>,
    /// Copies of the edits that were replaced, as `(logical_id, path)`.
    pub saved: Vec<(String, PathBuf)>,
}

impl ApplyReport {
    /// One entity that fails must not stop the others.
    fn add(&mut self, e: &FleetEntity, decision: Result<Decision>) {
        let failed = |err| Decision::Leave(Hold::Failed, format!("{err:#}"));
        match decision.unwrap_or_else(failed) {
            Decision::Apply(copy) => {
                self.written += 1;
                let copy = copy.map(|path| (e.logical_id.clone(), path));
                self.saved.extend(copy);
            }
            Decision::Keep => {}
            Decision::Leave(hold, reason) => {
                let id = e.logical_id.clone();
                self.skipped.push(Skipped { id, hold, reason });
            }
        }
    }
}

/// Write pulled entities to disk. A copy of what they replace is saved.
pub fn apply_fleet_pull(
    mur_dir: &Path,
    etype: FleetEntityType,
    ents: &[FleetEntity],
) -> Result<ApplyReport> {
    let resolver = Resolver {
        mur_dir,
        etype,
        manifest: &FleetManifest::new(),
        prefer: Prefer::Server,
    };
    apply_pulled(ents, &resolver)
}

/// Write the pulled entities to disk that `resolver` lets through.
pub(super) fn apply_pulled(ents: &[FleetEntity], resolver: &Resolver) -> Result<ApplyReport> {
    if resolver.etype == FleetEntityType::ModelBinding {
        return apply_models(ents, resolver);
    }
    let mut report = ApplyReport::default();
    for e in ents.iter().filter(|e| !e.deleted) {
        let Some(payload) = &e.payload else {
            continue;
        };
        let decision = match resolver.etype {
            FleetEntityType::Skill => apply_skill(e, payload, resolver),
            _ => apply_profile(e, payload, resolver, &mut report),
        };
        report.add(e, decision);
    }
    Ok(report)
}

/// Ensures a per-device identity key exists (generates one if absent).
fn apply_profile(
    e: &FleetEntity,
    body: &str,
    resolver: &Resolver,
    report: &mut ApplyReport,
) -> Result<Decision> {
    let name = profile_slug(body);
    if let Some(reason) = device_local::name_clash(resolver.mur_dir, e, &name) {
        return Ok(resolver.decide_renamed(e, reason));
    }
    let dir = resolver.mur_dir.join("agents").join(&name);
    let path = dir.join("profile.yaml");
    if let Some(owner) = device_local::owner_of_key_at(resolver.mur_dir, &name) {
        bail!(
            "the signing key of `{owner}` is still under the name `{name}`. Run `mur agent rename \
             {owner} {name}` and `mur agent rename {name} {owner}`, then sync again"
        );
    }
    let _lock = entitlements_pin::lock_for_profile(&path)?;
    let mut decision = Decision::Apply(None);
    user_files::edit_text(&path, |local| {
        // Never fall back to the pulled body: it would replace the only copy of
        // this device's secrets.
        let new = profile_for_device(body, local)?;
        let new = device_local::keep_device_keys(&new, local)?;
        decision = match local {
            Some(text) => {
                let loses_login = loses_fetch_login(text, &new)?;
                resolver.decide(e, &Local::profile(text)?, loses_login)?
            }
            None => Decision::Apply(None),
        };
        if !matches!(decision, Decision::Apply(_)) {
            return Ok(None);
        }
        std::fs::create_dir_all(&dir)?;
        // The private half moved to `keys/<name>/` (#850 option (c));
        // checking the old path here would report every migrated agent
        // as keyless and try to mint a second identity for it.
        let private = mur_common::identity::private_key_dir(&dir).join("identity.key");
        let public = dir.join("identity.pub");
        // An agent that has only its public key lost the other one. A new pair
        // would replace what others know it by, which is up to `mur agent rekey`.
        if !private.exists() && (local.is_none() || !public.exists()) {
            generate_device_identity_key(&dir)?;
            report.keys_generated += 1;
        }
        let own_key = read_if_exists(&public)?;
        Ok(Some(match own_key.filter(|_| local.is_none()) {
            Some(own) => device_local::with_own_key(&new, &own)?,
            None => new,
        }))
    })?;
    Ok(decision)
}

fn generate_device_identity_key(dir: &Path) -> Result<()> {
    let identity = AgentIdentity::generate();
    identity
        .save(dir)
        .with_context(|| format!("save identity.key to {}", dir.display()))?;
    Ok(())
}

fn apply_models(ents: &[FleetEntity], resolver: &Resolver) -> Result<ApplyReport> {
    let path = resolver.mur_dir.join("models.yaml");
    let _lock = ModelRegistry::lock(&path)?;
    let mut report = ApplyReport::default();
    user_files::edit_text(&path, |text| {
        report = ApplyReport::default();
        // A missing or empty file has no models. Any other that does not parse is
        // an error, or the pull would be saved over every local model.
        let mut reg = match text.filter(|text| !text.trim().is_empty()) {
            Some(text) => {
                serde_yaml_ng::from_str(text).with_context(|| format!("read {}", path.display()))?
            }
            None => ModelRegistry::default(),
        };
        for e in ents {
            let decision = apply_model(&mut reg, e, resolver, &mut report);
            report.add(e, decision);
        }
        if report.written == 0 {
            return Ok(None);
        }
        Ok(Some(serde_yaml_ng::to_string(&reg)?))
    })?;
    Ok(report)
}

fn apply_model(
    reg: &mut ModelRegistry,
    e: &FleetEntity,
    resolver: &Resolver,
    report: &mut ApplyReport,
) -> Result<Decision> {
    let local = reg.models.get(&e.logical_id);
    let own_url = local.and_then(|l| l.base_url.as_deref());
    let new = match &e.payload {
        _ if e.deleted => None,
        None => return Ok(Decision::Keep),
        Some(body) => {
            let mut entry: ModelEntry = serde_yaml_ng::from_str(body)?;
            entry.base_url = model_url::keep_local(entry.base_url, own_url);
            Some(entry)
        }
    };
    let mut decision = Decision::Apply(None);
    if let Some(local) = local {
        let new_url = new.as_ref().and_then(|new| new.base_url.as_deref());
        let loses_login = model_url::loses_login(own_url, new_url);
        decision = resolver.decide(e, &Local::model(local)?, loses_login)?;
        if !matches!(decision, Decision::Apply(_)) {
            return Ok(decision);
        }
    }
    let Some(entry) = new else {
        reg.models.remove(&e.logical_id);
        return Ok(decision);
    };
    // Best-effort check: flag env-var refs that don't resolve locally.
    if let Some(mur_common::secret::SecretRef::Env(var)) = &entry.secret
        && std::env::var(var).is_err()
    {
        report.unresolved_secrets.push(e.logical_id.clone());
    }
    reg.models.insert(e.logical_id.clone(), entry);
    Ok(decision)
}

/// The events of both devices are merged, also when skill.yaml stays.
fn apply_skill(e: &FleetEntity, payload: &str, resolver: &Resolver) -> Result<Decision> {
    let payload: SkillFleetPayload =
        serde_json::from_str(payload).context("parse skill fleet payload")?;
    let dir = resolver.mur_dir.join("skills").join(&e.logical_id);
    let mut decision = Decision::Apply(None);
    user_files::edit_text(&dir.join("skill.yaml"), |local| {
        decision = match local {
            Some(text) => resolver.decide(e, &Local::skill(text), false)?,
            None => Decision::Apply(None),
        };
        if matches!(decision, Decision::Leave(..)) {
            return Ok(None);
        }
        std::fs::create_dir_all(&dir)?;
        // First, so that skill.yaml stays when this fails.
        merge_events(resolver.mur_dir, &e.logical_id, &payload)?;
        let apply = matches!(decision, Decision::Apply(_));
        Ok(apply.then(|| payload.manifest_yaml.clone()))
    })?;
    Ok(decision)
}

/// Add the events in `payload` that this device does not have to its log, and
/// count them in the skill's stats.
fn merge_events(mur_dir: &Path, name: &str, payload: &SkillFleetPayload) -> Result<()> {
    let theirs = parse_events_jsonl(&payload.events_jsonl).context("the server's events")?;
    let mut added = Vec::new();
    let path = event_log_path(mur_dir, name);
    user_files::edit_text(&path, |text| {
        let ours = parse_events_jsonl(text.unwrap_or_default())
            .with_context(|| format!("read {}", path.display()))?;
        let known: HashSet<String> = ours.iter().map(|ev| ev.dedup_key()).collect();
        let is_new =
            |ev: &&_| !known.contains(&mur_common::skill::event_log::SkillEvent::dedup_key(ev));
        added = theirs.iter().filter(is_new).cloned().collect();
        if added.is_empty() {
            return Ok(None);
        }
        let mut merged = String::new();
        for event in union_events(ours, theirs.clone()) {
            merged += &serde_json::to_string(&event)?;
            merged.push('\n');
        }
        Ok(Some(merged))
    })?;
    if added.is_empty() {
        return Ok(());
    }
    let version = extract_skill_version(&payload.manifest_yaml);
    SkillStats::merge_in_place(
        &SkillStats::path(mur_dir, name),
        || SkillStats::new(name, &version, &payload.content_sha256, Utc::now()),
        |stats| {
            apply_new_events_to_stats(stats, &added);
            Ok(())
        },
    )
}

fn extract_skill_version(yaml: &str) -> String {
    for line in yaml.lines() {
        if let Some(rest) = line.strip_prefix("version:") {
            return rest.trim().to_string();
        }
    }
    "0.0.0".into()
}
