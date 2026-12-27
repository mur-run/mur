//! Keeps a profile's plaintext secrets on the device that owns them.
//!
//! Profiles are synced as YAML documents, not as `AgentProfile`, so that fields
//! from a newer MUR survive. Anything here that cannot be checked is an error,
//! and the caller then leaves that profile alone.

use anyhow::{Context, Result, bail};
use mur_common::agent::NotificationTarget;
use mur_common::clone_url::{split_clone_url, without_secrets};
use serde_yaml_ng::Value;
use std::collections::BTreeMap;

/// Each add-on that records where it was fetched from, as
/// `(add-on id, fetch_ref)`.
fn addon_fetch_refs(profile: &mut Value) -> impl Iterator<Item = (String, &mut String)> {
    profile
        .get_mut("addons")
        .and_then(|a| a.as_sequence_mut())
        .into_iter()
        .flatten()
        .filter_map(|addon| {
            let id = addon.get("id")?.as_str()?.to_string();
            match addon.get_mut("fetch_ref")? {
                Value::String(fetch_ref) => Some((id, fetch_ref)),
                _ => None,
            }
        })
}

/// Remove the notification targets that hold a plaintext secret and return them
/// per event. Every event is checked, also one this build does not know.
///
/// A target of an unknown kind is an error: it may hold a secret, and a profile
/// that has one does not load in this build.
fn take_device_targets(profile: &mut Value) -> Result<Vec<(String, Vec<Value>)>> {
    let events = match profile.get_mut("notifications") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Mapping(events)) => events,
        Some(_) => bail!("`notifications` is not a mapping"),
    };
    let mut taken = Vec::new();
    for (event, targets) in events.iter_mut() {
        let event = event
            .as_str()
            .context("`notifications` has an event name that is not text")?;
        let targets = match targets {
            Value::Null => continue,
            Value::Sequence(targets) => targets,
            _ => bail!("`notifications.{event}` is not a list"),
        };
        let mut device = Vec::new();
        for target in std::mem::take(targets) {
            // The serde error is left out: it can quote the value.
            let Ok(known) = serde_yaml_ng::from_value::<NotificationTarget>(target.clone()) else {
                bail!("`notifications.{event}` has a target this version of MUR does not know");
            };
            if known.has_plaintext_secret() {
                device.push(target);
            } else {
                targets.push(target);
            }
        }
        if !device.is_empty() {
            taken.push((event.to_string(), device));
        }
    }
    Ok(taken)
}

/// `body` as it may be uploaded, and what was left out of it: credentials in
/// add-on `fetch_ref`s and notification targets that hold a plaintext secret.
pub(super) fn profile_for_upload(body: String) -> Result<(String, Vec<String>)> {
    let mut profile: Value = serde_yaml_ng::from_str(&body)?;
    let mut left_out: Vec<String> = take_device_targets(&mut profile)?
        .into_iter()
        .map(|(event, targets)| format!("{} notifications.{event} target(s)", targets.len()))
        .collect();
    for (id, fetch_ref) in addon_fetch_refs(&mut profile) {
        if let Some(shareable) = without_secrets(fetch_ref) {
            *fetch_ref = shareable;
            left_out.push(format!("credentials in the fetch_ref of add-on {id}"));
        }
    }
    if left_out.is_empty() {
        return Ok((body, left_out));
    }
    Ok((serde_yaml_ng::to_string(&profile)?, left_out))
}

/// A pulled profile as it may be written here, where it replaces `local`.
///
/// Secrets in it came from an older build and may since have been revoked, so
/// they are dropped. This device's own are kept: its secret notification
/// targets, and the `fetch_ref` of each add-on whose source is still the same.
pub(super) fn profile_for_device(pulled: &str, local: Option<&str>) -> Result<String> {
    // No login at all, not even the shared `git@` that `without_secrets` keeps:
    // devices may reach the same repository with different ssh logins.
    let source = |fetch_ref: &str| split_clone_url(fetch_ref).0;
    let original: Value = serde_yaml_ng::from_str(pulled).context("pulled profile")?;
    let mut profile = original.clone();
    let mut local: Value = match local {
        Some(local) => serde_yaml_ng::from_str(local).context("local profile")?,
        None => Value::Null,
    };

    let own_refs: BTreeMap<(String, String), String> = addon_fetch_refs(&mut local)
        .map(|(id, fetch_ref)| ((id, source(fetch_ref)), fetch_ref.clone()))
        .collect();
    for (id, fetch_ref) in addon_fetch_refs(&mut profile) {
        if let Some(own) = own_refs.get(&(id, source(fetch_ref))) {
            *fetch_ref = own.clone();
        } else if let Some(shareable) = without_secrets(fetch_ref) {
            *fetch_ref = shareable;
        }
    }

    take_device_targets(&mut profile).context("pulled profile")?;
    let own_targets = take_device_targets(&mut local).context("local profile")?;
    // Indexing below would panic on anything else.
    if !own_targets.is_empty() && !profile.is_mapping() {
        bail!("pulled profile is not a mapping");
    }
    for (event, own) in own_targets {
        let targets = &mut profile["notifications"][event.as_str()];
        match targets.as_sequence_mut() {
            Some(targets) => targets.extend(own),
            None => *targets = Value::Sequence(own),
        }
    }

    if profile == original {
        return Ok(pulled.to_string());
    }
    Ok(serde_yaml_ng::to_string(&profile)?)
}

#[cfg(test)]
mod tests;
