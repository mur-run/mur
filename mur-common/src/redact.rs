//! One redaction chokepoint, shared by every writer that puts text on disk.
//!
//! This lived in `mur-agent-runtime::hooks::b0_helpers` and was reachable only
//! from the runtime's own telemetry writer. B0 rule 9 is named "telemetry sink
//! redaction", which reads like a guarantee about everything MUR writes — it
//! was not. The CLI hook pipeline's capture queue
//! (`mur-core::inject::queue`) went to disk unredacted, and on a real install
//! accumulated 934 MB of verbatim command lines including API keys (#979).
//!
//! It sits in `mur-common` because both `mur-agent-runtime` and `mur-core`
//! write text, and neither may depend on the other for it.
//!
//! `mur-common::skill::scan::secrets` DETECTS secrets and reports findings;
//! this module REPLACES them. The two are deliberately separate: a scanner
//! that silently rewrote its input would be a surprising scanner.

pub fn redact_secrets(input: &str) -> std::borrow::Cow<'_, str> {
    // TODO(M1): collapse into mur-common::skill::scan::secrets
    use regex_lite::Regex;
    use std::borrow::Cow;
    use std::sync::OnceLock;

    static REDACT_PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let patterns = REDACT_PATTERNS.get_or_init(|| {
        vec![
            // OpenAI / Anthropic API keys
            (Regex::new(r"\bsk-[a-zA-Z0-9]{20,}\b").unwrap(), "openai_key"),
            (Regex::new(r"\bsk-ant-[a-zA-Z0-9-]{20,}\b").unwrap(), "anthropic_key"),
            // AWS access keys
            (Regex::new(r"\bAKIA[0-9A-Z]{16}\b").unwrap(), "aws_access_key"),
            (Regex::new(r"\baws_secret_access_key\s*[:=]\s*[A-Za-z0-9/+=]{40}\b").unwrap(), "aws_secret_key"),
            // GitHub PAT
            (Regex::new(r"\bghp_[A-Za-z0-9]{36}\b").unwrap(), "github_pat"),
            (Regex::new(r"\bghs_[A-Za-z0-9]{36}\b").unwrap(), "github_app_token"),
            // GCP service account / API key
            (Regex::new(r"\bAIza[0-9A-Za-z_-]{35}\b").unwrap(), "gcp_api_key"),
            // JWT (3 base64url segments separated by dots)
            (Regex::new(r"\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\b").unwrap(), "jwt"),
            // Slack webhook
            (Regex::new(r"\bhooks\.slack\.com/services/T[A-Z0-9]+/B[A-Z0-9]+/[A-Za-z0-9]+\b").unwrap(), "slack_webhook"),
            // Generic .env-style assignment with high-entropy value
            (Regex::new(r"(?i)\b(api_key|api_secret|secret_key|access_token|password|token)\s*[:=]\s*[A-Za-z0-9_\-./+=]{20,}\b").unwrap(), "env_assignment"),
        ]
    });

    let mut out = redact_private_keys(input);
    for (rx, label) in patterns {
        if rx.is_match(&out) {
            let replacement = format!("[REDACTED:{label}]");
            out = Cow::Owned(rx.replace_all(&out, replacement.as_str()).into_owned());
        }
    }
    out
}

/// One private key in a text, as byte offsets.
struct KeySpan {
    start: usize,
    /// Where its `-----BEGIN …-----` line ends.
    head_end: usize,
    end: usize,
}

/// Every private key in `input`: all of it, not just the first line. Without
/// an end line, everything after it may be key. A first line that is followed
/// by neither (`grep '-----BEGIN …-----' f`) goes alone.
///
/// One pass over the begin lines and one over the end lines. A single pattern
/// for both looks for the end again from every begin line, which is quadratic.
fn private_keys(input: &str) -> Vec<KeySpan> {
    use regex_lite::Regex;
    use std::sync::OnceLock;

    static LINES: OnceLock<[Regex; 2]> = OnceLock::new();
    let [begin, end] = LINES.get_or_init(|| {
        ["BEGIN", "END"].map(|w| {
            Regex::new(&format!(
                "-----{w} (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----"
            ))
            .unwrap()
        })
    });

    let mut ends = end.find_iter(input).peekable();
    let mut out: Vec<KeySpan> = Vec::new();
    for head in begin.find_iter(input) {
        if out.last().is_some_and(|k| head.start() < k.end) {
            continue;
        }
        while ends.next_if(|e| e.start() < head.end()).is_some() {}
        let rest = &input[head.end()..];
        let cut_off = rest.starts_with(char::is_whitespace)
            || rest.starts_with("\\n")
            || rest.starts_with("\\r");
        out.push(KeySpan {
            start: head.start(),
            head_end: head.end(),
            end: match ends.peek() {
                Some(e) => e.end(),
                None if cut_off => input.len(),
                None => head.end(),
            },
        });
    }
    out
}

