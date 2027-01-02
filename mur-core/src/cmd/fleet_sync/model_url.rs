//! Model `base_url`s in fleet sync: the credentials in one stay on the device.

use reqwest::Url;

/// `base_url` without its userinfo, query and fragment, or `None` when it is
/// not a URL with a host.
fn endpoint(base_url: &str) -> Option<Url> {
    let mut url = Url::parse(base_url).ok().filter(Url::has_host)?;
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    Some(url)
}

/// `base_url` as it may be uploaded. The whole query goes, because a parameter
/// that holds a key cannot be told from one that does not. `None` when it may
/// hold a credential that cannot be located.
pub(super) fn shareable(base_url: &str) -> Option<String> {
    match endpoint(base_url) {
        // Unchanged text keeps its content hash, so it is not uploaded again.
        Some(url) if Url::parse(base_url).is_ok_and(|own| own == url) => Some(base_url.into()),
        Some(url) => Some(url.into()),
        None => (!base_url.contains(['@', '?', '#'])).then(|| base_url.into()),
    }
}

/// The `base_url` to store for a pulled entry that replaces a local one. The
/// local URL stays while both name the same endpoint: an upload carries no
/// credentials, and one an older build did upload may have been revoked.
pub(super) fn keep_local(pulled: Option<String>, local: Option<&str>) -> Option<String> {
    let endpoint_of = |url: Option<&str>| url.and_then(endpoint);
    match (endpoint_of(pulled.as_deref()), endpoint_of(local)) {
        (Some(theirs), Some(own)) if theirs == own => local.map(str::to_string),
        _ => pulled,
    }
}

/// Whether `new`, which replaces `own`, lacks a login or query of `own`. Those
/// are never uploaded, so no other device has them.
pub(super) fn loses_login(own: Option<&str>, new: Option<&str>) -> bool {
    new != own && own.is_some_and(|url| shareable(url).as_deref() != Some(url))
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;
    use mur_common::model::ModelEntry;

    const OWN: &str = "https://bob:s3cret@gw.example.com:8443/v1?token=t0ken";
    const SHARED: &str = "https://gw.example.com:8443/v1";

    fn entry(base_url: &str) -> ModelEntry {
        ModelEntry {
            provider: "openai".into(),
            model: "m".into(),
            base_url: Some(base_url.into()),
            ..Default::default()
        }
    }

    fn registry(base_url: &str) -> ModelRegistry {
        let mut reg = ModelRegistry::default();
        reg.models.insert("gw".into(), entry(base_url));
        reg
    }

    /// The `base_url` a device holding `local` ends up with after pulling `pulled`.
    fn after_pull(local: &str, pulled: &str) -> Option<String> {
        let mur = tempfile::tempdir().unwrap();
        let path = mur.path().join("models.yaml");
        registry(local).save_to(&path).unwrap();
        let ent = FleetEntity {
            logical_id: "gw".into(),
            content_hash: "h".into(),
            version: 1,
            deleted: false,
            payload: Some(serde_yaml_ng::to_string(&entry(pulled)).unwrap()),
        };
        apply_fleet_pull(mur.path(), FleetEntityType::ModelBinding, &[ent]).unwrap();
        let mut reg = ModelRegistry::load_from(&path).unwrap();
        reg.models.remove("gw").unwrap().base_url
    }

    #[test]
    fn shareable_removes_only_what_can_hold_a_credential() {
        for (url, expected) in [
            (SHARED, Some(SHARED)),
            ("http://localhost:11434", Some("http://localhost:11434")),
            ("localhost:11434/v1", Some("localhost:11434/v1")),
            // An `@` in the path is not userinfo.
            ("https://h/v1/@cf/x", Some("https://h/v1/@cf/x")),
            (OWN, Some(SHARED)),
            ("https://t0ken@h/v1", Some("https://h/v1")),
            ("https://:pw@h/v1", Some("https://h/v1")),
            ("https://h?token=a@b", Some("https://h/")),
            ("https://h/v1#t0ken", Some("https://h/v1")),
            // No host to be found, so nothing says which part is the secret.
            ("bob:s3cret@h/v1", None),
            ("https://bob:p#w@h/v1", None),
            ("h/v1?token=t0ken", None),
        ] {
            assert_eq!(shareable(url).as_deref(), expected, "{url}");
        }
    }

    #[test]
    fn upload_leaves_out_base_url_credentials() {
        let changes = build_fleet_model_changes(&registry(OWN), &BTreeMap::new()).unwrap();
        let payload = changes[0].payload.as_ref().unwrap();
        assert!(!payload.contains("s3cret") && !payload.contains("t0ken"));
        assert!(payload.contains(SHARED));
        assert_eq!(changes[0].content_hash, hash(payload));
    }

    /// What an older build uploaded is replaced once, then left alone.
    #[test]
    fn an_entry_uploaded_with_a_credential_is_uploaded_again() {
        let reg = registry(OWN);
        let manifest_with = |content_hash: String| {
            let entry = FleetManifestEntry {
                content_hash,
                ..Default::default()
            };
            BTreeMap::from([("gw".to_string(), entry)])
        };
        let old = hash(&serde_yaml_ng::to_string(&reg.models["gw"]).unwrap());
        let changes = build_fleet_model_changes(&reg, &manifest_with(old)).unwrap();
        assert_eq!(changes.len(), 1);

        let new = manifest_with(changes[0].content_hash.clone());
        assert!(build_fleet_model_changes(&reg, &new).unwrap().is_empty());
    }

    #[test]
    fn pull_keeps_this_devices_credential_for_the_same_endpoint() {
        assert_eq!(after_pull(OWN, SHARED).as_deref(), Some(OWN));
        // An older build may have uploaded a token that was since revoked.
        let revoked = OWN.replace("s3cret", "revoked");
        assert_eq!(after_pull(OWN, &revoked).as_deref(), Some(OWN));
        let bare = "https://t0ken@h";
        assert_eq!(after_pull(bare, "https://h").as_deref(), Some(bare));
    }

    /// The credential must not follow the entry to another server.
    #[test]
    fn pull_of_a_different_endpoint_replaces_the_local_one() {
        for other in [
            "https://other.example.com/v1",
            "http://gw.example.com:8443/v1",
        ] {
            assert_eq!(after_pull(OWN, other).as_deref(), Some(other));
        }
    }
}
