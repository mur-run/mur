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

/// Triggers a raised call's record names: the socket path the line used,
/// or both when the path is built by an expansion and cannot be told apart.
pub(super) const TRIGGER_TCP: &str = "/dev/tcp";
pub(super) const TRIGGER_UDP: &str = "/dev/udp";
pub(super) const TRIGGER_EITHER: &str = "/dev/{tcp,udp}";

/// Socket paths bash opens itself in a redirection, with the trigger each
/// one is recorded as.
const SOCKET_PATHS: &[(&str, &str)] = &[("/dev/tcp/", TRIGGER_TCP), ("/dev/udp/", TRIGGER_UDP)];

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

/// The trigger to record when `cmd` may open a raw socket, `None` when it
/// cannot. Raise-only: a `Some` costs one ask.
///
/// Names the socket path that appears first in the line, read through a
/// continuation, whether it was spelled plainly or only became one once a
/// redirect target's quotes were removed (#2936). A target that only
/// becomes a path through an expansion (`/dev/$p/...`) names no path, so a
/// spelled-out one anywhere in the line wins over it, earlier or not;
/// [`TRIGGER_EITHER`] only when nothing in the line names a path outright.
pub(super) fn socket_trigger(cmd: &str) -> Option<&'static str> {
    let lower = cmd.replace(LINE_CONTINUATION, "").to_ascii_lowercase();
    let targets = redirect_targets_at(&lower);
    let in_text = first_socket_path_at(&lower);
    let in_target = targets
        .iter()
        .filter_map(|(at, t)| socket_path_target(t).map(|trigger| (*at, trigger)))
        .min_by_key(|&(at, _)| at);
    let first = match (in_text, in_target) {
        (Some(a), Some(b)) => Some(if b.0 < a.0 { b } else { a }),
        (a, b) => a.or(b),
    };
    first.map(|(_, trigger)| trigger).or_else(|| {
        targets
            .iter()
            .any(|(_, t)| expanded_socket_target(t))
            .then_some(TRIGGER_EITHER)
    })
}

/// May `cmd` open a raw socket?
#[cfg(test)]
pub(super) fn opens_raw_socket(cmd: &str) -> bool {
    socket_trigger(cmd).is_some()
}

/// The trigger of the socket path that appears first in `text`.
fn first_socket_path(text: &str) -> Option<&'static str> {
    first_socket_path_at(text).map(|(_, trigger)| trigger)
}

/// [`first_socket_path`] with the byte offset it was found at.
fn first_socket_path_at(text: &str) -> Option<(usize, &'static str)> {
    SOCKET_PATHS
        .iter()
        .filter_map(|&(path, trigger)| text.find(path).map(|at| (at, trigger)))
        .min_by_key(|&(at, _)| at)
}

/// Every redirect target in `cmd`, quotes and backslashes removed.
#[cfg(test)]
fn redirect_targets(cmd: &str) -> Vec<String> {
    redirect_targets_at(cmd)
        .into_iter()
        .map(|(_, t)| t)
        .collect()
}

/// [`redirect_targets`], each with the byte offset its word starts at.
fn redirect_targets_at(cmd: &str) -> Vec<(usize, String)> {
    let chars: Vec<(usize, char)> = cmd.char_indices().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !REDIRECT_OPS.contains(&chars[i].1) {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < chars.len() && OP_TAIL.contains(&chars[j].1) {
            j += 1;
        }
        // The whole run is one operator: the next scan starts past it, so
        // each character is visited once.
        i = j;
        while j < chars.len() && chars[j].1.is_whitespace() {
            j += 1;
        }
        let word: String = chars[j..]
            .iter()
            .map(|&(_, c)| c)
            .take_while(|c| !c.is_whitespace() && !WORD_END.contains(c))
            .filter(|c| !QUOTING.contains(c))
            .collect();
        if !word.is_empty() {
            out.push((chars[j].0, word));
        }
    }
    out
}

/// The trigger for a redirect target that names a socket path outright.
fn socket_path_target(target: &str) -> Option<&'static str> {
    target
        .starts_with('/')
        .then(|| first_socket_path(target))
        .flatten()
}

/// Is `target` a path under `/dev/` built by an expansion, which may be
/// either socket?
fn expanded_socket_target(target: &str) -> bool {
    target.starts_with('/')
        && target.find(EXPANSION).is_some_and(|i| {
            let before = &target[..i];
            before.starts_with(DEV_DIR) || DEV_DIR.starts_with(before)
        })
}

#[cfg(test)]
mod tests;
