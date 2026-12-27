//! What one `mur pty send` may do to the terminal it is typed into.
//!
//! An approval covers *plain input* only: text a person can read, on a
//! finished line, that cannot bring back an earlier command or change who or
//! where the terminal is. It is an allow-list, so a key nobody thought of asks.
//!
//! The text is a remote shell's to parse, not ours, so the word checks read it
//! several ways and any match counts. A wrong guess costs a question.

use super::keys::{self, Typed};
use super::name::Marks;
use crate::hitl::quoting;

/// What `C-c` types: the one special key that is plain, sent on its own.
const INTERRUPT: &[u8] = &[3];

/// Words that run an earlier command again.
const HISTORY: &[&str] = &["r", "fc", "hist", "history", "ihy", "invoke-history"];

/// Words that may leave the terminal as another user or on another host.
const MOVES: &[&str] = &[
    "ssh",
    "slogin",
    "mosh",
    "telnet",
    "rsh",
    "rlogin",
    "sudo",
    "su",
    "doas",
    "runuser",
    "run0",
    "pkexec",
    "sg",
    "newgrp",
    "login",
    "setpriv",
    "gosu",
    "nsenter",
    "unshare",
    "chroot",
    "jexec",
    "machinectl",
    "systemd-run",
    "systemd-nspawn",
    "lxc-attach",
    "lxc-console",
    "su-exec",
    "dzdo",
    "capsh",
    "tmux",
    "tmate",
    "screen",
    "zellij",
    "byobu",
    "dtach",
    "abduco",
];

/// Programs that do the same only with one of these words later on the line.
const MOVES_WITH: &[(&[&str], &[&str])] = &[
    (
        &[
            "docker",
            "docker-compose",
            "podman",
            "podman-compose",
            "nerdctl",
            "kubectl",
            "oc",
            "crictl",
            "lxc",
            "incus",
            "bastille",
        ],
        &[
            "exec", "run", "attach", "debug", "console", "cmd", "shell", "start", "up",
        ],
    ),
    (&["aws"], &["start-session", "execute-command"]),
    (&["distrobox", "toolbox"], &["enter"]),
    (&["virsh"], &["console"]),
];

/// Words that run the next word as a command.
const RUNS_NEXT: &[&str] = &[
    "builtin", "command", "do", "else", "env", "exec", "if", "nohup", "then", "time", "until",
    "while",
];

/// What the shell replaces: a command spelled with one is not known until it
/// runs, as in `s${x}udo`, `$'\163udo'` and `/usr/bin/sud?`.
const REPLACED: &[char] = &['$', '*', '?', '['];

const TEST_OPEN: &str = "[[";
const TEST_CLOSE: &str = "]]";
/// First words of a shell block, and the word that ends it.
const BLOCKS: &[(&[&str], &str)] = &[
    (&["if"], "fi"),
    (&["for", "while", "until"], "done"),
    (&["case"], "esac"),
    (&[TEST_OPEN], TEST_CLOSE),
];

/// Words that go back to an earlier user or host, where there is one.
const RETURNS: &[&str] = &["exit", "logout", "suspend", "fg"];
/// ssh's own way to drop the connection, at the start of a line.
const SSH_DISCONNECT: &str = "~.";

/// Opens a heredoc: the lines after it are data for a file or program, so an
/// approval that covers each line would cover a script nobody saw whole.
const HEREDOC: &str = "<<";

/// Text that decides which hosts are trusted, or who answers ssh's question
/// about one. Found anywhere, in any case.
const HOST_TRUST: &[&str] = &[
    "StrictHostKeyChecking",
    "UserKnownHostsFile",
    "GlobalKnownHostsFile",
    "KnownHostsCommand",
    "VerifyHostKeyDNS",
    "NoHostAuthentication",
    "HostKeyAlias",
    "UpdateHostKeys",
    "known_hosts",
    "ssh_config",
    ".ssh",
    "ssh-keyscan",
    "SSH_ASKPASS",
    "GIT_SSH",
    "core.sshCommand",
    "ANSIBLE_HOST_KEY_CHECKING",
];

/// ssh flags that cannot start a program or reuse a connection.
const PLAIN_SSH_FLAGS: &[&str] = &["-p", "-l", "-t", "-tt", "-T", "-4", "-6", "-v", "-q", "-C"];

/// Why an approval of the terminal does not cover an input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// A special key or control character.
    Key(String),
    /// Does not end its line, or leaves a quote or heredoc open.
    Unfinished,
    /// May run an earlier command again.
    History(String),
    /// May change the user or host.
    Moves(String),
    /// May return to an earlier user or host.
    Returns(String),
    /// Names a setting that decides which hosts are trusted.
    HostTrust(&'static str),
    NotAscii,
}

