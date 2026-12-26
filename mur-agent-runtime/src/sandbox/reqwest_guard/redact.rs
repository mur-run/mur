//! Wording for a failed request that leaves out what its URL can hold.

/// `e` with its URL cut down to the origin. reqwest prints the path and query,
/// and either can hold a key.
pub fn error_with_origin(e: &reqwest::Error) -> String {
    let text = e.to_string();
    match e.url() {
        Some(url) => text.replace(url.as_str(), &url.origin().ascii_serialization()),
        None => text,
    }
}

/// The origin of a configured URL, for a message that must say which server
/// it means. Userinfo, path and query are left out: any of them can hold a key.
pub fn url_origin(raw: &str) -> String {
    match reqwest::Url::parse(raw).map(|u| u.origin()) {
        Ok(origin) if origin.is_tuple() => origin.ascii_serialization(),
        Ok(_) => "(URL with an unsupported scheme)".into(),
        Err(_) => "(invalid URL)".into(),
    }
}

/// Longest error reply worth repeating in a message, in characters.
const ERROR_BODY_MAX: usize = 500;

/// How much of a secret must appear before it is masked. A proxy may cut a
/// long URL short, so a leading part counts; anything shorter than this would
/// also match ordinary words.
const MIN_SECRET_PART: usize = 8;

const MASK: &str = "[redacted]";

/// The body of an error reply, safe to log. An error page often repeats the
/// URL it was asked for, so whatever `base_url` holds beyond its origin is
/// masked, and so is each of `secrets`. Masking comes before shortening: the
/// other way round, the cut could leave part of a key that no longer matches.
pub fn error_body(body: &str, base_url: &str, secrets: &[&str]) -> String {
    let masked = mask(body, &secret_forms(base_url, secrets));
    match masked.char_indices().nth(ERROR_BODY_MAX) {
        Some((end, _)) => format!("{}…", &masked[..end]),
        None => masked,
    }
}

/// Every spelling to look for: as written in the URL, and percent-decoded.
fn secret_forms(base_url: &str, secrets: &[&str]) -> Vec<String> {
    let mut forms: Vec<String> = secrets.iter().map(|s| s.to_string()).collect();
    if let Ok(mut url) = reqwest::Url::parse(base_url) {
        // A password is always a secret. The other parts may be ordinary
        // words such as `v1`, so short ones are left readable.
        forms.extend(url.password().map(String::from));
        let mut parts = vec![url.username().to_string()];
        parts.extend(url.path().split('/').map(String::from));
        for pair in url.query().unwrap_or_default().split('&') {
            let value = pair.split_once('=').map_or(pair, |(_, value)| value);
            parts.push(value.to_string());
        }
        parts.retain(|p| p.chars().count() >= MIN_SECRET_PART);
        forms.extend(parts);
        for secret in secrets {
            url.set_query(Some(secret));
            forms.extend(url.query().map(String::from));
        }
    }
    let decoded: Vec<String> = forms.iter().map(|f| percent_decoded(f)).collect();
    forms.extend(decoded);
    forms.retain(|f| !f.is_empty());
    forms.sort();
    forms.dedup();
    forms
}

fn percent_decoded(s: &str) -> String {
    // The form decoder also turns `+` into a space, which only a query means.
    let pair = format!("v={}", s.replace('+', "%2B").replace('&', "%26"));
    url::form_urlencoded::parse(pair.as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

fn mask(body: &str, forms: &[String]) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(c) = rest.chars().next() {
        match forms.iter().filter_map(|f| matched_len(rest, f)).max() {
            Some(len) => {
                out.push_str(MASK);
                rest = &rest[len..];
            }
            None => {
                out.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    out
}

/// Bytes at the start of `text` that are `secret`, or enough of its beginning.
fn matched_len(text: &str, secret: &str) -> Option<usize> {
    let (mut chars, mut bytes) = (0, 0);
    for (a, b) in text.chars().zip(secret.chars()) {
        if a != b {
            break;
        }
        chars += 1;
        bytes += a.len_utf8();
    }
    (bytes == secret.len() || chars >= MIN_SECRET_PART).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "k-must-not-leak";

    #[test]
    fn masks_each_part_of_the_url_that_can_hold_a_key() {
        for base in [
            format!("http://user:{KEY}@gw.test/v1"),
            format!("http://{KEY}@gw.test/v1"),
            format!("http://gw.test/{KEY}/v1"),
            format!("http://gw.test/v1?key={KEY}"),
            format!("http://gw.test/v1?{KEY}"),
        ] {
            let shown = error_body(&format!("bad gateway: {base}/embeddings"), &base, &[]);
            assert!(!shown.contains(KEY), "{base}: {shown}");
            assert!(shown.contains("bad gateway"), "{base}: {shown}");
            assert!(shown.contains("gw.test"), "{base}: {shown}");
        }
    }

    #[test]
    fn a_short_password_is_masked_but_ordinary_path_words_are_not() {
        let shown = error_body("v1: no model; pw abc", "http://u:abc@gw.test/v1", &[]);
        assert_eq!(shown, "v1: no model; pw [redacted]");
    }

    #[test]
    fn masks_a_key_that_the_server_cut_short() {
        let shown = error_body("GET /?token=k-must-no... failed", "http://gw.test", &[KEY]);
        assert_eq!(shown, "GET /?token=[redacted]... failed");
    }

    #[test]
    fn masks_both_the_encoded_and_the_decoded_spelling() {
        let body = "p%40ss+w0rd and p@ss+w0rd";
        let shown = error_body(body, "http://u:p%40ss+w0rd@gw.test", &[]);
        assert_eq!(shown, "[redacted] and [redacted]");
        let shown = error_body("a%20b and a b", "http://gw.test", &["a b"]);
        assert_eq!(shown, "[redacted] and [redacted]");
    }

    #[test]
    fn a_key_across_the_length_limit_is_masked_before_the_cut() {
        for lead in ERROR_BODY_MAX - KEY.len()..=ERROR_BODY_MAX {
            let body = format!("{}{KEY}{}", "é".repeat(lead), "x".repeat(50));
            let shown = error_body(&body, "http://gw.test", &[KEY]);
            assert!(!shown.contains("k-"), "{lead}: {shown}");
            assert_eq!(shown.chars().count(), ERROR_BODY_MAX + 1);
        }
    }

    #[test]
    fn an_empty_secret_or_a_bad_url_changes_nothing() {
        assert_eq!(error_body("no model", "not a url", &[""]), "no model");
    }

    #[test]
    fn a_url_without_an_origin_says_why_without_repeating_it() {
        assert_eq!(url_origin("http://h:port/s3cret"), "(invalid URL)");
        assert_eq!(
            url_origin("user:s3cret@h/v1"),
            "(URL with an unsupported scheme)"
        );
    }
}
