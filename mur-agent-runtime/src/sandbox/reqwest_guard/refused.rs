//! Wording for a redirect the client's policy did not follow.

use reqwest::{StatusCode, Url, header::LOCATION};

/// Says that `resp` is a redirect that was not followed, or `None` when it is
/// not a redirect. `error_for_status` lets a 3xx through, so a caller that
/// skips this goes on to parse the redirect's body as the answer.
pub fn refused_redirect(resp: &reqwest::Response) -> Option<String> {
    let location = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok());
    describe(resp.status(), resp.url(), location)
}

/// Only origins are shown: the server chose the target, and its userinfo, path
/// or query can hold a secret.
fn describe(status: StatusCode, from: &Url, location: Option<&str>) -> Option<String> {
    if !status.is_redirection() {
        return None;
    }
    let target = location
        .and_then(|l| from.join(l).ok())
        .map(|u| u.origin())
        .filter(|o| o.is_tuple())
        .map_or_else(
            || "an unnamed location".to_string(),
            |o| o.ascii_serialization(),
        );
    Some(format!(
        "{} answered {status}, redirecting to {target}, which was not followed",
        from.origin().ascii_serialization()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(status: u16, location: Option<&str>) -> Option<String> {
        describe(
            StatusCode::from_u16(status).unwrap(),
            &"https://a.example/t?key=from-secret".parse().unwrap(),
            location,
        )
    }

    #[test]
    fn names_both_origins_and_nothing_that_can_hold_a_secret() {
        let n = note(
            307,
            Some("https://u:pw@b.example:8443/path?sig=s3cret#frag"),
        )
        .unwrap();
        assert_eq!(
            n,
            "https://a.example answered 307 Temporary Redirect, redirecting to \
             https://b.example:8443, which was not followed"
        );
    }

    #[test]
    fn a_missing_or_unusable_target_is_still_a_refusal() {
        for location in [None, Some("http://["), Some("data:text/plain,x")] {
            let n = note(302, location).unwrap();
            assert!(n.contains("an unnamed location"), "{location:?}: {n}");
        }
    }

    #[test]
    fn other_statuses_are_not_redirects() {
        for status in [200, 401, 500] {
            assert_eq!(note(status, Some("https://b.example/")), None);
        }
    }
}
