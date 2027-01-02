//! The parts of a profile that belong to one device.
//!
//! An agent has its own key, id and grants on every device. Replacing them with
//! another device's makes the runtime refuse to start (the entitlement pin no
//! longer matches) and leaves signed channel heads nobody here can extend.

use super::{FleetManifest, hash, profile_logical_id, profile_slug};
use anyhow::{Context, Result};
use mur_common::sync_types::FleetEntity;
use serde_yaml_ng::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// Top-level keys a pull never replaces. All of `entitlements`, not only its
/// paths: it is pinned as a whole, and a grant is approved per device. MCP
/// servers name programs, and pin binaries, installed on this device.
const DEVICE_KEYS: [&str; 5] = ["id", "identity", "entitlements", "transport", "mcp_servers"];

/// Every save stamps it, also one that only changed a device key.
const UPDATED_AT: &str = "updated_at";

/// The runtime expands the template to the agent's directory on this device.
const DEFAULT_SOCKET: &str = "unix://{{agent_home}}/agent.sock";

/// Lists in `entitlements` that grant access to paths.
const PATH_GRANTS: [&[&str]; 4] = [
    &["filesystem", "read"],
    &["filesystem", "write"],
    &["processes", "spawn", "allowed"],
    &["processes", "spawn", "allowed_dirs"],
];

/// Hash of what devices share. Without the device keys, because two devices
/// that agree on the rest would otherwise push at each other forever.
pub(super) fn shared_hash(body: &str) -> Result<String> {
    let mut profile: Value = serde_yaml_ng::from_str(body)?;
    if let Some(map) = profile.as_mapping_mut() {
        for key in DEVICE_KEYS.iter().chain([&UPDATED_AT]) {
            map.remove(*key);
        }
    }
    // Canonical: a merged profile may list its keys in another order.
    Ok(hash(&String::from_utf8(mur_common::jcs::to_jcs_for(
        &profile,
    ))?))
}

/// Whether `recorded` is the hash of `body`, whose [`shared_hash`] is `shared`.
/// Builds up to 2.116.4 recorded a hash of the whole text. Without accepting it,
/// an upgrade would upload every profile, also over edits of other devices.
pub(super) fn is_hash_of(recorded: &str, shared: &str, body: &str) -> bool {
    recorded == shared || recorded == hash(body)
}

/// Replace the hash that came with each pulled profile by its [`shared_hash`],
/// here and in the manifest. An older build may have sent it, and its hash also
/// changes when no shared setting does.
pub(super) fn use_shared_hashes(pulled: &mut [FleetEntity], manifest: &mut FleetManifest) {
    for e in pulled {
        // One that does not parse is reported when it is applied.
        let Some(body) = e.payload.as_deref() else {
            continue;
        };
        let Ok(shared) = shared_hash(body) else {
            continue;
        };
        // Also by its text: 2.116.5 sent unedited profiles again with a new hash.
        if let Some(known) = manifest.get_mut(&e.logical_id)
            && (known.content_hash == e.content_hash
                || is_hash_of(&known.content_hash, &shared, body))
        {
            known.content_hash = shared.clone();
        }
        e.content_hash = shared;
    }
}

/// `pulled` with this device's own values for [`DEVICE_KEYS`].
///
/// With no `local` the agent is new here. It then gets no identity, since the
/// caller adds this device's key, and no path of the other device.
pub(super) fn keep_device_keys(pulled: &str, local: Option<&str>) -> Result<String> {
    let mut profile: Value = serde_yaml_ng::from_str(pulled).context("pulled profile")?;
    let map = profile
        .as_mapping_mut()
        .context("pulled profile is not a mapping")?;
    match local {
        Some(local) => {
            let local: Value = serde_yaml_ng::from_str(local).context("local profile")?;
            let local = local
                .as_mapping()
                .context("local profile is not a mapping")?;
            for key in DEVICE_KEYS {
                match local.get(key) {
                    Some(own) => {
                        map.insert(key.into(), own.clone());
                    }
                    None => {
                        map.remove(key);
                    }
                }
            }
        }
        None => {
            map.remove("identity");
            if let Some(entitlements) = map.get_mut("entitlements") {
                drop_absolute_grants(entitlements);
            }
            let bind = map
                .get_mut("transport")
                .and_then(|t| t.get_mut("socket"))
                .and_then(|s| s.get_mut("bind"));
            if let Some(bind) = bind
                && bind.as_str().is_some_and(|b| b.starts_with("unix:///"))
            {
                *bind = DEFAULT_SOCKET.into();
            }
        }
    }
    Ok(serde_yaml_ng::to_string(&profile)?)
}