impl Reason {
    /// Does this input end the approval, not just ask for itself?
    pub fn ends_approval(&self) -> bool {
        !matches!(self, Reason::HostTrust(_) | Reason::NotAscii)
    }

    /// Said after `… is now …`, and wherever a client explains a question.
    pub fn why(&self) -> &'static str {
        match self {
            Reason::Key(_) => "a special key was sent",
            Reason::Unfinished => "this input does not finish its line",
            Reason::History(_) => "this input can run an earlier command again",
            Reason::Moves(_) | Reason::Returns(_) => "this input can change its user or host",
            Reason::HostTrust(_) => "this input is about which hosts are trusted",
            Reason::NotAscii => "this input is not plain ASCII",
        }
    }
}

/// Everything about this input that an approval does not cover. Empty for
/// plain input.
pub fn judge(args: &[String], literal: bool, marks: Marks) -> Vec<Reason> {
    let typed = keys::typed(args, literal);
    if let [Typed::Key { name, bytes }] = typed.as_slice()
        && bytes == INTERRUPT
        && name.starts_with("C-")
    {
        return Vec::new();
    }
    let text = text_of(&typed);
    let key = typed.iter().find_map(|t| match t {
        Typed::Key { name, .. } => Some(Reason::Key(name.clone())),
        Typed::Char(_) => None,
    });
    let readings = readings(&text);
    let returns =
        || find_word(&readings, RETURNS).or_else(|| find_line_start(&readings, SSH_DISCONNECT));
    [
        key,
        (!finishes_its_line(&text) || readings.iter().any(|r| r.contains(HEREDOC)))
            .then_some(Reason::Unfinished),
        repeats(&readings).map(Reason::History),
        moves(&readings).map(Reason::Moves),
        marks.moved.then(returns).flatten().map(Reason::Returns),
        HOST_TRUST
            .iter()
            .find(|t| {
                readings
                    .iter()
                    .any(|r| r.to_ascii_lowercase().contains(&t.to_ascii_lowercase()))
            })
            .map(|t| Reason::HostTrust(t)),
        (!text.is_ascii()).then_some(Reason::NotAscii),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The text of `typed`. Any other key is a space, so `C-u rm` still shows the
/// word `rm`.
pub(crate) fn text_of(typed: &[Typed]) -> String {
    typed
        .iter()
        .map(|t| match t {
            Typed::Char(c) => *c,
            Typed::Key { .. } => ' ',
        })
        .collect()
}

/// Is `program` OpenSSH's client, by name or by path?
pub fn is_ssh(program: &str) -> bool {
    program == "ssh" || program.ends_with("/ssh")
}

/// The marks a terminal started with `cmd` begins with.
pub fn marks_at_start(cmd: &[String]) -> Marks {
    let Some((program, args)) = cmd.split_first() else {
        return Marks::default();
    };
    let ssh = is_ssh(program);
    let readings = readings(&if ssh { args.join(" ") } else { cmd.join(" ") });
    // Words, not a parser: `ssh h 'ls -la'` is marked without needing it.
    let odd_flag = || {
        readings
            .iter()
            .flat_map(|r| r.split(separates))
            .any(|w| w.starts_with('-') && !PLAIN_SSH_FLAGS.contains(&w))
    };
    Marks {
        local: !ssh,
        moved: moves(&readings).is_some() || (ssh && odd_flag()),
    }
}

/// Does `cmd` name an ssh client anywhere, quoted arguments included?
pub fn mentions_ssh(cmd: &[String]) -> bool {
    find_word(&readings(&cmd.join(" ")), &["ssh", "slogin"]).is_some()
}

/// `text` as each shell on the way may read it: as typed and with continued
/// lines joined, each also with its quoting removed.
pub(crate) fn readings(text: &str) -> Vec<String> {
    let joined = text.replace("\\\n", "");
    let mut out = vec![text.to_owned()];
    if joined != text {
        out.push(joined);
    }
    let unquoted: Vec<String> = out.iter().filter_map(|t| quoting::stripped(t)).collect();
    out.extend(unquoted);
    out
}

/// Between words. `{ } , =` are here for `{sudo,-i}`, `=sudo` and `a=sudo`.
fn separates(c: char) -> bool {
    c.is_whitespace() || ";|&`$<>()\"'{},=".contains(c)
}

/// The words of `line`, each by the last part of its path, in lower case.
fn words(line: &str) -> Vec<String> {
    line.split(separates)
        .filter_map(|w| w.rsplit('/').next())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn find_word(readings: &[String], list: &[&str]) -> Option<String> {
    readings
        .iter()
        .flat_map(|r| words(r))
        .find(|w| list.contains(&w.as_str()))
}

fn find_line_start(readings: &[String], start: &str) -> Option<String> {
    readings
        .iter()
        .flat_map(|r| r.lines())
        .any(|l| l.trim_start().starts_with(start))
        .then(|| start.to_owned())
}

fn repeats(readings: &[String]) -> Option<String> {
    readings
        .iter()
        .any(|r| r.contains('!'))
        .then(|| "!".to_owned())
        .or_else(|| find_line_start(readings, "^"))
        .or_else(|| find_word(readings, HISTORY))
}

fn moves(readings: &[String]) -> Option<String> {
    find_word(readings, MOVES)
        .or_else(|| readings.iter().find_map(|r| hidden_command(r)))
        .or_else(|| {
            readings.iter().flat_map(|r| r.lines()).find_map(|line| {
                let words = words(line);
                MOVES_WITH.iter().find_map(|(programs, verbs)| {
                    let at = words.iter().position(|w| programs.contains(&w.as_str()))?;
                    let verb = words[at..].iter().find(|w| verbs.contains(&w.as_str()))?;
                    Some(format!("{} {verb}", words[at]))
                })
            })
        })
}

/// The simple commands of `text`, as words. Quotes are not read, so a quoted
/// `;` splits too.
fn commands(text: &str) -> impl Iterator<Item = Vec<&str>> {
    text.split([';', '|', '&', '\n', '\r', '(', '`'])
        .map(|c| c.split_whitespace().collect())
}

/// A command whose own name the shell works out.
fn hidden_command(text: &str) -> Option<String> {
    let is_assignment = |w: &str| {
        w.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    };
    let comes_before = |w: &str| {
        RUNS_NEXT.contains(&w) || matches!(w, "{" | "!") || w.starts_with('-') || is_assignment(w)
    };
    commands(text).find_map(|words| {
        words
            .into_iter()
            .find(|w| !comes_before(w))
            .filter(|w| !matches!(*w, "[" | TEST_OPEN) && w.contains(REPLACED))
            .map(str::to_owned)
    })
}

/// Does `text` open a block it does not end, or end in an operator that needs
/// another command?
fn expects_more(text: &str) -> bool {
    let end = text.trim_end();
    end.ends_with('|')
        || end.ends_with("&&")
        || BLOCKS.iter().any(|(starts, ends)| {
            let opens = |c: &Vec<&str>| {
                c.iter()
                    .find(|w| !RUNS_NEXT.contains(w) || starts.contains(w))
                    .is_some_and(|w| starts.contains(w))
            };
            // `done` ends a loop only as a command: `echo done` does not.
            let closes = |c: &Vec<&str>| {
                c.first().is_some_and(|w| w.trim_end_matches(')') == *ends)
                    || (*ends == TEST_CLOSE && c.contains(ends))
            };
            commands(text).filter(opens).count() > commands(text).filter(closes).count()
        })
}

/// Does `text` leave the shell with nothing pending? Whether `#` starts a
/// comment depends on the shell, so both answers have to agree.
fn finishes_its_line(text: &str) -> bool {
    text.strip_suffix('\n').is_some_and(|t| {
        !t.ends_with('\\')
            && !leaves_open(text, true)
            && !leaves_open(text, false)
            && !expects_more(text)
    })
}

/// Is a quote, backtick or bracket still open after `text`, read as POSIX sh does?
fn leaves_open(text: &str, comments: bool) -> bool {
    let mut open: Vec<char> = Vec::new();
    let mut brackets = 0usize;
    let mut word_start = true;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        let top = open.last().copied();
        match (top, c) {
            (Some('\''), '\'') => drop(open.pop()),
            (Some('\''), _) => {}
            (_, '\\') => drop(chars.next()),
            (Some(t), c) if t == c => drop(open.pop()),
            (Some('"'), '\'') => {}
            (_, '\'' | '"' | '`') => open.push(c),
            (None, '(' | '{') => brackets += 1,
            // `case` closes a pattern with a `)` nothing opened.
            (None, ')' | '}') => brackets = brackets.saturating_sub(1),
            (None | Some('`'), '#') if comments && word_start => {
                // The newline ends the comment, not the line's meaning.
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                word_start = true;
                continue;
            }
            _ => {}
        }
        word_start = c.is_whitespace() || ";|&()`".contains(c);
    }
    !open.is_empty() || brackets > 0
}

#[cfg(test)]
mod tests;
