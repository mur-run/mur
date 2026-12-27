//! Git clone URLs that may carry a secret in their userinfo or query.

use crate::AgentProfile;

/// `removed_fields` entry for an add-on `fetch_ref` that lost its secrets.
const FETCH_REF_REMOVED_FIELD: &str = "addons[].fetch_ref[credentials]";

/// The login every ssh remote shares. It is not a credential, and an ssh
/// remote cannot be fetched without it.
pub const SHARED_SSH_LOGIN: &str = "git";

/// `url` split into the part that is safe to show, its userinfo and its query.
/// The last two can hold a token. Anything without a scheme (a local path,
/// `git@host:owner/repo`) is returned whole.
pub fn split_clone_url(url: &str) -> (String, &str, &str) {
    let Some((scheme, rest)) = url.split_once("://") else {
        return (url.to_string(), "", "");
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (userinfo, rest) = match rest[..authority_end].rfind('@') {
        Some(at) => (&rest[..at], &rest[at + 1..]),
        None => ("", rest),
    };
    let (location, query) = rest.split_at(rest.find(['?', '#']).unwrap_or(rest.len()));
    (format!("{scheme}://{location}"), userinfo, query)
}

/// Remove credentials and queries from every add-on `fetch_ref` of a profile
/// that is about to leave this machine. Returns the `removed_fields` entry to
/// record, or `None` when nothing was removed.
pub fn strip_fetch_ref_secrets(profile: &mut AgentProfile) -> Option<String> {
    let mut stripped = false;
    for fetch_ref in profile
        .addons
        .iter_mut()
        .filter_map(|a| a.fetch_ref.as_mut())
    {
        let (location, userinfo, query) = split_clone_url(fetch_ref);
        let has_credentials = !userinfo.is_empty() && userinfo != SHARED_SSH_LOGIN;
        if !has_credentials && query.is_empty() {
            continue;
        }
        let shareable = if userinfo == SHARED_SSH_LOGIN {
            location.replacen("://", &format!("://{SHARED_SSH_LOGIN}@"), 1)
        } else {
            location
        };
        *fetch_ref = shareable;
        stripped = true;
    }
    stripped.then(|| FETCH_REF_REMOVED_FIELD.to_string())
}
