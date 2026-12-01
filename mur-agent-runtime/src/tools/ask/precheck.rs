//! `ask` pre-send check (Agent Shared Area §4).
//!
//! The answerer replies in a restricted turn that reads files with its OWN
//! policy, so a path the asker quotes that the answerer cannot read is a
//! question that can only come back as "I cannot open that". This catches it
//! before the Ask is posted:
//!
//! - the path exists and the recipient DEFINITELY cannot read it → reject, and
//!   name the shared directory so the model can publish the file and retry;
//! - the path does not exist, cannot be resolved, or the recipient's policy
//!   cannot be loaded → warn and still send. A path merely mentioned in prose
//!   must not block a question, and "unknown" is never reported as "denied".
//!
//! It never copies anything: publishing stays an explicit model action.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

/// Most path candidates evaluated per question: each costs a `stat`, and a
/// question that lists hundreds of paths is not a question about files.
pub(super) const MAX_CANDIDATES: usize = 32;

/// Most refused paths named in one error.
pub(super) const MAX_NAMED: usize = 5;

/// A path starts at the beginning of the text or after whitespace, a quote, a
/// bracket or `=`, and ends at whitespace, a quote, a closing bracket, `,` or
/// `;`. Requiring the lead-in keeps `and/or` and the `//host/x` of a URL out.
static PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:^|[\s"'`(\[{<=])((?:~/|/)[^\s"'`)\]}>,;]+)"#).expect("static regex")
});

/// Absolute and `~/` path candidates in `question`, in order of appearance,
/// deduplicated, trailing sentence punctuation removed. Relative paths are not
/// extracted: they mean nothing in another agent's cwd.
pub(super) fn extract_paths(question: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for cap in PATH_RE.captures_iter(question) {
        let raw = cap[1].trim_end_matches(['.', ':', '!', '?']);
        if raw.len() > 1 && !out.iter().any(|p| p == raw) {
            out.push(raw.to_string());
        }
        if out.len() == MAX_CANDIDATES {
            break;
        }
    }
    out
}

/// What the check decided about one candidate.
enum Verdict {
    Readable,
    /// Exists, and the recipient's policy refuses it.
    Unreadable,
    /// Could not be resolved; the reason is for the warning.
    Unknown(&'static str),
}

fn judge(
    candidate: &str,
    fs: &mur_common::agent::FilesystemEntitlement,
    chain: &crate::sandbox::launch_chain::LaunchChain,
) -> Verdict {
    let resolved = crate::tools::fs_policy::resolve_path(Path::new("/"), candidate);
    let Ok(canonical) = std::fs::canonicalize(&resolved) else {
        return Verdict::Unknown("does not exist");
    };
    if crate::tools::fs_policy::can_read(fs, &canonical, chain) {
        Verdict::Readable
    } else {
        Verdict::Unreadable
    }
}

/// Evaluate every path in `question` against `to`'s own file-tool policy.
///
/// `Ok` carries warnings to pass on (possibly none); `Err` is the message for
/// the model: nothing was sent.
pub(super) fn precheck(
    mur_home: &Path,
    asker: &str,
    to: &str,
    question: &str,
) -> Result<Vec<String>, String> {
    let candidates = extract_paths(question);
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    // `to` becomes a path segment; an invalid name cannot name an agent home.
    if mur_common::agent_name::validate_agent_name(to).is_err() {
        return Ok(Vec::new());
    }
    let to_home = mur_home.join(mur_common::paths::AGENTS).join(to);
    let (fs, chain) = match crate::tools::fs_policy::file_tool_policy_of(&to_home) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(to, error = %e, "ask: recipient policy unavailable; not checking paths");
            return Ok(vec![format!(
                "could not check whether {to} can read the paths in your question: its policy did not load"
            )]);
        }
    };

    let mut refused: Vec<&str> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    for c in &candidates {
        match judge(c, &fs, &chain) {
            Verdict::Readable => {}
            Verdict::Unreadable => refused.push(c),
            Verdict::Unknown(why) => {
                tracing::warn!(to, path = %c, why, "ask: path not checked, sending anyway");
                warnings.push(format!("`{c}` {why}; {to}'s access to it was not checked"));
            }
        }
    }
    if refused.is_empty() {
        return Ok(warnings);
    }
    let shown: Vec<String> = refused
        .iter()
        .take(MAX_NAMED)
        .map(|p| format!("`{p}`"))
        .collect();
    let more = refused.len().saturating_sub(MAX_NAMED);
    let shared = mur_common::paths::agent_shared_dir(mur_home, asker);
    Err(format!(
        "not sent: {to} cannot read {}{}. The shared area is the place for a file another \
         agent must read: write or copy it to {}/<run>/ (every agent can read there), then \
         ask again quoting that absolute path.",
        shown.join(", "),
        if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        },
        shared.display(),
    ))
}
