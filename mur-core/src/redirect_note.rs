//! Wording for a redirect that a client carrying an API key did not follow.

use reqwest::header::{HeaderMap, LOCATION};
use reqwest::{StatusCode, Url};

/// Explains a redirect answered by `url`, or `None` when the response is not
/// one or names no usable target. The target is shown without credentials,
/// query or fragment: the server chose it, and those parts can hold secrets.
pub(crate) fn refused_redirect(
    status: StatusCode,
    url: &Url,
    headers: &HeaderMap,
) -> Option<String> {
    if !status.is_redirection() {
        return None;
    }
    let mut target = url.join(headers.get(LOCATION)?.to_str().ok()?).ok()?;
    // These fail only for URLs that cannot carry credentials at all.
    let _ = target.set_username("");
    let _ = target.set_password(None);
    target.set_query(None);
    target.set_fragment(None);
    // The target includes the API path each caller appends, so it is not itself
    // a value to paste into the config.
    let advice = if url.scheme() == "https" && target.scheme() != "https" {
        "that address is not encrypted, so do not send an API key to it"
    } else {
        "if you trust that server, update the base URL of the configured \
         endpoint, leaving out the API path"
    };
    Some(format!(
        "redirects to {target}, which MUR did not follow; {advice}"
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