fn redact_private_keys(input: &str) -> std::borrow::Cow<'_, str> {
    let keys = private_keys(input);
    if keys.is_empty() {
        return input.into();
    }
    let mut out = String::new();
    let mut from = 0;
    for k in keys {
        out.push_str(&input[from..k.start]);
        out.push_str("[REDACTED:pem_private_key]");
        from = k.end;
    }
    out.push_str(&input[from..]);
    out.into()
}

/// Does [`redact_secrets`] take out more than a private key's first line? What
/// is between the markers is whatever the writer of the text put there, so
/// where a person decides on that text they must be told.
pub fn hides_key_body(input: &str) -> bool {
    private_keys(input).iter().any(|k| k.end > k.head_end)
}

/// Replace home-directory-style absolute paths with `~/`. Catches
/// macOS `/Users/<user>/`, Linux `/home/<user>/`, and Windows
/// `C:\Users\<user>\` so error messages don't leak the OS user
/// account name in telemetry. Conservative: only the username
/// portion is collapsed; the trailing path is preserved so
/// debugging context survives.
pub fn redact_home_path(input: &str) -> std::borrow::Cow<'_, str> {
    use regex_lite::Regex;
    use std::borrow::Cow;
    use std::sync::OnceLock;

    static RE_UNIX: OnceLock<Regex> = OnceLock::new();
    static RE_MAC: OnceLock<Regex> = OnceLock::new();
    static RE_WIN: OnceLock<Regex> = OnceLock::new();

    let unix = RE_UNIX.get_or_init(|| Regex::new(r"/home/[^/\s]+/").unwrap());
    let mac = RE_MAC.get_or_init(|| Regex::new(r"/Users/[^/\s]+/").unwrap());
    let win = RE_WIN.get_or_init(|| Regex::new(r"(?i)[A-Z]:\\Users\\[^\\\s]+\\").unwrap());

    let mut out: Cow<'_, str> = Cow::Borrowed(input);
    for rx in [unix, mac] {
        if rx.is_match(&out) {
            out = Cow::Owned(rx.replace_all(&out, "~/").into_owned());
        }
    }
    if win.is_match(&out) {
        out = Cow::Owned(win.replace_all(&out, "~\\").into_owned());
    }
    out
}

/// Redact every string leaf of a JSON value in place.
///
/// The shape the telemetry writer already used, moved here so both writers
/// share it. Walking the tree rather than regexing the serialised line is the
/// safe form: a replacement lands inside a JSON string and cannot break the
/// structure around it.
pub fn redact_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => {
            let stage1 = redact_secrets(s);
            let stage2 = redact_home_path(&stage1);
            // Only allocate-and-replace if something actually changed.
            if stage2 != *s {
                *s = stage2.into_owned();
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_value(item);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values_mut() {
                redact_value(v);
            }
        }
        serde_json::Value::Bool(_) | serde_json::Value::Number(_) | serde_json::Value::Null => {}
    }
}