/// `body` with `pubkey` as the agent's first key on this device.
pub(super) fn with_own_key(body: &str, pubkey: &str) -> Result<String> {
    let mut profile: Value = serde_yaml_ng::from_str(body)?;
    let map = profile.as_mapping_mut().context("not a mapping")?;
    let identity = mur_common::agent::IdentityConfig {
        pubkey: pubkey.trim().to_string(),
        ..Default::default()
    };
    map.insert("identity".into(), serde_yaml_ng::to_value(identity)?);
    Ok(serde_yaml_ng::to_string(&profile)?)
}

/// Whether `path` is absolute on Unix or on Windows. A profile can come from
/// either, and `Path::is_absolute` only knows the rules of this device.
pub(crate) fn is_absolute_on_any_os(path: &str) -> bool {
    let drive = matches!(path.as_bytes(), [d, b':', b'/' | b'\\', ..] if d.is_ascii_alphabetic());
    drive || path.starts_with(['/', '\\'])
}

fn drop_absolute_grants(entitlements: &mut Value) {
    for path in PATH_GRANTS {
        let list = path
            .iter()
            .try_fold(&mut *entitlements, |value, key| value.get_mut(*key));
        if let Some(Value::Sequence(list)) = list {
            list.retain(|p| !p.as_str().is_some_and(is_absolute_on_any_os));
        }
    }
}

/// The name of the agent that has `id` on this device, unless that is `name`.
/// It was renamed, here or on the device that uploaded it.
fn other_name(mur_dir: &Path, id: &str, name: &str) -> Option<String> {
    let dirs = std::fs::read_dir(mur_dir.join("agents")).ok()?;
    let has_id = |dir: &std::fs::DirEntry| {
        let body = std::fs::read_to_string(dir.path().join("profile.yaml"));
        body.is_ok_and(|body| profile_logical_id(&body).as_deref() == Some(id))
    };
    let names = dirs.flatten().filter(has_id).map(|dir| dir.file_name());
    let names: Vec<_> = names.map(|n| n.to_string_lossy().into_owned()).collect();
    if names.iter().any(|n| n == name) {
        return None;
    }
    names.into_iter().next()
}

/// The id of the agent called `name` on this device.
fn id_at(mur_dir: &Path, name: &str) -> Option<String> {
    let path = mur_dir.join("agents").join(name).join("profile.yaml");
    profile_logical_id(&std::fs::read_to_string(path).ok()?)
}

/// Why the private key under `name` is not one for the agent that a pull writes
/// there. Older builds left keys behind when they renamed an agent.
pub(super) fn foreign_key(mur_dir: &Path, name: &str) -> Option<String> {
    use mur_common::identity::{AgentIdentity, IdentityError, private_key_dir};
    let agents = mur_dir.join("agents");
    let dir = agents.join(name);
    // With a public key of its own, an agent does not accept another one's.
    if dir.join("identity.pub").exists() {
        return None;
    }
    // An agent that is here already may have lost only its public key.
    let is_new = !dir.join("profile.yaml").exists();
    let key = match AgentIdentity::load(&dir) {
        Ok(key) => Some(key.pubkey_text()),
        Err(IdentityError::NotFound) => return None,
        // It may well be the right one, so this must not say to move it away.
        Err(e @ (IdentityError::Denied(_) | IdentityError::Io(_))) if is_new => {
            return Some(format!(
                "cannot tell whose signing key is in {}: {e}. Make it readable for this user, \
                 then sync again",
                private_key_dir(&dir).display()
            ));
        }
        Err(_) => None,
    };
    let has_key = |other: &std::fs::DirEntry| {
        let public = std::fs::read_to_string(other.path().join("identity.pub"));
        public.is_ok_and(|public| Some(public.trim()) == key.as_deref())
    };
    let others = std::fs::read_dir(agents).into_iter().flatten().flatten();
    if let Some(owner) = others.into_iter().find(has_key) {
        let owner = owner.file_name();
        let owner = owner.to_string_lossy();
        return Some(format!(
            "the signing key of `{owner}` is still under the name `{name}`. Run `mur agent rename \
             {owner} {name}` and `mur agent rename {name} {owner}`, then sync again"
        ));
    }
    is_new.then(|| {
        format!(
            "{} has a signing key of an agent that is not here any more. Move that directory \
             away, then sync again",
            private_key_dir(&dir).display()
        )
    })
}

