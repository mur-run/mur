//! Fleet-sync (Pro) — manifest management, change builders, apply, push/pull.
//! See spec: `docs/superpowers/specs/2026-05-29-fleet-sync-pro-design.md`.

use anyhow::{Context, Result, bail};
use chrono::Utc;
use mur_common::identity::AgentIdentity;
use mur_common::model::ModelRegistry;
use mur_common::sync_types::{FleetChange, FleetEntity, FleetEntityType};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

mod conflict;
pub use conflict::Prefer;
pub(crate) mod device_local;
mod profile_secrets;
use profile_secrets::{profile_for_device, profile_for_upload};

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
    /// The server has a version of this entity that a pull did not apply.
    /// Until one does, pushing the local copy would overwrite it unseen.
    #[serde(default)]
    pub held: bool,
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

/// Build fleet changes for agent profiles by diffing `~/.mur/agents/*/profile.yaml`
/// against the manifest. Never reads `identity.key`. The hash is of the settings
/// devices share, taken after secrets are left out.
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
        let (body, left_out) = match profile_for_upload(body) {
            Ok(checked) => checked,
            Err(e) => {
                eprintln!(
                    "  ⚠ {}: not synced, it cannot be checked for credentials: {e}",
                    profile.display()
                );
                continue;
            }
        };
        let ch = device_local::shared_hash(&body)?;
        // A held one counts as changed, so that --force-local can settle it.
        if manifest
            .get(&id)
            .is_none_or(|m| m.held || !device_local::is_hash_of(&m.content_hash, &ch, &body))
        {
            if !left_out.is_empty() {
                eprintln!(
                    "  ⚠ {}: kept on this device, not uploaded: {}",
                    profile.display(),
                    left_out.join(", ")
                );
            }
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

fn profile_slug(body: &str) -> String {
    for line in body.lines() {
        if let Some(rest) = line.strip_prefix("name:") {
            return rest.trim().to_string();
        }
    }
    "unknown".into()
}

/// The file's content, or `None` only when there is no such file.
fn read_if_exists(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(body) => Ok(Some(body)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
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

/// The version to pull from. A held entity is older than the stored version, so
/// only a full pull returns it again.
fn pull_since(manifest: &FleetManifest, stored: i64) -> i64 {
    if manifest.values().any(|m| m.held) {
        0
    } else {
        stored
    }
}

/// Drop what a full pull returned only because something else is held.
/// Applying it again would undo local edits that are not pushed yet.
fn retain_unapplied(ents: &mut Vec<FleetEntity>, manifest: &FleetManifest, stored: i64) {
    ents.retain(|e| e.version > stored || manifest.get(&e.logical_id).is_some_and(|m| m.held));
}

/// Hold the entities a pull skipped and release the ones it applied.
fn update_held(manifest: &mut FleetManifest, ents: &[FleetEntity], skipped: &[(String, String)]) {
    for e in ents {
        let held = skipped.iter().any(|(id, _)| *id == e.logical_id);
        if held != manifest.get(&e.logical_id).is_some_and(|m| m.held) {
            manifest.entry(e.logical_id.clone()).or_default().held = held;
        }
    }
}

fn drop_held(etype: FleetEntityType, changes: &mut Vec<FleetChange>, manifest: &FleetManifest) {
    changes.retain(|c| {
        let held = manifest.get(&c.logical_id).is_some_and(|m| m.held);
        if held {
            eprintln!(
                "  ⚠ {}: not uploaded, the server has a version that is not on this device \
                 (--force-local replaces it)",
                conflict::label(etype, &c.logical_id, c.payload.as_deref())
            );
        }
        !held
    });
}

async fn fetch_since(
    base: &str,
    token: &str,
    etype: FleetEntityType,
    since: i64,
) -> Result<mur_common::sync_types::FleetPullResponse> {
    let url = format!(
        "{base}/api/v1/core/fleet/{}?since={since}",
        etype.path_segment()
    );
    Ok(reqwest::Client::new()
        .get(url)
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

/// Download what changed on the server. An edit made here and not uploaded yet
/// stays, unless `prefer` asks for the server's version instead.
pub async fn fleet_pull(
    base: &str,
    token: &str,
    mur_dir: &Path,
    etype: FleetEntityType,
    prefer: Prefer,
) -> Result<ApplyReport> {
    let mp = manifest_path(mur_dir, etype);
    let mut manifest = load_manifest(&mp);
    let mut stored = read_version(mur_dir, etype);
    let mut since = pull_since(&manifest, stored);
    let mut resp = fetch_since(base, token, etype, since).await?;
    if resp.version < stored {
        // An older build counted empty pushes as versions, so this device may
        // have passed over some that it never pulled.
        (stored, since) = (0, 0);
        resp = fetch_since(base, token, etype, since).await?;
    }
    let any_pulled = !resp.entities.is_empty();
    if etype == FleetEntityType::AgentProfile {
        device_local::use_shared_hashes(&mut resp.entities, &mut manifest);
        device_local::adopt_local_ids(mur_dir, &mut resp.entities, &mut manifest);
    }
    if since != stored {
        retain_unapplied(&mut resp.entities, &manifest, stored);
    }
    conflict::drop_known(etype, &mut resp.entities, &manifest);
    conflict::forget_refused(&mut manifest);
    let (apply, clashes) = conflict::resolve(mur_dir, etype, &resp.entities, &manifest, prefer)?;
    let mut report = apply_fleet_pull(mur_dir, etype, &apply)?;
    report.skipped.extend(clashes);
    conflict::print_skipped(etype, &resp.entities, &report.skipped, prefer);
    // Before the version: once that advances, only the hold brings these back.
    update_held(&mut manifest, &resp.entities, &report.skipped);
    conflict::record_pulled(&mut manifest, &resp.entities, &report.skipped);
    if any_pulled {
        write_atomic(&mp, serde_json::to_string_pretty(&manifest)?.as_bytes())?;
    }
    std::fs::write(version_path(mur_dir, etype), resp.version.to_string())?;
    Ok(report)
}

fn build_changes(
    mur_dir: &Path,
    etype: FleetEntityType,
    manifest: &FleetManifest,
) -> Result<Vec<FleetChange>> {
    match etype {
        FleetEntityType::AgentProfile => build_fleet_profile_changes(mur_dir, manifest),
        FleetEntityType::ModelBinding => {
            let reg_path = mur_dir.join("models.yaml");
            let reg = ModelRegistry::load_from(&reg_path).unwrap_or_default();
            build_fleet_model_changes(&reg, manifest)
        }
        FleetEntityType::Skill => build_fleet_skill_changes(mur_dir, manifest),
    }
}

/// Push local changes and return the new server version, or `None` when there
/// was nothing to push.
pub async fn fleet_push(
    base: &str,
    token: &str,
    mur_dir: &Path,
    etype: FleetEntityType,
    force_local: bool,
) -> Result<Option<i64>> {
    use mur_common::sync_types::{FleetPushRequest, FleetPushResponse};

    let mp = manifest_path(mur_dir, etype);
    let client = reqwest::Client::new();
    let url = format!("{}/api/v1/core/fleet/{}", base, etype.path_segment());

    for attempt in 0..2 {
        // Built again after a conflict: the pull changed files and manifest.
        let mut manifest = load_manifest(&mp);
        conflict::forget_refused(&mut manifest);
        let mut changes = build_changes(mur_dir, etype, &manifest)?;
        if !force_local {
            drop_held(etype, &mut changes, &manifest);
        }
        // The server answers an empty push with a version it does not store.
        if changes.is_empty() {
            return Ok(None);
        }
        let base_version = read_version(mur_dir, etype);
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
        // Before the version: the server sends `version: 0` with a conflict.
        if resp.conflict.unwrap_or(false) {
            if attempt == 0 && !force_local {
                fleet_pull(base, token, mur_dir, etype, Prefer::Neither).await?;
                continue;
            }
            bail!("fleet push failed: the server changed again meanwhile, run the sync again");
        }
        let Some(v) = resp.version.filter(|_| resp.ok) else {
            bail!("fleet push failed: the server did not accept it");
        };
        // Any other step means there are versions not pulled here yet
        // (--force-local skips that check). The next pull has to return them.
        if v == base_version + 1 {
            std::fs::write(version_path(mur_dir, etype), v.to_string())?;
        }
        update_fleet_manifest(&mp, &changes, v)?;
        if etype == FleetEntityType::Skill {
            let mut manifest = load_manifest(&mp);
            for c in &changes {
                update_skill_events_tail(&mut manifest, mur_dir, &c.logical_id);
            }
            let json = serde_json::to_string_pretty(&manifest)?;
            write_atomic(&mp, json.as_bytes())?;
        }
        return Ok(Some(v));
    }
    bail!("fleet push exhausted retries")
}

/// CLI entry point for `mur sync fleet`. Checks Pro entitlement, then
/// pushes and/or pulls each fleet entity type.
pub async fn fleet_sync_cmd(
    direction: DeviceSyncDirection,
    force_local: bool,
    force_remote: bool,
) -> Result<()> {
    if force_remote && matches!(direction, DeviceSyncDirection::Push) {
        bail!("--force-remote downloads the server's version, so it does not work with `push`");
    }
    let prefer = match (force_local, force_remote) {
        (true, _) => Prefer::Local,
        (_, true) => Prefer::Server,
        _ => Prefer::Neither,
    };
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
            let token = &tokens.access_token;
            let r = fleet_pull(&server_url, token, &mur_dir, etype, prefer).await?;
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
            match v {
                Some(v) => eprintln!("  pushed {etype:?} (version {v})"),
                None => eprintln!("  {etype:?}: nothing to push"),
            }
        }
    }
    Ok(())
}

/// Re-export for CLI dispatch.
pub use crate::cmd::sync_cmd::DeviceSyncDirection;

mod model_url;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod device_local_tests;
