//! `x-mur-retrievable` on one request (#2951).
//!
//! The runner knows the turn's tools, cwd and PATH, so it puts its answer on
//! the request ([`super::LlmRequest::retrievable`]) and this module writes it
//! onto the wire. A request without an answer says `0`: a wrong `0` only
//! costs compression, a wrong `1` strands output behind a hash.

use mur_compress::store_path::{RETRIEVABLE_HEADER, RETRIEVABLE_NO, RETRIEVABLE_YES};

/// Stamp the answer onto a request to `base_url`, the endpoint really dialled.
/// Only a loopback endpoint (the model gateway) hears it; a remote provider
/// has no use for it.
pub(crate) fn tag(
    rb: reqwest::RequestBuilder,
    base_url: &str,
    retrievable: Option<bool>,
) -> reqwest::RequestBuilder {
    if !super::loopback::is_loopback_base_url(base_url) {
        return rb;
    }
    let value = if retrievable.unwrap_or(false) {
        RETRIEVABLE_YES
    } else {
        RETRIEVABLE_NO
    };
    rb.header(RETRIEVABLE_HEADER, value)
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
        assert_eq!(
            sent(base, None).as_deref(),
            Some(RETRIEVABLE_NO),
            "no answer"
        );
    }

    #[test]
    fn a_remote_provider_never_hears_it() {
        for turn in [Some(true), Some(false), None] {
            assert_eq!(sent("https://api.anthropic.com", turn), None, "{turn:?}");
        }
    }
}
