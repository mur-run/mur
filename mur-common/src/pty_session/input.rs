//! What one `mur pty send` may do to the terminal it is typed into.
//!
//! An approval covers *plain input* only: text a person can read, on a
//! finished line, that cannot bring back an earlier command or change who or
//! where the terminal is. It is an allow-list, so a key nobody thought of asks.
//!
//! MUR must also be able to tell every command in it ([`clear`]). The text is a
//! remote shell's to parse, not ours, so the word checks read it several ways
//! and any match counts. A wrong guess costs a question.

mod clear;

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
    "autossh",
    "pssh",
    "ssh-copy-id",
    "sudo",
    "sudoedit",
    "flatpak-spawn",
    "srun",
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

/// Programs that do the same only with one of these words later in the command.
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
    (&["pct"], &["enter", "exec", "console"]),
    (&["qm"], &["terminal"]),
    (&["multipass"], &["shell", "exec"]),
    (&["limactl"], &["shell"]),
];

/// Words that go back to an earlier user or host, where there is one.
const RETURNS: &[&str] = &["exit", "logout", "suspend", "fg"];
/// ssh's own way to drop the connection, at the start of a line.
const SSH_DISCONNECT: &str = "~.";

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

/// Where [`commands_of`] ends a command, quoted or not.
const ENDS_COMMAND: &[char] = &[';', '|', '&', '(', ')', '{', '}', '<', '>', '`'];

/// Why an approval of the terminal does not cover an input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// A special key or control character.
    Key(String),
    /// Does not end its line, or leaves a quote or an operator open.
    Unfinished,
    /// Not simple commands MUR can read in full.
    Unclear,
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
            Reason::Unclear => "MUR cannot tell everything this input would run",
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
        repeats(&readings).map(Reason::History),
        moves(&readings).map(Reason::Moves),
        marks.moved.then(returns).flatten().map(Reason::Returns),
        // After the reasons that say more.
        clear::unclear(&text),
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
    let text = if ssh { args.join(" ") } else { cmd.join(" ") };
    let readings = readings(&text);
    let unclear = clear::unclear(&format!("{text}\n")).is_some();
    // Words, not a parser: `ssh h 'ls -la'` is marked without needing it.
    let odd_flag = || {
        readings
            .iter()
            .flat_map(|r| r.split(separates))
            .any(|w| w.starts_with('-') && !PLAIN_SSH_FLAGS.contains(&w))
    };
    Marks {
        local: !ssh,
        // `cmd` is one command, so an operator in an argument does not end it.
        moved: unclear
            || moves(&readings).is_some()
            || moves_with(&text).is_some()
            || (ssh && odd_flag()),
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

/// Every command `text` may run, words separated by one space, for telling
/// whether two inputs share one. An empty line counts: it can answer a prompt.
///
/// A command behind `env`, `X=1` and the like counts with and without them.
///
/// It only splits, never fails, and splits too much rather than too little. So
/// the commands of an input are also found when it is part of a longer one.
pub fn commands_of(text: &str) -> Vec<String> {
    let mut out: Vec<String> = readings(text)
        .iter()
        .flat_map(|r| {
            r.split_terminator('\n')
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .flat_map(|line| {
            let commands: Vec<String> = line
                .split(ENDS_COMMAND)
                .map(clear::without_keywords)
                .filter(|c| !c.is_empty())
                .flat_map(|c| {
                    let mut all = clear::without_prefixes(&c);
                    all.push(c);
                    all
                })
                .collect();
            if commands.is_empty() {
                vec![String::new()]
            } else {
                commands
            }
        })
        .collect();
    out.sort_unstable();
    out.dedup();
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
    find_word(readings, MOVES).or_else(|| {
        // A line that cannot be split is read as one command.
        let commands = readings
            .iter()
            .flat_map(|r| r.lines())
            .flat_map(|l| clear::command_texts(l).unwrap_or_else(|| vec![l.to_owned()]));
        commands.into_iter().find_map(|c| moves_with(&c))
    })
}

/// One of `MOVES_WITH` in `command`.
fn moves_with(command: &str) -> Option<String> {
    let words = words(command);
    MOVES_WITH.iter().find_map(|(programs, verbs)| {
        let at = words.iter().position(|w| programs.contains(&w.as_str()))?;
        let verb = words[at..].iter().find(|w| verbs.contains(&w.as_str()))?;
        Some(format!("{} {verb}", words[at]))
    })
}

#[cfg(test)]
mod tests;
