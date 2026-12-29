//! What "don't ask again" may cover for `mur pty send`: plain input to one
//! named terminal, until its name changes.
//!
//! Everything here is read strictly. A command this cannot parse, a word the
//! shell would expand, or a flag it does not know means the approval covers
//! that one call only.

use super::RiskTier;
use super::dest::{Token, Word, segment_is_readonly, segments, tokenize};
use super::tool_tier::pty::{typed_text, typed_tier};
use crate::pty_session::command::{PTY, SEND, Send};
use crate::pty_session::input::{self, Reason};
use crate::pty_session::name::SessionName;

const MUR: &str = "mur";
/// Subcommands that may go with a `send` under its grant.
const COMPANIONS: &[&str] = &["capture", "wait", "list", "stop"];
/// Their flags, each with whether it takes a value.
const COMPANION_FLAGS: &[(&str, bool)] = &[("--raw", false), ("--for", true), ("--timeout", true)];

/// The terminal a session answer would cover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyScope {
    session: SessionName,
}

impl PtyScope {
    /// Every key starts with this, so a client can drop them together.
    pub const KEY_PREFIX: &'static str = "pty-session:";

    pub fn key(&self) -> String {
        format!("{}{}", Self::KEY_PREFIX, self.session)
    }

    pub fn session(&self) -> &SessionName {
        &self.session
    }

    pub fn label(&self) -> String {
        format!(
            "Yes, and allow further plain input to terminal `{}` until it closes, a special \
             key, a history repeat such as `!!` or anything but whole, simple commands MUR can \
             read in full is sent, or MUR recognises a possible change of user or host (still asks for text that is not ASCII, for words \
             about which hosts are trusted, and for destructive or privileged commands MUR \
             recognises within one send)",
            self.session
        )
    }
}

/// Why an approval of this call covers nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The tier is not the one a grant may answer.
    Tier,
    /// Not one plain command line MUR can read.
    Shape,
    /// Types into more than one terminal.
    TwoTerminals,
    /// The shell would change a word before it is typed.
    Expands,
    Input(Reason),
    /// A network command, in a terminal not started with `ssh`.
    Network,
}

impl Refusal {
    pub fn why(&self) -> String {
        match self {
            Self::Tier => "MUR recognises a risky command in this input".into(),
            Self::Shape => "MUR cannot read this command well enough".into(),
            Self::TwoTerminals => "this types into more than one terminal".into(),
            Self::Expands => "the shell changes this text before it is typed".into(),
            Self::Input(Reason::Key(k)) => format!("`{k}` can run an earlier command again"),
            Self::Input(r) => r.why().into(),
            Self::Network => {
                "this terminal is on this machine and the command uses the network".into()
            }
        }
    }
}

/// The scope a session answer to `cmd` may cover. Call it only for a command
/// that contains a `send`.
pub fn scope(cmd: &str, tier: RiskTier) -> Result<PtyScope, Refusal> {
    if tier != RiskTier::NetworkEgress {
        return Err(Refusal::Tier);
    }
    let tokens = tokenize(cmd).ok_or(Refusal::Shape)?;
    let mut session: Option<SessionName> = None;
    for seg in segments(tokens) {
        let Some(send) = send_in(&seg)? else {
            continue;
        };
        let name = SessionName::parse(&send.name).ok_or(Refusal::Shape)?;
        if session.as_ref().is_some_and(|s| *s != name) {
            return Err(Refusal::TwoTerminals);
        }
        if let Some(r) = input::judge(&send.keys, send.literal, name.marks())
            .into_iter()
            .next()
        {
            return Err(Refusal::Input(r));
        }
        if name.marks().local && typed_tier(&typed_text(&send)).0 >= RiskTier::NetworkEgress {
            return Err(Refusal::Network);
        }
        session = Some(name);
    }
    session
        .map(|session| PtyScope { session })
        .ok_or(Refusal::Shape)
}

/// `cmd` when it is exactly one `mur pty send`.
pub fn only_send(cmd: &str) -> Option<Send> {
    let tokens = tokenize(cmd)?;
    match segments(tokens).as_slice() {
        [seg] => send_in(seg).ok().flatten(),
        _ => None,
    }
}

