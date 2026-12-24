//! Reads one `ssh` command line for the grant in [`super`]: which host it
//! names, and which script runs there.
//!
//! A grant covers reads on the far host and nothing on this machine. Several
//! `ssh` options run a local program (`ProxyCommand`), write a local file
//! (`-E`), open a tunnel (`-L`) or connect somewhere other than the named host
//! (`HostName`, `-J`, `-p`: the key names no port, and another port can be
//! another machine). So the options here are an ALLOWLIST: one that is not
//! listed makes the command ask, including any a later OpenSSH adds.

use super::Word;
use super::heredoc::{Heredoc, has_marker, heredoc_for};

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
    "preferredauthentications",
    "pubkeyauthentication",
    "requesttty",
    "serveralivecountmax",
    "serveraliveinterval",
    "tcpkeepalive",
];

/// `StrictHostKeyChecking` values that never accept a key unasked.
/// `accept-new` is absent: it writes to the local `known_hosts`.
const SAFE_HOST_KEY_CHECKING: &[&str] = &["yes", "ask"];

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
        .partition(|w| heredoc_for(&w.raw, docs).is_some());

    let (host, rest) = skip_safe_options(&args)?.split_first()?;
    if !is_literal_host(&host.text) {
        return None;
    }
    // `ssh` reads options again after the host.
    let command = skip_safe_options(rest)?;
    // The far end must receive the text that is checked here.
    if command.iter().any(|w| changes_before_sending(w)) {
        return None;
    }
    let options = &args[..args.len() - command.len()];
    let command = command
        .iter()
        .map(|w| w.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");

    let payload = match stdin.as_slice() {
        // `ssh host` with no command is an interactive login, not a read.
        [] if command.is_empty() => return None,
        [] => command,
        // On a terminal the body is typed, not read: its control characters
        // would edit the lines that were checked.
        _ if options.iter().any(|w| may_request_terminal(&w.text)) => return None,
        // The heredoc is the script only if a shell reads it. Under any other
        // command it is just data, and the command is what must be proved.
        [doc] if reads_script_from_stdin(&command) => heredoc_for(&doc.raw, docs)?.to_string(),
        _ => return None,
    };
    Some((grant_name(&host.text), payload))
}

/// Host names ignore case; login names do not, so `Bob@h` is not `bob@h`.
fn grant_name(target: &str) -> String {
    match target.rsplit_once('@') {
        Some((login, host)) => format!("{login}@{}", host.to_ascii_lowercase()),
        None => target.to_ascii_lowercase(),
    }
}

/// Could the local shell send something other than `w.text`? True for a glob,
/// a brace, a `~`, a `$` that single quotes do not protect, and a word with a
/// heredoc operator glued to it.
fn changes_before_sending(w: &Word) -> bool {
    let mut quote = None;
    let dollar = w.raw.chars().any(|c| {
        match quote {
            Some(q) if q == c => quote = None,
            None if c == '\'' || c == '"' => quote = Some(c),
            _ => {}
        }
        c == '$' && quote != Some('\'')
    });
    dollar || w.bare_expansion || w.bare_tilde || has_marker(&w.text)
}

/// Any `t` in a flag cluster, or a `RequestTTY` option. Broader than what
/// really forces a terminal (`-tt`, `force`), because the ways to combine
/// them are many and a script on stdin has no use for one.
fn may_request_terminal(option: &str) -> bool {
    let flags = option.strip_prefix('-').unwrap_or_default();
    flags
        .chars()
        .take_while(|c| SAFE_FLAGS.contains(c))
        .any(|c| c == 't')
        || option.to_ascii_lowercase().contains("requesttty")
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
        // `-ti key` is `-t -i key`; `-ikey` carries its value inside.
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
