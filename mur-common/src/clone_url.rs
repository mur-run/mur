//! Git clone URLs that may carry a secret in their userinfo or query.

use crate::AgentProfile;

/// `removed_fields` entry for an add-on `fetch_ref` that lost its secrets.
const FETCH_REF_CREDENTIALS_FIELD: &str = "addons[].fetch_ref[credentials]";

/// `removed_fields` entry for an add-on `fetch_ref` that was a local path.
const FETCH_REF_LOCAL_PATH_FIELD: &str = "addons[].fetch_ref[local path]";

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

/// `url` without its credentials and query, or `None` when it has neither and
/// can be shared as it is. Any ssh login other than [`SHARED_SSH_LOGIN`] counts
/// as a credential: it names a person.
pub fn without_secrets(url: &str) -> Option<String> {
    let (location, userinfo, query) = split_clone_url(url);
    let is_shared_login = userinfo == SHARED_SSH_LOGIN;
    if (userinfo.is_empty() || is_shared_login) && query.is_empty() {
        return None;
    }
    Some(if is_shared_login {
        location.replacen("://", &format!("://{SHARED_SSH_LOGIN}@"), 1)
    } else {
        location
    })
}

/// Whether an add-on source names a place on this machine's disk rather than a
/// URL, an scp-style remote (`git@host:owner/repo`) or `owner/repo` shorthand.
fn is_local_path(source: &str) -> bool {
    let source = source.trim();
    if let Some((scheme, _)) = source.split_once("://") {
        return scheme.eq_ignore_ascii_case("file");
    }
    if source.starts_with(['/', '\\', '.', '~']) {
        return true;
    }
    match source.split_once(':') {
        // A one-letter "host" is a Windows drive.
        Some((host, _)) => host.len() == 1,
        None => source.split('/').count() != 2,
    }
}

/// Make every add-on `fetch_ref` of a profile fit to leave this machine:
/// credentials and queries are removed, and a local path is dropped whole,
/// because it names the exporter's home dir and fetches nothing elsewhere.
/// Returns the `removed_fields` entries to record.
pub fn sanitize_fetch_refs(profile: &mut AgentProfile) -> Vec<String> {
    let (mut credentials, mut local_path) = (false, false);
    for addon in &mut profile.addons {
        let Some(fetch_ref) = addon.fetch_ref.as_deref() else {
            continue;
        };
        if is_local_path(fetch_ref) {
            addon.fetch_ref = None;
            local_path = true;
        } else if let Some(shareable) = without_secrets(fetch_ref) {
            addon.fetch_ref = Some(shareable);
            credentials = true;
        }
    }
    [
        (credentials, FETCH_REF_CREDENTIALS_FIELD),
        (local_path, FETCH_REF_LOCAL_PATH_FIELD),
    ]
    .into_iter()
    .filter(|(removed, _)| *removed)
    .map(|(_, field)| field.to_string())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_secrets_removes_only_what_can_hold_one() {
        for (url, expected) in [
            ("https://host/o/r.git", None),
            ("ssh://git@host/o/r.git", None),
            ("git@host:o/r.git", None),
            ("owner/repo", None),
            ("https://tok@host/o/r.git", Some("https://host/o/r.git")),
            ("https://u:p@ss@host/o/r", Some("https://host/o/r")),
            ("https://host/o/r.git?token=t", Some("https://host/o/r.git")),
            ("https://host/o/r.git#t", Some("https://host/o/r.git")),
            ("ssh://git:pw@host/o/r", Some("ssh://host/o/r")),
            ("ssh://alice@host/o/r", Some("ssh://host/o/r")),
            ("ssh://git@host/o/r?t=1", Some("ssh://git@host/o/r")),
            // An `@` in the path is not userinfo.
            ("https://host/o/r@v1", None),
        ] {
            assert_eq!(without_secrets(url).as_deref(), expected, "{url}");
        }
    }

    #[test]
    fn local_paths_are_told_apart_from_remotes() {
        for path in [
            "/Users/alice/tools",
            "/Users/alice/tools.git",
            "~/tools",
            "./tools",
            "../tools",
            "tools",
            "work/plugins/tools",
            "file:///Users/alice/tools",
            r"C:\Users\alice\tools",
            "C:/Users/alice/tools",
            r"\\server\share",
        ] {
            assert!(is_local_path(path), "{path}");
        }
        for remote in [
            "owner/repo",
            "https://host/o/r",
            "ssh://git@host/o/r",
            "git@host:o/r.git",
        ] {
            assert!(!is_local_path(remote), "{remote}");
        }
    }
}