/// Mask credential *fields* whatever the value's length or shape.
///
/// [`redact_secrets`] recognises secrets by their shape (a provider prefix, a
/// JWT, a 20+ char `.env` value). A short password has no shape, so
/// `password=hunter2` passes it untouched. This pass keys on the field name
/// instead: a value attached to a credential-looking key, a `Bearer` token, a
/// credential CLI flag, or URL userinfo is replaced outright.
///
/// Deliberately NOT folded into [`redact_secrets`]: that function feeds every
/// telemetry and capture writer, and key-name masking over-redacts ordinary
/// log text (`tokens: 1200`). Writers whose output is permanent and small —
/// a signed HITL decision label — call both.
pub fn redact_credentials(input: &str) -> std::borrow::Cow<'_, str> {
    use regex_lite::Regex;
    use std::borrow::Cow;
    use std::sync::OnceLock;

    /// Key-name stems that mark a credential field. A stem matches inside a
    /// longer key (`x_api_key`, `GITHUB_TOKEN`), which over-redacts on purpose.
    const STEMS: &str = r"(?:api[_-]?key|token|secret|password|passwd|pwd|sshpass|authorization|private[_-]?key|credentials?|cookie)";

    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        vec![
            // `Bearer abc` / `Basic abc` — before the key rule, so
            // `Authorization: Bearer abc` loses the token, not just "Bearer".
            (
                Regex::new(r"(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]+").unwrap(),
                "$1 [REDACTED]",
            ),
            // `scheme://user:pass@host`
            (
                Regex::new(r"([A-Za-z][A-Za-z0-9+.-]*://)[^/\s@:]+:[^/\s@]*@").unwrap(),
                "${1}[REDACTED]@",
            ),
            // `--password hunter2`, `-token=abc`, and the value on the next
            // line after a `\`
            (
                Regex::new(&format!(r"(?i)(--?[A-Za-z0-9_-]*{STEMS}[A-Za-z0-9_-]*)((?:\s|\\\n)+|=)(?:'[^']*'|\x22(?:[^\x22\\]|\\.)*\x22|\\.|[^\s-])(?:'[^']*'|\x22(?:[^\x22\\]|\\.)*\x22|\\.|\S)*"))
                    .unwrap(),
                "$1$2[REDACTED]",
            ),
            // `mysql -phunter2`: the password has no space before it
            (
                Regex::new(r"(?i)(\b(?:mysql|mariadb|mysqldump|mysqladmin)\b[^|;&\n]*?\s-p)(?:'[^']*'|\x22(?:[^\x22\\]|\\.)*\x22|\\.|[^\s|;&])+")
                    .unwrap(),
                "${1}[REDACTED]",
            ),
            // `sshpass -p hunter2`
            (
                Regex::new(r"(\bsshpass\s+-p\s*)(?:'[^']*'|\x22(?:[^\x22\\]|\\.)*\x22|\\.|\S)+").unwrap(),
                "${1}[REDACTED]",
            ),
            // `password=hunter2`, `"token": "abc"`, `API_KEY: abc`
            (
                Regex::new(&format!(
                    r#"(?i)([A-Za-z0-9_-]*{STEMS}[A-Za-z0-9_-]*["']?\s*[:=]\s*)("[^"]*"|'[^']*'|[^\s,;&]+)"#
                ))
                .unwrap(),
                "${1}[REDACTED]",
            ),
        ]
    });

    let mut out: Cow<'_, str> = Cow::Borrowed(input);
    for (rx, rep) in patterns {
        if rx.is_match(&out) {
            out = Cow::Owned(rx.replace_all(&out, *rep).into_owned());
        }
    }
    out
}

#[cfg(test)]
mod private_key_tests {
    use super::{hides_key_body, redact_secrets};

    #[test]
    fn all_of_a_private_key_is_masked() {
        const M: &str = "[REDACTED:pem_private_key]";
        for kind in ["", "RSA ", "OPENSSH ", "ENCRYPTED "] {
            let key = format!(
                "-----BEGIN {kind}PRIVATE KEY-----\nMIIEbody\nxyz=\n-----END {kind}PRIVATE KEY-----"
            );
            assert_eq!(
                redact_secrets(&format!("a '{key}' b")),
                format!("a '{M}' b")
            );
            let escaped = key.replace('\n', "\\n");
            assert_eq!(
                redact_secrets(&format!("a {escaped} b")),
                format!("a {M} b")
            );
        }
        // Two keys are two matches, and what is between them stays.
        let one = "-----BEGIN PRIVATE KEY-----\nk\n-----END PRIVATE KEY-----";
        assert_eq!(
            redact_secrets(&format!("{one} mid {one}")),
            format!("{M} mid {M}")
        );
        // Cut before its end line.
        for nl in ["\n", "\r\n", "\\n"] {
            let cut = format!("x -----BEGIN RSA PRIVATE KEY-----{nl}MIIEbody{nl}more");
            assert_eq!(redact_secrets(&cut), format!("x {M}"));
        }
        // Only the words, no key.
        assert_eq!(
            redact_secrets("grep '-----BEGIN PRIVATE KEY-----' f; ls"),
            format!("grep '{M}' f; ls")
        );
    }