/// The `send`s of `cmd`, when every other segment only looks at a terminal or
/// closes it, with flags MUR knows and no word the shell would change. `None`
/// for anything else, and when there is no `send`.
pub fn sends_only(cmd: &str) -> Option<Vec<Send>> {
    let mut out = Vec::new();
    for seg in segments(tokenize(cmd)?) {
        match pty_words(&seg)? {
            (SEND, _) => out.push(send_in(&seg).ok()??),
            (sub, args) if COMPANIONS.contains(&sub) && known_flags(args) => {}
            _ => return None,
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The arguments of `cmd` when it is exactly one `mur pty start`: the name
/// asked for and the program with its arguments.
pub fn only_start(cmd: &str) -> Option<(String, Vec<String>)> {
    let tokens: Vec<Token> = tokenize(cmd)?;
    let segs = segments(tokens);
    let [seg] = segs.as_slice() else {
        return None;
    };
    let ("start", args) = pty_words(seg)? else {
        return None;
    };
    if args.iter().any(expands) {
        return None;
    }
    let end = args.iter().position(|w| w.text == "--")?;
    let program: Vec<String> = args[end + 1..].iter().map(|w| w.text.clone()).collect();
    let mut before = args[..end].iter();
    let mut name = None;
    while let Some(w) = before.next() {
        match w.text.as_str() {
            "--rows" | "--cols" => drop(before.next()?),
            f if f.starts_with('-') => {
                f.starts_with("--rows=")
                    .then_some(())
                    .or_else(|| f.starts_with("--cols=").then_some(()))?;
            }
            n if name.is_none() => name = Some(n.to_owned()),
            _ => return None,
        }
    }
    (!program.is_empty()).then_some((name?, program))
}

/// The `send` in one segment. `Ok(None)` for a segment that may go with one.
fn send_in(seg: &[Word]) -> Result<Option<Send>, Refusal> {
    let Some((sub, args)) = pty_words(seg) else {
        return if segment_is_readonly(seg) {
            Ok(None)
        } else {
            Err(Refusal::Shape)
        };
    };
    if sub != SEND {
        return if COMPANIONS.contains(&sub) && known_flags(args) {
            Ok(None)
        } else {
            Err(Refusal::Shape)
        };
    }
    if args.iter().any(expands) {
        return Err(Refusal::Expands);
    }
    let words: Vec<String> = args.iter().map(|w| w.text.clone()).collect();
    Send::parse(&words).map(Some).ok_or(Refusal::Shape)
}

/// `(subcommand, arguments)` of a bare `mur pty …`: no path, no assignment.
fn pty_words(seg: &[Word]) -> Option<(&str, &[Word])> {
    match seg {
        [mur, pty, sub, args @ ..]
            if [mur, pty, sub].iter().all(|w| !w.quoted && !expands(w))
                && mur.text == MUR
                && pty.text == PTY =>
        {
            Some((&sub.text, args))
        }
        _ => None,
    }
}

/// Would the shell change this word? `$` in double quotes too.
fn expands(w: &Word) -> bool {
    w.bare_expansion || w.bare_tilde || dollar_outside_single_quotes(&w.raw)
}

fn dollar_outside_single_quotes(raw: &str) -> bool {
    let mut quote = None;
    raw.chars().any(|c| match (quote, c) {
        (Some(q), c) if q == c => {
            quote = None;
            false
        }
        (None, '\'' | '"') => {
            quote = Some(c);
            false
        }
        (Some('\''), _) => false,
        (_, c) => matches!(c, '$' | '`'),
    })
}

fn known_flags(args: &[Word]) -> bool {
    let mut args = args.iter();
    while let Some(w) = args.next() {
        if expands(w) {
            return false;
        }
        if !w.text.starts_with('-') {
            continue;
        }
        let (flag, joined) = w
            .text
            .split_once('=')
            .map_or((w.text.as_str(), false), |(f, _)| (f, true));
        match COMPANION_FLAGS.iter().find(|(f, _)| *f == flag) {
            Some((_, true)) if !joined => {
                if args.next().is_none_or(expands) {
                    return false;
                }
            }
            Some((_, takes_value)) if *takes_value == joined => {}
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests;
