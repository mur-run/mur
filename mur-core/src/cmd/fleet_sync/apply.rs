//! Writing what a pull downloaded into this device's files.

use super::profile_secrets::profile_for_device;
use super::{device_local, hash, model_url, profile_slug, read_if_exists, write_atomic};
use anyhow::{Context, Result};
use chrono::Utc;
use mur_common::identity::AgentIdentity;
use mur_common::model::ModelRegistry;
use mur_common::sync_types::{FleetEntity, FleetEntityType};
use std::path::Path;

#[derive(Default, Debug)]
pub struct ApplyReport {
    pub written: usize,
    pub keys_generated: usize,
    /// logical_ids whose model-binding secret-ref does not resolve locally.
    pub unresolved_secrets: Vec<String>,
    /// Entities left as they were on this device, as `(logical_id, reason)`.
    pub skipped: Vec<(String, String)>,
}

/// Write pulled entities to disk. For agent profiles, ensure a per-device
/// identity key exists (generate one if absent).
pub fn apply_fleet_pull(
    mur_dir: &Path,
    etype: FleetEntityType,
    ents: &[FleetEntity],
) -> Result<ApplyReport> {
    let mut report = ApplyReport::default();
    match etype {
        FleetEntityType::AgentProfile => {
            for e in ents {
                if e.deleted {
                    continue;
                }
                let Some(body) = &e.payload else {
                    continue;
                };
                let slug = profile_slug(body);
                let dir = mur_dir.join("agents").join(&slug);
                let path = dir.join("profile.yaml");
                // Never fall back to the pulled body: it would replace the only
                // copy of this device's secrets.
                let _lock = crate::store::entitlements_pin::lock_for_profile(&path)?;
                let applied = read_if_exists(&path).and_then(|local| {
                    let body = profile_for_device(body, local.as_deref())?;
                    let body = device_local::keep_device_keys(&body, local.as_deref())?;
                    Ok((body, local.is_none()))
                });
                let (mut body, new_here) = match applied {
                    Ok(applied) => applied,
                    Err(err) => {
                        report
                            .skipped
                            .push((e.logical_id.clone(), format!("{err:#}")));
                        continue;
                    }
                };
                std::fs::create_dir_all(&dir)?;
                // The private half moved to `keys/<name>/` (#850 option (c));
                // checking the old path here would report every migrated agent
                // as keyless and try to mint a second identity for it.
                if !mur_common::identity::private_key_dir(&dir)
                    .join("identity.key")
                    .exists()
                {
                    generate_device_identity_key(&dir)?;
                    report.keys_generated += 1;
                }
                if new_here && let Some(own) = read_if_exists(&dir.join("identity.pub"))? {
                    body = device_local::with_own_key(&body, &own)?;
                }
                write_atomic(&path, body.as_bytes())?;
                report.written += 1;
            }
        }
        FleetEntityType::ModelBinding => {
            apply_model_bindings(mur_dir, ents, &mut report)?;
        }
        FleetEntityType::Skill => {
            apply_fleet_skill_pull(mur_dir, ents, &mut report)?;
        }
    }
    Ok(report)
}

fn generate_device_identity_key(dir: &Path) -> Result<()> {
    let identity = AgentIdentity::generate();
    identity
        .save(dir)
        .with_context(|| format!("save identity.key to {}", dir.display()))?;
    Ok(())
}

fn apply_model_bindings(
    mur_dir: &Path,
    ents: &[FleetEntity],
    report: &mut ApplyReport,
) -> Result<()> {
    let reg_path = mur_dir.join("models.yaml");
    let guard = ModelRegistry::lock(&reg_path)?;
    // Missing and empty files already load as default; anything else is a
    // real error, and defaulting it would save the pull over every local model.
    let mut reg = guard.load()?;
    for e in ents {
        if e.deleted {
            reg.models.remove(&e.logical_id);
            report.written += 1;
            continue;
        }
        let Some(body) = &e.payload else {
            continue;
        };
        let mut entry: mur_common::model::ModelEntry = serde_yaml_ng::from_str(body)?;
        let local = reg.models.get(&e.logical_id);
        entry.base_url =
            model_url::keep_local(entry.base_url, local.and_then(|l| l.base_url.as_deref()));
        // Best-effort check: flag env-var refs that don't resolve locally.
        if let Some(mur_common::secret::SecretRef::Env(var)) = &entry.secret
            && std::env::var(var).is_err()
        {
            report.unresolved_secrets.push(e.logical_id.clone());
        }
        reg.models.insert(e.logical_id.clone(), entry);
        report.written += 1;
    }
    guard.save(&reg)?;
    Ok(())
}

/// Apply pulled skill entities: LWW on skill.yaml, set-union on events.jsonl,
/// incremental counter update on stats.json.
pub fn apply_fleet_skill_pull(
    mur_dir: &Path,
    ents: &[FleetEntity],
    report: &mut ApplyReport,
) -> Result<()> {
    use mur_common::skill::event_log::{
        apply_new_events_to_stats, event_log_path, parse_events_jsonl, read_events, union_events,
    };
    use mur_common::skill::stats::SkillStats;
    use mur_common::sync_types::SkillFleetPayload;

    for e in ents {
        if e.deleted {
            continue;
        }
        let Some(payload_str) = &e.payload else {
            continue;
        };
        let payload: SkillFleetPayload =
            serde_json::from_str(payload_str).context("parse skill fleet payload")?;

        let skill_dir = mur_dir.join("skills").join(&e.logical_id);
        std::fs::create_dir_all(&skill_dir)?;

        // skill.yaml: LWW — remote wins (server holds latest committed version).
        let skill_yaml_path = skill_dir.join("skill.yaml");
        let local_sha = if skill_yaml_path.exists() {
            hash(&std::fs::read_to_string(&skill_yaml_path)?)
        } else {
            String::new()
        };
        if local_sha != payload.content_sha256 {
            write_atomic(&skill_yaml_path, payload.manifest_yaml.as_bytes())?;
        }

        // events.jsonl: set-union of local and remote.
        let events_path = event_log_path(mur_dir, &e.logical_id);
        let local_events = read_events(&events_path)?;
        let remote_events = parse_events_jsonl(&payload.events_jsonl)?;
        let merged = union_events(local_events.clone(), remote_events.clone());

        // Write merged events.jsonl (atomic via temp file).
        let merged_content: String = merged
            .iter()
            .map(|ev| serde_json::to_string(ev).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + if merged.is_empty() { "" } else { "\n" };
        write_atomic(&events_path, merged_content.as_bytes())?;

        // Apply only the net-new remote events to stats.json.
        let local_keys: std::collections::HashSet<String> =
            local_events.iter().map(|ev| ev.dedup_key()).collect();
        let new_events: Vec<_> = remote_events
            .into_iter()
            .filter(|ev| !local_keys.contains(&ev.dedup_key()))
            .collect();
        if !new_events.is_empty() {
            let version = extract_skill_version(&payload.manifest_yaml);
            let digest = payload.content_sha256.clone();
            let name = e.logical_id.clone();
            let stats_path = SkillStats::path(mur_dir, &name);
            SkillStats::merge_in_place(
                &stats_path,
                || SkillStats::new(&name, &version, &digest, Utc::now()),
                |s| {
                    apply_new_events_to_stats(s, &new_events);
                    Ok(())
                },
            )?;
        }
        report.written += 1;
    }
    Ok(())
}

fn extract_skill_version(yaml: &str) -> String {
    for line in yaml.lines() {
        if let Some(rest) = line.strip_prefix("version:") {
            return rest.trim().to_string();
        }
    }
    "0.0.0".into()
}
