//! What a `bash` command types into an open `mur pty` session.
//!
//! The terminal may be a shell on another host, so a `send` is at least
//! `NetworkEgress`: no config line and no `/auto` answers it. The typed text
//! is then classified like a command of its own, which can only raise that.

use super::{deny_lists, scan_text, socket_floor, tokens, variables};
use crate::hitl::RiskTier;
use crate::hitl::tool_tier::every_spelling;
use crate::pty_session::command::{self, PTY, QUIET, SEND, START, Send};
use crate::pty_session::{input, keys};

/// The trigger recorded for a `send` nothing raised further.
pub const SEND_TRIGGER: &str = "mur pty send";

/// Set by the runtime on a `bash` call whose `send` the classifier saw.
/// Inside an agent, `mur pty send` types nothing without it: a spelling the
/// scan missed then fails instead of running unasked.
///
/// A command that names it in a way MUR can read counts as a `send` itself. It
/// guards against a missed spelling, not against the agent, which can still set
/// it where MUR does not see it, such as in a script.
/// Closing that needs the runtime to authorise each `send`.
pub const SEND_SEEN_ENV: &str = "MUR_PTY_SEND_SEEN";

const MUR: &str = "mur";
/// What [`every_spelling`] puts between two readings; not a subcommand.
const BETWEEN_READINGS: &str = ":";
/// Also between words in typed text: `{rm,-rf,x}`, zsh's `=sudo`, `a=sudo`.
const TYPED_SEPARATORS: &[char] = &['{', '}', ',', '='];

/// What bash turns into separate words: `mur {pty,send}` is `mur pty send`.
const BRACE_LIST: &[char] = &['{', '}', ','];

/// Does `cmd` type into a session?
pub fn sends(cmd: &str) -> bool {
    sends_in(&scan_text(cmd.trim()))
}

/// Does `cmd` open a session?
pub fn starts(cmd: &str) -> bool {
    follows(&every_spelling(&scan_text(cmd.trim())), |_, next| {
        next == START
    })
}

/// Must every such call be asked about again, whatever was answered before?
/// An answer given for one `y Enter`, or for one new connection, says nothing
/// about the next.
pub fn asks_every_time(tool_name: &str, input: Option<&serde_json::Value>) -> bool {
    crate::hitl::intent::command(tool_name, input).is_some_and(|c| sends(c) || starts(c))
}

/// The tier of the `send`s in `cmd`, `None` when there is none.
pub(super) fn send_tier(cmd: &str, scanned: &str) -> Option<(RiskTier, Option<String>)> {
    sends_in(scanned).then(|| {
        let read = read_sends(cmd);
        // A spelling only the scan above knows: judge the whole command.
        let unread = read.is_empty().then(|| typed_tier(cmd));
        read.iter()
            .map(|args| match Send::parse(args) {
                Some(s) => typed_tier(&typed_text(&s)),
                // Not a shape we can read: judge every word of it.
                None => typed_tier(&args.join(" ")),
            })
            .chain(unread)
            .filter(|(tier, _)| *tier > RiskTier::NetworkEgress)
            .max_by_key(|(tier, _)| *tier)
            .unwrap_or((RiskTier::NetworkEgress, Some(SEND_TRIGGER.to_owned())))
    })
}

/// The arguments of the `send`s in `cmd`, read as written and with its braces
/// open, so that one spelled out does not hide one spelled with braces.
fn read_sends(cmd: &str) -> Vec<Vec<String>> {
    let mut read = command::possible_sends(cmd);
    if cmd.contains(BRACE_LIST) {
        read.extend(command::possible_sends(&cmd.replace(BRACE_LIST, " ")));
    }
    read
}

/// What `send` types, with any key that is not text as a space.
pub fn typed_text(send: &Send) -> String {
    input::text_of(&keys::typed(&send.keys, send.literal))
}

/// Everything the `send`s in `cmd` type, in order, or `cmd` itself when none
/// of them can be read.
pub fn all_typed_text(cmd: &str) -> String {
    let texts: Vec<String> = read_sends(cmd)
        .iter()
        .filter_map(|args| Send::parse(args))
        .map(|s| typed_text(&s))
        .collect();
    if texts.is_empty() {
        cmd.to_owned()
    } else {
        texts.concat()
    }
}

/// The tier of text typed into a shell, on its own.
///
/// Scanned whole: MUR does not know the state of the shell that reads it, so
/// nothing in it counts as proved data.
pub fn typed_tier(text: &str) -> (RiskTier, Option<String>) {
    input::readings(text)
        .iter()
        .map(|reading| {
            let split = reading.replace(TYPED_SEPARATORS, " ");
            let scanned = variables::with_values(&format!("{reading}\n{split}"), reading);
            let found = deny_lists(&scanned, &scanned, reading);
            match socket_floor::socket_trigger(reading) {
                Some(s) if found.0 < RiskTier::NetworkEgress => {
                    (RiskTier::NetworkEgress, Some(s.to_owned()))
                }
                _ => found,
            }
        })
        .max_by_key(|(tier, _)| *tier)
        .unwrap_or((RiskTier::Write, None))
}

fn sends_in(scanned: &str) -> bool {
    let spelled = every_spelling(scanned);
    let types = |before: Option<&str>, next: &str| {
        next == SEND || (before == Some(MUR) && next != BETWEEN_READINGS && !QUIET.contains(&next))
    };
    follows(&spelled, types)
        || follows(&spelled.replace(BRACE_LIST, " "), types)
        || spelled.contains(&SEND_SEEN_ENV.to_ascii_lowercase())
}

/// Is there a word `pty` for which `hit(word before, word after)` holds?
fn follows(text: &str, hit: impl Fn(Option<&str>, &str) -> bool) -> bool {
    let words: Vec<&str> = tokens(text).collect();
    words.iter().enumerate().any(|(i, w)| {
        *w == PTY
            && words
                .get(i + 1)
                .is_some_and(|next| hit(i.checked_sub(1).map(|b| words[b]), next))
    })
}

#[cfg(test)]
mod tests;
