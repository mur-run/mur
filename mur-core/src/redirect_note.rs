//! Wording for a redirect that a client carrying an API key did not follow.

use reqwest::header::{HeaderMap, LOCATION};
use reqwest::{StatusCode, Url};

/// A path segment this long may be a key. Shorter ones, such as `v1`, stay
/// visible because a missing one is a common misconfiguration.
const MIN_HIDDEN_SEGMENT_CHARS: usize = 8;

/// Long segments that MUR's own API calls end in, so they are never keys.
/// Shown so that a reader can tell the API path from the base URL.
const API_ROUTE_SEGMENTS: [&str; 3] = ["messages", "completions", "embeddings"];

/// The path of `url` with every segment that may be a key replaced by `…`,
/// and without a trailing slash.
pub(crate) fn shown_path(url: &Url) -> String {
    let segments = url.path().split('/').filter(|s| !s.is_empty());
    segments
        .map(|s| {
            let hidden =
                s.chars().count() >= MIN_HIDDEN_SEGMENT_CHARS && !API_ROUTE_SEGMENTS.contains(&s);
            format!("/{}", if hidden { "…" } else { s })
        })
        .collect()
}

/// Explains a redirect answered by `url`, or `None` when the response is not
/// one or names no usable target. The target is shown without credentials,
/// query, fragment or long path segments: a server often repeats the path it
/// was asked for, and any of those parts can hold secrets.
pub(crate) fn refused_redirect(
    status: StatusCode,
    url: &Url,
    headers: &HeaderMap,
) -> Option<String> {
    if !status.is_redirection() {
        return None;
    }
    let target = url.join(headers.get(LOCATION)?.to_str().ok()?).ok()?;
    let origin = target.origin();
    let shown = if origin.is_tuple() {
        format!("{}{}", origin.ascii_serialization(), shown_path(&target))
    } else {
        "an address with an unsupported scheme".to_string()
    };
    // The target includes the API path each caller appends, so it is not itself
    // a value to paste into the config.
    let advice = if url.scheme() == "https" && target.scheme() != "https" {
        "that address is not encrypted, so do not send an API key to it"
    } else {
        "if you trust that server, update the base URL of the configured \
         endpoint, leaving out the API path"
    };
    Some(format!(
        "redirects to {shown}, which MUR did not follow; {advice}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(status: u16, location: Option<&str>) -> Option<String> {
        let mut headers = HeaderMap::new();
        if let Some(l) = location {
            headers.insert(LOCATION, l.parse().unwrap());
        }
        refused_redirect(
            StatusCode::from_u16(status).unwrap(),
            &"https://a.example/v1/models".parse().unwrap(),
            &headers,
        )
    }

    #[test]
    fn names_the_target_without_its_secrets() {
        let n = note(307, Some("https://u:pw@b.example/v1?sig=s3cret#frag")).unwrap();
        assert!(n.contains("https://b.example/v1,"), "{n}");
        for secret in ["u:", "pw", "s3cret", "frag"] {
            assert!(!n.contains(secret), "{secret} leaked: {n}");
        }
    }

    #[test]
    fn hides_a_key_in_the_target_path() {
        let n = note(308, Some("https://b.example/path-s3cret/v1/models")).unwrap();
        assert!(n.contains("https://b.example/…/v1/models,"), "{n}");
        assert!(!n.contains("s3cret"), "{n}");
    }

    #[test]
    fn shows_nothing_of_a_target_without_a_host() {
        let n = note(302, Some("u:pw@h/v1")).unwrap();
        assert!(n.contains("unsupported scheme"), "{n}");
        assert!(!n.contains("pw"), "{n}");
    }

    #[test]
    fn does_not_suggest_moving_to_an_unencrypted_target() {
        let n = note(307, Some("http://b.example/v1")).unwrap();
        assert!(n.contains("not encrypted"), "{n}");
        assert!(!n.contains("update the base URL"), "{n}");
        let n = note(307, Some("https://b.example/v1")).unwrap();
        assert!(n.contains("update the base URL"), "{n}");
    }

    #[test]
    fn resolves_a_relative_target() {
        let n = note(302, Some("/moved")).unwrap();
        assert!(n.contains("https://a.example/moved,"), "{n}");
    }

    #[test]
    fn is_silent_when_there_is_no_redirect_to_name() {
        assert_eq!(note(404, Some("https://b.example/")), None);
        assert_eq!(note(304, None), None);
    }
}
