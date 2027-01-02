//! Fleet-sync (Pro) — manifest management, change builders, apply, push/pull.
//! See spec: `docs/superpowers/specs/2026-05-29-fleet-sync-pro-design.md`.

use crate::store::user_files;
use anyhow::{Context, Result, bail};
use mur_common::model::ModelRegistry;
use mur_common::sync_types::{FleetChange, FleetEntity, FleetEntityType};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod apply;
pub use apply::{ApplyReport, apply_fleet_pull};
mod conflict;
pub use conflict::{Hold, Prefer, Skipped};
pub(crate) mod device_local;
mod profile_secrets;
use profile_secrets::profile_for_upload;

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
    /// Why it is held.
    #[serde(default)]
    pub hold: Hold,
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
                    "  ⚠ model {key}: not synced, its base_url cannot be checked for credentials. \
                     Correct the URL to sync it"
                );
                continue;
            };
            removed = *base_url != shareable;
            *base_url = shareable;
        }
        let body = serde_yaml_ng::to_string(&entry)?;
        let ch = hash(&body);
        // A held one counts as changed, so that --force-local can settle it.
        if manifest
            .get(key)
            .is_none_or(|m| m.held || m.content_hash != ch)
        {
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
        if hash_match && tail_match && !stored.is_some_and(|m| m.held) {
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

fn profile_slug(body: &str) -> String {
    let Some(name) = body.lines().find_map(|line| line.strip_prefix("name:")) else {
        return "unknown".into();
    };
    // YAML has to quote some names, such as `123`.
    serde_yaml_ng::from_str(name).unwrap_or_else(|_| name.trim().to_string())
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

// ── Push / Pull flow ────────────────────────────────────────────────

fn version_path(mur_dir: &Path, etype: FleetEntityType) -> PathBuf {
    mur_dir.join(format!(".fleet_version_{}", etype.path_segment()))
}

/// 0 on a device that never synced, `None` when the file is damaged.
fn read_version(mur_dir: &Path, etype: FleetEntityType) -> Option<i64> {
    match read_if_exists(&version_path(mur_dir, etype)) {
        Ok(None) => Some(0),
        Ok(Some(text)) => text.trim().parse().ok(),
        Err(_) => None,
    }
}

fn manifest_path(mur_dir: &Path, etype: FleetEntityType) -> PathBuf {
    mur_dir.join(format!(".fleet_manifest_{}.json", etype.path_segment()))
}

/// The manifest, and the version up to which this device has pulled.
///
/// A lost or damaged manifest no longer says what is held, and a push would
/// overwrite that unseen. So this device then starts over from version 0, where
/// the server refuses a push until a pull has compared everything again.
/// `force_local` skips that check, so it is an error until then. Nothing is
/// written here: after a pull that fails, this must not look like a device that
/// never synced.
fn load_state(
    mur_dir: &Path,
    etype: FleetEntityType,
    force_local: bool,
) -> Result<(FleetManifest, i64)> {
    let path = manifest_path(mur_dir, etype);
    let version = read_version(mur_dir, etype);
    let manifest = match read_if_exists(&path) {
        Ok(None) if version == Some(0) => Some(FleetManifest::new()),
        Ok(Some(text)) => serde_json::from_str(&text).ok(),
        // Builds before 2.116.2 did not write one on a pull either.
        Ok(None) | Err(_) => None,
    };
    if let Some(manifest) = manifest {
        return Ok((manifest, version.unwrap_or(0)));
    }
    if force_local {
        bail!(
            "{} is missing or damaged, so nothing shows which versions on this device are old \
             ones. Run `mur sync fleet` first, which lists what differs. --force-local works \
             after that",
            path.display()
        );
    }
    eprintln!(
        "  ⚠ {} is missing or damaged, so everything is compared with the server again",
        path.display()
    );
    Ok((FleetManifest::new(), 0))
}

/// How many entities have a version on the server that is not on this device.
fn count_held(mur_dir: &Path, etype: FleetEntityType) -> usize {
    let manifest = load_manifest(&manifest_path(mur_dir, etype));
    manifest.values().filter(|m| m.held).count()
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
fn update_held(manifest: &mut FleetManifest, ents: &[FleetEntity], skipped: &[Skipped]) {
    for e in ents {
        let hold = skipped.iter().find(|s| s.id == e.logical_id);
        let hold = hold.map(|s| s.hold);
        let new = (hold.is_some(), hold.unwrap_or_default());
        let old = manifest.get(&e.logical_id).map(|m| (m.held, m.hold));
        if new != old.unwrap_or_default() {
            let entry = manifest.entry(e.logical_id.clone()).or_default();
            (entry.held, entry.hold) = new;
        }
    }
}

/// Release the holds on ids that a full pull does not return. Such an agent was
/// held under the id it has here, and has since been removed, renamed or made
/// again. Returns whether there was one.
fn release_gone(manifest: &mut FleetManifest, all: &[FleetEntity]) -> bool {
    let before = manifest.len();
    manifest.retain(|id, m| !m.held || all.iter().any(|e| e.logical_id == *id));
    manifest.len() != before
}

/// Why not even --force-local uploads `c`. It is there to keep the edits that the
/// user was asked about. So it must not replace a newer version with an old one,
/// nor an agent that only has another name.
fn never_uploaded(m: &FleetManifestEntry, c: &FleetChange) -> Option<&'static str> {
    let body = c.payload.as_deref().unwrap_or_default();
    match m.hold {
        Hold::Renamed => Some("it has another name on the server"),
        Hold::Failed if m.content_hash.is_empty() => Some(
            "the server's version could not be downloaded and may be newer. Solve what the \
                 download reported, then sync again",
        ),
        Hold::Failed if device_local::is_hash_of(&m.content_hash, &c.content_hash, body) => {
            Some("it was not edited here and the server has a newer version")
        }
        Hold::Failed | Hold::Choice => None,
    }
}

/// Leave out what is held, except what `force_local` settles.
fn drop_held(
    etype: FleetEntityType,
    changes: &mut Vec<FleetChange>,
    manifest: &FleetManifest,
    force_local: bool,
) {
    changes.retain(|c| {
        let Some(m) = manifest.get(&c.logical_id).filter(|m| m.held) else {
            return true;
        };
        let why = match never_uploaded(m, c) {
            Some(why) => why,
            None if force_local => return true,
            None => {
                "the server has a version that is not on this device (--force-local replaces it)"
            }
        };
        let label = conflict::label(etype, &c.logical_id, c.payload.as_deref());
        eprintln!("  ⚠ {label}: not uploaded, {why}");
        false
    });
}

/// A sync holds a lock, so one that waits forever for the server would block all
/// later ones. Long enough for a first upload on a slow line.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 300 });

fn http_client() -> Result<reqwest::Client> {
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT);
    Ok(client.build()?)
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
    Ok(http_client()?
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
    let (mut manifest, mut stored) = load_state(mur_dir, etype, prefer == Prefer::Local)?;
    let mut since = pull_since(&manifest, stored);
    let mut resp = fetch_since(base, token, etype, since).await?;
    if resp.version < stored {
        // An older build counted empty pushes as versions, so this device may
        // have passed over some that it never pulled.
        (stored, since) = (0, 0);
        resp = fetch_since(base, token, etype, since).await?;
    }
    if etype == FleetEntityType::AgentProfile {
        device_local::use_shared_hashes(&mut resp.entities, &mut manifest);
        device_local::adopt_local_ids(mur_dir, &mut resp.entities, &mut manifest);
    }
    if since == 0 && release_gone(&mut manifest, &resp.entities) {
        // What it clashed with was passed over and is still not here.
        stored = 0;
    }
    if since != stored {
        retain_unapplied(&mut resp.entities, &manifest, stored);
    }
    conflict::drop_known(etype, &mut resp.entities, &manifest);
    conflict::forget_refused(&mut manifest);
    let resolver = conflict::Resolver {
        mur_dir,
        etype,
        manifest: &manifest,
        prefer,
    };
    let report = apply::apply_pulled(&resp.entities, &resolver)?;
    conflict::print_report(etype, &resp.entities, &report, prefer);
    // Before the version: once that advances, only the hold brings these back.
    update_held(&mut manifest, &resp.entities, &report.skipped);
    conflict::record_pulled(&mut manifest, &resp.entities, &report.skipped);
    write_atomic(&mp, serde_json::to_string_pretty(&manifest)?.as_bytes())?;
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
            let reg = ModelRegistry::load_from(&reg_path)
                .with_context(|| format!("read {}", reg_path.display()))?;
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
    let client = http_client()?;
    let url = format!("{}/api/v1/core/fleet/{}", base, etype.path_segment());

    for attempt in 0..2 {
        // Built again after a conflict: the pull changed files and manifest.
        let (mut manifest, base_version) = load_state(mur_dir, etype, force_local)?;
        conflict::forget_refused(&mut manifest);
        let mut changes = build_changes(mur_dir, etype, &manifest)?;
        drop_held(etype, &mut changes, &manifest, force_local);
        // The server answers an empty push with a version it does not store.
        if changes.is_empty() {
            return Ok(None);
        }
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

/// Held during a sync, because two at once would mix up what they record.
const LOCK_FILE: &str = "fleet-sync.lock";

/// CLI entry point for `mur sync fleet`. Checks Pro entitlement, then
/// pushes and/or pulls each fleet entity type. An error when the server has a
/// version that is not on this device, so that a script does not take that for
/// success.
pub async fn fleet_sync_cmd(
    direction: DeviceSyncDirection,
    force_local: bool,
    force_remote: bool,
) -> Result<()> {
    if force_remote && matches!(direction, DeviceSyncDirection::Push) {
        bail!("--force-remote downloads the server's version, so it does not work with `push`");
    }
    if force_local && matches!(direction, DeviceSyncDirection::Pull) {
        bail!("--force-local uploads this device's version, so it does not work with `pull`");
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
    let _lock = user_files::lock(&mur_dir.join(LOCK_FILE), || {
        eprintln!("waiting for another `mur sync fleet` to finish…");
    })?;
    let mut not_synced = 0;
    use mur_common::sync_types::FleetEntityType::*;
    for etype in [AgentProfile, ModelBinding, Skill] {
        // A held agent can have been removed, renamed or made again since. Only a
        // pull can tell what the server's version clashes with now. Nor does this
        // device know of an agent renamed elsewhere, which a forced push would
        // replace: the server does not check that one.
        let push_only = matches!(direction, DeviceSyncDirection::Push);
        if !push_only || force_local || count_held(&mur_dir, etype) > 0 {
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
                None if count_held(&mur_dir, etype) > 0 => {}
                None => eprintln!("  {etype:?}: nothing to push"),
            }
        }
        not_synced += count_held(&mur_dir, etype);
    }
    if not_synced > 0 {
        bail!("{not_synced} not synced, see the lines with ⚠");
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
