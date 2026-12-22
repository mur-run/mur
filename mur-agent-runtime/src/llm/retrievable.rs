//! `x-mur-retrievable` on one request (#2951).
//!
//! The client carries a conservative default from build time
//! (`client_builder::agent_attribution_headers`): only a route that works
//! from every cwd counts there. The runner knows the turn's cwd and PATH, so
//! it puts its own answer on the request ([`super::LlmRequest::retrievable`])
//! and this module writes it onto the wire, where it replaces the default —
//! reqwest only fills a default header the request did not set.

use mur_compress::store_path::{RETRIEVABLE_HEADER, RETRIEVABLE_NO, RETRIEVABLE_YES};

/// The header value for `retrievable`.
pub(crate) fn header_value(retrievable: bool) -> &'static str {
    if retrievable {
        RETRIEVABLE_YES
    } else {
        RETRIEVABLE_NO
    }
}

/// Stamp this turn's answer onto a request to `base_url`. Only a loopback
/// endpoint (the model gateway) hears it; a remote provider has no use for
/// it, and `None` (no turn context) leaves the client's default in place.
pub(crate) fn tag(
    rb: reqwest::RequestBuilder,
    base_url: &str,
    retrievable: Option<bool>,
) -> reqwest::RequestBuilder {
    match retrievable {
        Some(r) if super::loopback::is_loopback_base_url(base_url) => {
            rb.header(RETRIEVABLE_HEADER, header_value(r))
        }
        _ => rb,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(base: &str, retrievable: Option<bool>) -> Option<String> {
        let rb = reqwest::Client::new().post(format!("{base}/v1/messages"));
        let req = tag(rb, base, retrievable).build().unwrap();
        req.headers()
            .get(RETRIEVABLE_HEADER)
            .map(|v| v.to_str().unwrap().to_owned())
    }

    #[test]
    fn a_loopback_request_carries_the_turns_answer() {
        let base = "http://127.0.0.1:8088";
        assert_eq!(sent(base, Some(true)).as_deref(), Some(RETRIEVABLE_YES));
        assert_eq!(sent(base, Some(false)).as_deref(), Some(RETRIEVABLE_NO));
        assert_eq!(sent(base, None), None, "no turn context: client default");
    }

    #[test]
    fn a_remote_provider_never_hears_it() {
        assert_eq!(sent("https://api.anthropic.com", Some(false)), None);
    }
}
