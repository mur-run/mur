//! Fleet-sync (Pro) — manifest management, change builders, apply, push/pull.
//! See spec: `docs/superpowers/specs/2026-05-29-fleet-sync-pro-design.md`.

use anyhow::{Context, Result, bail};
use chrono::Utc;
use mur_common::agent::NotificationTarget;
use mur_common::clone_url::without_secrets;
use mur_common::identity::AgentIdentity;
use mur_common::model::ModelRegistry;
use mur_common::sync_types::{FleetChange, FleetEntity, FleetEntityType};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `{ logical_id: { content_hash, version } }` keyed per entity type.
pub type FleetManifest = BTreeMap<String, FleetManifestEntry>;

#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
pub struct FleetManifestEntry {
    pub content_hash: String,
    #[serde(default)]
    pub version: i64,
    /// For skill entities: line-count of events.jsonl at last push.
    /// Old manifest entries default to 0 (backward compatible).
    #[serde(default)]
    pub events_tail: u64,
}

pub(crate) fn load_manifest(path: &Path) -> FleetManifest {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn hash(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    format!("{:x}", h.finalize())
}

/// Read the `id:` field from a profile.yaml body (its stable logical id).
fn profile_logical_id(body: &str) -> Option<String> {
    for line in body.lines() {
        if let Some(rest) = line.strip_prefix("id:") {
            return Some(rest.trim().to_string());
        }
    }
    None
}

/// Each add-on of a profile document that records where it was fetched from, as
/// `(add-on id, fetch_ref)`. Profiles are synced as YAML documents, not as
/// `AgentProfile`, so that fields from a newer MUR survive.
fn addon_fetch_refs(
    profile: &mut serde_yaml_ng::Value,
) -> impl Iterator<Item = (String, &mut String)> {
    profile
        .get_mut("addons")
        .and_then(|a| a.as_sequence_mut())
        .into_iter()
        .flatten()
        .filter_map(|addon| {
            let id = addon.get("id")?.as_str()?.to_string();
            match addon.get_mut("fetch_ref")? {
                serde_yaml_ng::Value::String(fetch_ref) => Some((id, fetch_ref)),
                _ => None,
            }
        })
}

/// The lists under a profile's `notifications`.
const NOTIFICATION_EVENTS: [&str; 3] = ["on_task_complete", "on_error", "on_shutdown"];

/// Remove the notification targets that must stay on this device from a profile
/// document and return them per event. Those are the ones holding a plaintext
/// secret, and any this build does not know and so cannot check.
fn take_device_targets(
    profile: &mut serde_yaml_ng::Value,
) -> Vec<(&'static str, Vec<serde_yaml_ng::Value>)> {
    let may_travel = |target: &serde_yaml_ng::Value| {
        serde_yaml_ng::from_value::<NotificationTarget>(target.clone())
            .is_ok_and(|t| !t.has_plaintext_secret())
    };
    let mut taken = Vec::new();
    for event in NOTIFICATION_EVENTS {
        let Some(targets) = profile
            .get_mut("notifications")
            .and_then(|n| n.get_mut(event))
            .and_then(|t| t.as_sequence_mut())
        else {
            continue;
        };
        let (shareable, device): (Vec<_>, Vec<_>) =
            std::mem::take(targets).into_iter().partition(may_travel);
        *targets = shareable;
        if !device.is_empty() {
            taken.push((event, device));
        }
    }
    taken
}

/// `body` as it may be uploaded: no credentials in any add-on `fetch_ref`, and
/// no notification target that holds a plaintext secret.
fn profile_for_upload(body: String) -> Result<String> {
    let mut profile: serde_yaml_ng::Value = serde_yaml_ng::from_str(&body)?;
    let mut changed = !take_device_targets(&mut profile).is_empty();
    for (_, fetch_ref) in addon_fetch_refs(&mut profile) {
        if let Some(shareable) = without_secrets(fetch_ref) {
            *fetch_ref = shareable;
            changed = true;
        }
    }
    if !changed {
        return Ok(body);
    }
    Ok(serde_yaml_ng::to_string(&profile)?)
}

/// Keep this device's own secrets in a pulled profile that replaces `local`:
/// the `fetch_ref` of each add-on whose source is still the same, and the
/// notification targets that are never uploaded. An upload carries neither, and
/// one an older build did upload may since have been revoked.
fn restore_local_secrets(pulled: &str, local: &str) -> Result<String> {
    let source = |fetch_ref: &str| without_secrets(fetch_ref).unwrap_or(fetch_ref.to_string());
    let mut local: serde_yaml_ng::Value = serde_yaml_ng::from_str(local)?;
    let original: serde_yaml_ng::Value = serde_yaml_ng::from_str(pulled)?;
    let mut profile = original.clone();

    let fetch_refs: BTreeMap<(String, String), String> = addon_fetch_refs(&mut local)
        .map(|(id, fetch_ref)| ((id, source(fetch_ref)), fetch_ref.clone()))
        .collect();
    for (id, fetch_ref) in addon_fetch_refs(&mut profile) {
        if let Some(own) = fetch_refs.get(&(id, source(fetch_ref))) {
            *fetch_ref = own.clone();
        }
    }

    // Indexing into anything else below would panic.
    if let Some(n) = profile.get("notifications")
        && !n.is_mapping()
        && !n.is_null()
    {
        bail!("pulled profile has malformed notifications");
    }
    take_device_targets(&mut profile);
    for (event, own) in take_device_targets(&mut local) {
        let targets = &mut profile["notifications"][event];
        match targets.as_sequence_mut() {
            Some(targets) => targets.extend(own),
            None => *targets = serde_yaml_ng::Value::Sequence(own),
        }
    }

    if profile == original {
        return Ok(pulled.to_string());
    }
    Ok(serde_yaml_ng::to_string(&profile)?)
}

/// Build fleet changes for agent profiles by diffing `~/.mur/agents/*/profile.yaml`
/// against the manifest. Never reads `identity.key`. The hash is of the
/// uploaded body, so a token an older build uploaded is replaced on next push.
pub fn build_fleet_profile_changes(
    mur_dir: &Path,
    manifest: &FleetManifest,
) -> Result<Vec<FleetChange>> {
    let agents_dir = mur_dir.join("agents");
    let mut changes = Vec::new();
    if !agents_dir.exists() {
        return Ok(changes);
    }
    for entry in std::fs::read_dir(&agents_dir)? {
        let dir = entry?.path();
        let profile = dir.join("profile.yaml");
        if !profile.is_file() {
            continue;
        }
        let body = std::fs::read_to_string(&profile)?;
        let Some(id) = profile_logical_id(&body) else {
            continue;
        };
        let body = match profile_for_upload(body) {
            Ok(body) => body,
            Err(e) => {
                eprintln!(
                    "  ⚠ {}: not synced, it cannot be checked for credentials: {e}",
                    profile.display()
                );
                continue;
            }
        };
        let ch = hash(&body);
        if manifest.get(&id).map(|m| m.content_hash.as_str()) != Some(ch.as_str()) {
            changes.push(FleetChange {
                action: "upsert".into(),
                logical_id: id,
                content_hash: ch,
                payload: Some(body),
            });
        }
    }
    Ok(changes)
}

/// Build fleet changes for model bindings by diffing models.yaml entries
/// against the manifest. Secrets are `SecretRef`s (env/keychain/file/cmd) —
/// serialized as references, so no plaintext leaves the device. Credentials in
/// a `base_url` are left out before hashing, so one an older build uploaded is
/// replaced on next push.
pub fn build_fleet_model_changes(
    reg: &ModelRegistry,
    manifest: &FleetManifest,
) -> Result<Vec<FleetChange>> {
    let mut changes = Vec::new();
    for (key, entry) in &reg.models {
        let mut entry = entry.clone();
        let mut removed = false;
        if let Some(base_url) = &mut entry.base_url {
            let Some(shareable) = model_url::shareable(base_url) else {
                eprintln!(
                    "  ⚠ model {key}: not synced, its base_url cannot be checked for credentials"
                );
                continue;
            };
            removed = *base_url != shareable;
            *base_url = shareable;
        }
        let body = serde_yaml_ng::to_string(&entry)?;
        let ch = hash(&body);
        if manifest.get(key).map(|m| m.content_hash.as_str()) != Some(ch.as_str()) {
            changes.push(FleetChange {
                action: "upsert".into(),
                logical_id: key.clone(),
                content_hash: ch,
                payload: Some(body),
            });
            if removed {
                eprintln!(
                    "  ⚠ model {key}: the login and query in its base_url stay on this device; \
                     add them on your other devices if the endpoint needs them"
                );
            }
        }
    }
    Ok(changes)
}

/// Build fleet changes for skills by scanning `~/.mur/skills/*/skill.yaml`
/// and diffing content_hash + events_tail against the manifest.
pub fn build_fleet_skill_changes(
    mur_dir: &Path,
    manifest: &FleetManifest,
) -> Result<Vec<FleetChange>> {
    use mur_common::sync_types::SkillFleetPayload;
    let skills_dir = mur_dir.join("skills");
    let mut changes = Vec::new();
    if !skills_dir.exists() {
        return Ok(changes);
    }
    for entry in std::fs::read_dir(&skills_dir)? {
        let dir = entry?.path();
        let skill_yaml_path = dir.join("skill.yaml");
        if !skill_yaml_path.is_file() {
            continue;
        }
        let skill_name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let manifest_yaml = std::fs::read_to_string(&skill_yaml_path)?;
        let content_hash = hash(&manifest_yaml);
        let events_path = dir.join("events.jsonl");
        let events_jsonl = std::fs::read_to_string(&events_path).unwrap_or_default();
        let events_tail = events_jsonl.lines().filter(|l| !l.is_empty()).count() as u64;

        let stored = manifest.get(&skill_name);
        let hash_match = stored.map(|m| m.content_hash.as_str()) == Some(content_hash.as_str());
        let tail_match = stored.map(|m| m.events_tail) == Some(events_tail);
        if hash_match && tail_match {
            continue;
        }

        // When only events grew (yaml unchanged), send the delta so we don't
        // re-upload the full log on every run. When yaml also changed, send the
        // full events so the server payload stays self-contained.
        let events_payload = if hash_match {
            let prev_tail = stored.map(|m| m.events_tail).unwrap_or(0);
            events_jsonl
                .lines()
                .filter(|l| !l.is_empty())
                .skip(prev_tail as usize)
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            events_jsonl.clone()
        };

        // Include the latest stats snapshot so the server can serve run-history
        // without re-parsing the (potentially partial) events_jsonl.
        let stats_json = {
            use mur_common::skill::stats::SkillStats;
            let stats_path = SkillStats::path(mur_dir, &skill_name);
            std::fs::read_to_string(stats_path).unwrap_or_default()
        };

        let payload = SkillFleetPayload {
            manifest_yaml,
            events_jsonl: events_payload,
            content_sha256: content_hash.clone(),
            stats_json,
        };
        changes.push(FleetChange {
            action: "upsert".into(),
            logical_id: skill_name,
            content_hash,
            payload: Some(serde_json::to_string(&payload)?),
        });
    }
    Ok(changes)
}

// ── Apply pull ──────────────────────────────────────────────────────

#[derive(Default, Debug)]
pub struct ApplyReport {
    pub written: usize,
    pub keys_generated: usize,
    /// logical_ids whose model-binding secret-ref does not resolve locally.
    pub unresolved_secrets: Vec<String>,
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
                std::fs::create_dir_all(&dir)?;
                let path = dir.join("profile.yaml");
                // A side that does not parse has nothing to carry over; the
                // pulled body is then written as it came.
                let body = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|local| restore_local_secrets(body, &local).ok())
                    .unwrap_or_else(|| body.clone());
                write_atomic(&path, body.as_bytes())?;
                report.written += 1;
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

fn profile_slug(body: &str) -> String {
    for line in body.lines() {
        if let Some(rest) = line.strip_prefix("name:") {
            return rest.trim().to_string();
        }
    }
    "unknown".into()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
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

// ── Push / Pull flow ────────────────────────────────────────────────

fn version_path(mur_dir: &Path, etype: FleetEntityType) -> PathBuf {
    mur_dir.join(format!(".fleet_version_{}", etype.path_segment()))
}

fn read_version(mur_dir: &Path, etype: FleetEntityType) -> i64 {
    std::fs::read_to_string(version_path(mur_dir, etype))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn manifest_path(mur_dir: &Path, etype: FleetEntityType) -> PathBuf {
    mur_dir.join(format!(".fleet_manifest_{}.json", etype.path_segment()))
}

/// Record the pushed content hash and version for each changed entity.
///
/// `events_tail` is deliberately reset to 0 here and set afterwards by
/// `update_skill_events_tail`, the only writer of that field (see the skill
/// branch of `fleet_push`). Between those two writes the manifest on disk
/// says "no events pushed yet", so a crash in that window makes the next
/// push send the whole `events.jsonl` where it would have sent a delta —
/// see `build_fleet_skill_changes`, which reads `prev_tail` from here.
/// The zeroing is not a lost-data window; do not "fix" it by carrying the
/// old tail forward, which would skip events when the log is rewritten.
fn update_fleet_manifest(path: &Path, changes: &[FleetChange], version: i64) -> Result<()> {
    let mut manifest = load_manifest(path);
    for c in changes {
        manifest.insert(
            c.logical_id.clone(),
            FleetManifestEntry {
                content_hash: c.content_hash.clone(),
                version,
                ..Default::default()
            },
        );
    }
    let json = serde_json::to_string_pretty(&manifest)?;
    write_atomic(path, json.as_bytes())?;
    Ok(())
}

/// For skill entities, also persist the events_tail so future pushes
/// can detect new-event-only deltas without a content_hash change.
fn update_skill_events_tail(manifest: &mut FleetManifest, mur_dir: &Path, skill_name: &str) {
    let events_path = mur_dir.join("skills").join(skill_name).join("events.jsonl");
    let tail = std::fs::read_to_string(&events_path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .count() as u64;
    if let Some(entry) = manifest.get_mut(skill_name) {
        entry.events_tail = tail;
    }
}

pub async fn fleet_pull(
    base: &str,
    token: &str,
    mur_dir: &Path,
    etype: FleetEntityType,
) -> Result<ApplyReport> {
    let since = read_version(mur_dir, etype);
    let url = format!(
        "{}/api/v1/core/fleet/{}?since={}",
        base,
        etype.path_segment(),
        since
    );
    let resp: mur_common::sync_types::FleetPullResponse = reqwest::Client::new()
        .get(url)
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let report = apply_fleet_pull(mur_dir, etype, &resp.entities)?;
    std::fs::write(version_path(mur_dir, etype), resp.version.to_string())?;
    Ok(report)
}

pub async fn fleet_push(
    base: &str,
    token: &str,
    mur_dir: &Path,
    etype: FleetEntityType,
    force_local: bool,
) -> Result<i64> {
    use mur_common::sync_types::{FleetPushRequest, FleetPushResponse};

    let mp = manifest_path(mur_dir, etype);
    let manifest = load_manifest(&mp);
    let changes = match etype {
        FleetEntityType::AgentProfile => build_fleet_profile_changes(mur_dir, &manifest)?,
        FleetEntityType::ModelBinding => {
            let reg_path = mur_dir.join("models.yaml");
            let reg = ModelRegistry::load_from(&reg_path).unwrap_or_default();
            build_fleet_model_changes(&reg, &manifest)?
        }
        FleetEntityType::Skill => build_fleet_skill_changes(mur_dir, &manifest)?,
    };
    let client = reqwest::Client::new();
    let url = format!("{}/api/v1/core/fleet/{}", base, etype.path_segment());
    let mut base_version = read_version(mur_dir, etype);

    for attempt in 0..2 {
        let req = FleetPushRequest {
            base_version,
            entity_type: etype,
            changes: changes.clone(),
            force_local,
        };
        let resp: FleetPushResponse = client
            .post(&url)
            .bearer_auth(token)
            .json(&req)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if let Some(v) = resp.version {
            std::fs::write(version_path(mur_dir, etype), v.to_string())?;
            update_fleet_manifest(&mp, &changes, v)?;
            if etype == FleetEntityType::Skill {
                let mut manifest = load_manifest(&mp);
                for c in &changes {
                    update_skill_events_tail(&mut manifest, mur_dir, &c.logical_id);
                }
                let json = serde_json::to_string_pretty(&manifest)?;
                write_atomic(&mp, json.as_bytes())?;
            }
            return Ok(v);
        }
        if resp.conflict.unwrap_or(false) && attempt == 0 && !force_local {
            fleet_pull(base, token, mur_dir, etype).await?;
            base_version = read_version(mur_dir, etype);
            continue;
        }
        anyhow::bail!("fleet push failed (conflict unresolved)");
    }
    anyhow::bail!("fleet push exhausted retries")
}

/// CLI entry point for `mur sync fleet`. Checks Pro entitlement, then
/// pushes and/or pulls each fleet entity type.
pub async fn fleet_sync_cmd(direction: DeviceSyncDirection, force_local: bool) -> Result<()> {
    let server_url = crate::auth::server_url();
    let tokens =
        crate::auth::load_tokens().context("not signed in — run `mur auth login` first")?;
    let plan = crate::auth::fetch_effective_plan(&server_url, &tokens.access_token)
        .await
        .context(
            "could not verify your plan for fleet sync — your login may have expired; \
             run `mur auth login` again (fleet sync is a Pro feature)",
        )?;
    if !crate::auth::plan_allows_fleet(&plan) {
        bail!("fleet sync requires a Pro plan (current: {plan}). Upgrade at https://app.mur.run");
    }
    let mur_dir = mur_common::trust::mur_home();
    use mur_common::sync_types::FleetEntityType::*;
    for etype in [AgentProfile, ModelBinding, Skill] {
        if matches!(
            direction,
            DeviceSyncDirection::Pull | DeviceSyncDirection::Both
        ) {
            let r = fleet_pull(&server_url, &tokens.access_token, &mur_dir, etype).await?;
            for id in &r.unresolved_secrets {
                eprintln!(
                    "  ⚠ {id}: secret not resolvable on this device (agent will run unbound)"
                );
            }
        }
        if matches!(
            direction,
            DeviceSyncDirection::Push | DeviceSyncDirection::Both
        ) {
            let v = fleet_push(
                &server_url,
                &tokens.access_token,
                &mur_dir,
                etype,
                force_local,
            )
            .await?;
            eprintln!("  pushed {etype:?} (version {v})");
        }
    }
    Ok(())
}

/// Re-export for CLI dispatch.
pub use crate::cmd::sync_cmd::DeviceSyncDirection;

mod model_url;

#[cfg(test)]
mod tests;