/// Why the pulled `e`, an agent called `name`, does not belong in the directory of
/// that name: this device calls it otherwise, or has another agent there.
pub(super) fn name_clash(mur_dir: &Path, e: &FleetEntity, name: &str) -> Option<String> {
    // `adopt_local_ids` may have given `e` the id of the agent here.
    let sent = e.payload.as_deref().and_then(profile_logical_id);
    let id = sent.as_ref().unwrap_or(&e.logical_id);
    let taken = id_at(mur_dir, name);
    match other_name(mur_dir, id, name) {
        Some(here) if *id == e.logical_id => {
            let first = match taken {
                Some(_) => {
                    format!(", where `{name}` is another agent. Give that one a new name, run")
                }
                None => ". Run".to_string(),
            };
            Some(format!(
                "it is called `{here}` on this device{first} `mur agent rename {here} {name}`, \
                 then sync again"
            ))
        }
        None if taken.is_none_or(|own| own == e.logical_id) => None,
        _ => Some(format!(
            "`{name}` is another agent on this device. Give that one a new name, then sync again"
        )),
    }
}

/// Give each pulled profile the id its agent has on this device, and keep only
/// the newest one per agent.
///
/// Devices that each created an agent of the same name upload it under
/// different ids, but it is one agent to the user and one directory here.
///
/// If the replaced id belongs to an agent that was renamed here, the profile is
/// also kept under that id. Uploading that agent would replace it on the server.
pub(super) fn adopt_local_ids(
    mur_dir: &Path,
    pulled: &mut Vec<FleetEntity>,
    manifest: &mut FleetManifest,
) {
    let name_of = |e: &FleetEntity| e.payload.as_deref().map(profile_slug);
    let named = |e: &FleetEntity| Some((e.logical_id.clone(), name_of(e)?));
    let names: BTreeMap<String, String> = pulled.iter().filter_map(named).collect();
    let mut renamed = Vec::new();
    let mut newest: BTreeMap<String, i64> = BTreeMap::new();
    for e in pulled.iter_mut() {
        let Some(name) = name_of(e) else { continue };
        let version = newest.entry(name.clone()).or_insert(e.version);
        *version = e.version.max(*version);
        let Some(own) = id_at(mur_dir, &name).filter(|own| *own != e.logical_id) else {
            continue;
        };
        // The server knows the agent here under another name, so this is not it.
        if names.get(&own).is_some_and(|known| *known != name) {
            continue;
        }
        let known = if other_name(mur_dir, &e.logical_id, &name).is_some() {
            renamed.push(e.clone());
            manifest.get(&e.logical_id).cloned()
        } else {
            manifest.remove(&e.logical_id)
        };
        // A hold has to follow the id, or nothing would ever release it.
        if known.is_some_and(|m| m.held) {
            manifest.entry(own.clone()).or_default().held = true;
        }
        e.logical_id = own;
    }
    pulled.retain(|e| name_of(e).is_none_or(|name| newest.get(&name) == Some(&e.version)));
    // After that, because they are not compared by their name.
    pulled.extend(renamed);
}