    #[test]
    fn hidden_text_between_the_markers_is_reported() {
        const B: &str = "-----BEGIN PRIVATE KEY-----";
        const E: &str = "-----END PRIVATE KEY-----";
        for (text, hides) in [
            (format!("rm \"{B}\" /srv/data \"{E}\""), true),
            (format!("rm {B} /srv/data"), true),
            (format!("grep '{B}' f"), false),
            (format!("{E} ls"), false),
        ] {
            assert_eq!(hides_key_body(&text), hides, "{text}");
        }
        // An end line belongs to the key before it, never to a later one.
        assert_eq!(
            redact_secrets(&format!("{E} a '{B}' b")),
            format!("{E} a '[REDACTED:pem_private_key]' b")
        );
    }

    /// Each begin line used to search the whole rest for an end line. At this
    /// size that takes minutes; one pass takes well under a second.
    #[test]
    fn many_begin_lines_take_one_pass() {
        const N: usize = 40_000;
        const LIMIT: std::time::Duration = std::time::Duration::from_secs(30);
        let start = std::time::Instant::now();
        let text = "-----BEGIN PRIVATE KEY-----'".repeat(N);
        let out = redact_secrets(&text);
        assert_eq!(out.matches("[REDACTED:pem_private_key]").count(), N);
        assert!(start.elapsed() < LIMIT, "{:?}", start.elapsed());
    }
}

#[cfg(test)]
mod credential_tests {
    use super::redact_credentials;

    #[track_caller]
    fn masked(input: &str, secret: &str) {
        let out = redact_credentials(input);
        assert!(!out.contains(secret), "{secret:?} leaked: {out:?}");
        assert!(out.contains("[REDACTED]"), "nothing masked: {out:?}");
    }

    #[test]
    fn short_values_on_credential_keys_are_masked() {
        masked("password=hunter2", "hunter2");
        masked("PWD: x1", "x1");
        masked("token: abc", "abc");
        masked(r#"{"api_key": "k9"}"#, "k9");
        masked("export GITHUB_TOKEN='s3 cr3t'", "s3 cr3t");
        masked("db_password = pa55;", "pa55");
    }

    #[test]
    fn auth_headers_and_flags_are_masked() {
        masked("curl -H 'Authorization: Bearer abc.def'", "abc.def");
        masked("Authorization: Basic dXNlcjpwYXNz", "dXNlcjpwYXNz");
        masked("mysql --password hunter2 db", "hunter2");
        masked("tool -api-key=zz9", "zz9");
        masked("mysql -u root -phunter2 db", "hunter2");
        masked("mysqldump -phunter2 db > f", "hunter2");
        masked("sshpass -p x9 ssh h", "x9");
        masked("mysql -p'hunter2' db", "hunter2");
        masked("mysql -u r -p\"a hunter2\" db", "hunter2");
        masked("mysql -pab'c hunter2' db", "hunter2");
        masked("mysql -p'hunter2", "hunter2");
        masked("sshpass -p'a hunter2' ssh h", "hunter2");
        masked("tool --password 'a hunter2'", "hunter2");
        masked(r"mysql -p'a'\''b hunter2' db", "hunter2");
        masked(r#"mysql -p"a\"b hunter2" db"#, "hunter2");
        masked("SSHPASS=hunter2 sshpass -e ssh h", "hunter2");
    }

    #[test]
    fn url_userinfo_is_masked() {
        masked("git clone https://bob:pa55@example.com/r.git", "pa55");
        masked("postgres://admin:hunter2@db:5432/x", "hunter2");
    }

    #[test]
    fn ordinary_text_is_borrowed() {
        for s in [
            "cargo test -p mur-core",
            "~/proj/Cargo.toml",
            "https://example.com/a",
        ] {
            assert!(
                matches!(redact_credentials(s), std::borrow::Cow::Borrowed(_)),
                "{s}"
            );
        }
    }
}
