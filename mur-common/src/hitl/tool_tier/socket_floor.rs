//! R2e (approval-friction spec 2026-12-15, §4.7): a floor for lines that may
//! open a raw socket through bash's `/dev/tcp` and `/dev/udp` redirections.
//!
//! `tokens` cuts a path to its last component, so `/dev/tcp/1.2.3.4/80`
//! became `80` and `cat f > /dev/tcp/1.2.3.4/80` tiered `Write`. This floor
//! reads the raw text instead, heredoc bodies and quoted strings included,
//! and only ever raises. It matches when:
//!
//! 1. the command contains `/dev/tcp/` or `/dev/udp/`, in lower case; or
//! 2. a redirect target, with quotes and backslashes removed and in lower
//!    case, starts with `/` and either contains one of those, or holds an
//!    expansion (`$`, a backtick, a glob or brace character) and the text
//!    before it starts with `/dev/` or is a prefix of it.
//!
//! A target is the word after any `<` or `>`, past any `<`, `>`, `&` or `|`
//! that follows it, read up to whitespace or one of `;|&()<>`. A run of
//! operators is one redirection and yields one target. Text that is not a
//! redirect can match too; each such match costs one ask.
//!
//! Both checks run after every backslash-newline is removed, as bash removes
//! it before splitting words: `cat </dev/t\⏎cp/h/80` opens `/dev/tcp/h/80`.
//!
//! ## What it does not cover
//!
//! - A target that starts with an expansion (`> $x`, `> $'\x2fdev…'`,
//!   `> $(…)`). Raising those would make `cmd > $TMPDIR/out` ask.
//! - Sockets an interpreter opens through its own library
//!   (`python3 -c 'import socket…'`).
//!
//! This is a deny-list rule, not the boundary; the network entitlement is.

/// What a raised call's record names as its trigger.
pub(super) const TRIGGER: &str = "/dev/tcp";

/// Socket paths bash opens itself in a redirection.
const SOCKET_PATHS: &[&str] = &["/dev/tcp/", "/dev/udp/"];

/// The directory both socket paths live in.
const DEV_DIR: &str = "/dev/";

/// Characters that start a redirection.
const REDIRECT_OPS: &[char] = &['<', '>'];

/// Characters that may follow a redirection operator (`<>`, `>>`, `>&`, `>|`).
const OP_TAIL: &[char] = &['<', '>', '&', '|'];

/// Characters that end a target word.
const WORD_END: &[char] = &[';', '|', '&', '(', ')', '<', '>'];

/// Characters that start an expansion inside a target.
const EXPANSION: &[char] = &['$', '`', '*', '?', '[', '{'];

/// A line continuation: bash deletes it outright, outside single quotes.
/// Deleting it inside single quotes too only ever adds a match.
const LINE_CONTINUATION: &str = "\\\n";

/// Characters removed from a target before it is compared.
const QUOTING: &[char] = &['"', '\'', '\\'];

/// May `cmd` open a raw socket? Raise-only: a `true` costs one ask.
pub(super) fn opens_raw_socket(cmd: &str) -> bool {
    let lower = cmd.replace(LINE_CONTINUATION, "").to_ascii_lowercase();
    SOCKET_PATHS.iter().any(|p| lower.contains(p))
        || redirect_targets(&lower)
            .iter()
            .map(String::as_str)
            .any(may_be_socket)
}

/// Every redirect target in `cmd`, quotes and backslashes removed.
fn redirect_targets(cmd: &str) -> Vec<String> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !REDIRECT_OPS.contains(&chars[i]) {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < chars.len() && OP_TAIL.contains(&chars[j]) {
            j += 1;
        }
        // The whole run is one operator: the next scan starts past it, so
        // each character is visited once.
        i = j;
        while j < chars.len() && chars[j].is_whitespace() {
            j += 1;
        }
        let word: String = chars[j..]
            .iter()
            .copied()
            .take_while(|c| !c.is_whitespace() && !WORD_END.contains(c))
            .filter(|c| !QUOTING.contains(c))
            .collect();
        if !word.is_empty() {
            out.push(word);
        }
    }
    out
}

fn may_be_socket(target: &str) -> bool {
    if !target.starts_with('/') {
        return false;
    }
    if SOCKET_PATHS.iter().any(|p| target.contains(p)) {
        return true;
    }
    target.find(EXPANSION).is_some_and(|i| {
        let before = &target[..i];
        before.starts_with(DEV_DIR) || DEV_DIR.starts_with(before)
    })
}

#[cfg(test)]
mod tests;
