//! Reads one `ssh` command line for the grant in [`super`]: which host it
//! names, and which script runs there.
//!
//! A grant covers reads on the far host and nothing on this machine. Several
//! `ssh` options run a local program (`ProxyCommand`), write a local file
//! (`-E`), open a tunnel (`-L`) or connect somewhere other than the named host
//! (`HostName`, `-J`). So the options here are an ALLOWLIST: one that is not
//! listed makes the command ask, including any a later OpenSSH adds.

use super::Word;
use super::heredoc::{Heredoc, heredoc_for};

/// Flags without a value that only change how the session is carried.
/// Absent on purpose: `-A`/`-X`/`-Y` (forwarding), `-f`/`-N`/`-M` (background,
/// no command, control master), `-G`/`-V` (no connection), `-g`, `-s`, `-K`.
const SAFE_FLAGS: &[char] = &['4', '6', 'C', 'T', 'a', 'k', 'n', 'q', 't', 'v', 'x'];

/// `-o` keywords, lowercased as `ssh` compares them, that neither act on this
/// machine nor change which host or login is reached.
const SAFE_OPTIONS: &[&str] = &[
    "addressfamily",
    "batchmode",
    "compression",
    "connectionattempts",
    "connecttimeout",
    "identitiesonly",
    "kbdinteractiveauthentication",
    "loglevel",
    "numberofpasswordprompts",
    "passwordauthentication",
    "port",
    "preferredauthentications",
    "pubkeyauthentication",
    "requesttty",
    "serveralivecountmax",
    "serveraliveinterval",
    "tcpkeepalive",
];

/// `StrictHostKeyChecking` values that still refuse a CHANGED host key.
const SAFE_HOST_KEY_CHECKING: &[&str] = &["yes", "ask", "accept-new"];

/// Shells that run a script read from stdin.
const STDIN_SHELLS: &[&str] = &["sh", "bash", "dash"];

/// Pull the `[user@]host` and the remote payload out of one `ssh` segment.
///
/// The payload is either arguments (`ssh h tail -n 5 f`), a single quoted
/// script (`ssh h 'a && b'`), or a heredoc read by a remote shell (`ssh h sh
/// -s <<'EOF'`). The three produce the same thing — a string to be classified
/// by the same rules as any other command line.
///
/// `None` means some part was not understood, so the command asks.
pub(super) fn ssh_target_and_payload(seg: &[Word], docs: &[Heredoc]) -> Option<(String, String)> {
    // A redirection may stand anywhere and is not an argument.
    let (stdin, args): (Vec<&Word>, Vec<&Word>) = seg
        .get(1..)?
        .iter()
        .partition(|w| heredoc_for(&w.text, docs).is_some());

    let (host, rest) = skip_safe_options(&args)?.split_first()?;
    if !is_literal_host(&host.text) {
        return None;
    }
    // `ssh` reads options again after the host.
    let command = skip_safe_options(rest)?;
    // This word may expand to an option, which `ssh` would then obey.
    if command.first().is_some_and(|w| w.bare_expansion) {
        return None;
    }
    let command = command
        .iter()
        .map(|w| w.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");

    let payload = match stdin.as_slice() {
        // `ssh host` with no command is an interactive login, not a read.
        [] if command.is_empty() => return None,
        [] => command,
        // The heredoc is the script only if a shell reads it. Under any other
        // command it is just data, and the command is what must be proved.
        [doc] if reads_script_from_stdin(&command) => heredoc_for(&doc.text, docs)??,
        _ => return None,
    };
    Some((host.text.to_ascii_lowercase(), payload))
}

/// Drop leading options, or `None` if one is not known to be safe.
fn skip_safe_options<'a, 'w>(mut words: &'a [&'w Word]) -> Option<&'a [&'w Word]> {
    while let Some((word, rest)) = words.split_first() {
        let Some(cluster) = word.text.strip_prefix('-') else {
            break;
        };
        words = rest;
        if cluster.is_empty() {
            return None;
        }
        // `-tp 2222` is `-t -p 2222`; `-p2222` carries its value inside.
        for (i, flag) in cluster.char_indices() {
            if SAFE_FLAGS.contains(&flag) {
                continue;
            }
            let attached = &cluster[i + flag.len_utf8()..];
            let value = if attached.is_empty() {
                let (value, rest) = words.split_first()?;
                words = rest;
                value.text.as_str()
            } else {
                attached
            };
            if !is_safe_value(flag, value) {
                return None;
            }
            break;
        }
    }
    Some(words)
}

fn is_safe_value(flag: char, value: &str) -> bool {
    match flag {
        'p' => !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()),
        // A key file is only read. `~` is fine: it stays one argument.
        'i' => is_plain(value, "/._-~+@"),
        'o' => is_safe_option(value),
        _ => false,
    }
}

/// `ssh` accepts `Key=value` and `Key value`, with the key in any case.
fn is_safe_option(option: &str) -> bool {
    let Some((key, value)) = option.split_once(['=', ' ']) else {
        return false;
    };
    let key = key.to_ascii_lowercase();
    if key == "stricthostkeychecking" {
        return SAFE_HOST_KEY_CHECKING.contains(&value);
    }
    SAFE_OPTIONS.contains(&key.as_str()) && is_plain(value, "-,")
}

/// The host becomes the grant's key, so it must be the name `ssh` receives:
/// `$H` would match again after `H` changed.
fn is_literal_host(host: &str) -> bool {
    !host.starts_with('-') && is_plain(host, ".-_@:+")
}

/// Nothing the shell expands, and nothing that could hold a second option.
fn is_plain(text: &str, extra: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

/// Is this remote command a shell that takes its script from stdin? Empty
/// counts: `sshd` then starts the login shell, which reads stdin.
fn reads_script_from_stdin(command: &str) -> bool {
    let mut words = command.split_whitespace();
    let Some(shell) = words.next() else {
        return true;
    };
    STDIN_SHELLS.contains(&shell)
        && matches!((words.next(), words.next()), (None | Some("-s"), None))
}
