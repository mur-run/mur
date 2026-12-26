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
        _ => "(not a valid http URL)".into(),
    }
}
