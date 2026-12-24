//! Which hosts does a shell command reach over `ssh`? For labels only.
//!
//! `dest` answers a stricter question — may this be granted? — and refuses
//! every line it cannot fully model, which is exactly the kind of line a
//! human is asked about. This scan reads any line and decides nothing. Its
//! one rule: a name is shown only when it was read exactly, and an `ssh`
//! whose host could be something else adds [`UNKNOWN_HOST`].
//!
//! An `ssh` stored in a variable (`S="ssh -v"; $S h`) is unknown too: where
//! the variable is used is not followed.
//!
//! Not seen: an `ssh` behind a brace list or a script file, text piped into a
//! shell, one that another program starts by itself (`scp`, `git`). Not told apart: what `~/.ssh/config` or a control socket
//! makes of a name.

use std::net::Ipv6Addr;

use super::redact;
use super::shell_words::{Command, Word, parse};
use crate::hitl::bash_class::is_readonly_head;

/// Shown for an `ssh` whose host could not be read.
pub(super) const UNKNOWN_HOST: &str = "?";

const SSH: &str = "ssh";

/// `ssh` flags without a value.
const SSH_FLAGS: &str = "46AaCfGgKkMNnqsTtVvXxYy";

/// `ssh` flags that take a value, attached or as the next word.
const SSH_VALUE_FLAGS: &str = "BbcDEeFIiJLlmOoPpQRSWw";

/// `-F` values that read no configuration at all.
const NO_CONFIG: &[&str] = &["none", "/dev/null"];

/// `-o` keywords, lowercased, that leave the host as it is written. Anything
/// else (`HostName`, `Include`, `CanonicalDomains`, a keyword added later)
/// makes it unknown.
const NEUTRAL_OPTIONS: &[&str] = &[
    "addkeystoagent",
    "addressfamily",
    "batchmode",
    "checkhostip",
    "ciphers",
    "clearallforwardings",
    "compression",
    "connectionattempts",
    "connecttimeout",
    "controlmaster",
    "controlpath",
    "controlpersist",
    "exitonforwardfailure",
    "forwardagent",
    "globalknownhostsfile",
    "gssapiauthentication",
    "hostkeyalgorithms",
    "identitiesonly",
    "identityagent",
    "identityfile",
    "kbdinteractiveauthentication",
    "kexalgorithms",
    "loglevel",
    "macs",
    "numberofpasswordprompts",
    "passwordauthentication",
    "permitlocalcommand",
    "port",
    "preferredauthentications",
    "pubkeyacceptedalgorithms",
    "pubkeyauthentication",
    "requesttty",
    "sendenv",
    "serveralivecountmax",
    "serveraliveinterval",
    "setenv",
    "stricthostkeychecking",
    "tcpkeepalive",
    "updatehostkeys",
    "user",
    "userknownhostsfile",
    "visualhostkey",
];

/// The value that turns a proxy option off.
const NO_PROXY: &str = "none";

/// In a `ProxyCommand`, the host already read from the outer `ssh`.
const PROXIED_HOST: &str = "%h";

/// Shell words after which a new command starts.
const KEYWORDS: &[&str] = &[
    "if", "then", "elif", "else", "do", "while", "until", "!", "{", "coproc",
];

/// Shell words whose own line is a list of values, not a command.
const LISTS: &[&str] = &["for", "select", "case"];

/// Programs that run a script given with `-c`, or read from stdin.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "ash", SU];

/// Takes a login name where a shell takes a script file.
const SU: &str = "su";

/// Long shell flags that take the next word.
const SHELL_VALUE_FLAGS: &[&str] = &["--rcfile", "--init-file"];

/// Shell words whose arguments are assignments.
const DECLARATIONS: &[&str] = &["export", "declare", "typeset", "local", "readonly"];

const EVAL: &str = "eval";
const XARGS: &str = "xargs";
/// `command -v ssh` looks a command up instead of running it.
const COMMAND: &str = "command";
const LOOKUP_FLAGS: &[&str] = &["-v", "-V"];

/// A program that runs the command named in its arguments.
struct Wrapper {
    name: &'static str,
    flags: &'static str,
    value_flags: &'static str,
    /// Arguments of its own before the command.
    operands: usize,
}

const fn wrapper(
    name: &'static str,
    flags: &'static str,
    value_flags: &'static str,
    operands: usize,
) -> Wrapper {
    Wrapper {
        name,
        flags,
        value_flags,
        operands,
    }
}

const WRAPPERS: &[Wrapper] = &[
    wrapper("sudo", "ABbEHiknPSs", "CDghpRrTtUu", 0),
    wrapper("doas", "Lns", "aCu", 0),
    wrapper("exec", "cl", "a", 0),
    wrapper(COMMAND, "p", "", 0),
    wrapper("builtin", "", "", 0),
    wrapper("env", "i0v", "CPu", 0),
    wrapper("nohup", "", "", 0),
    wrapper("nice", "", "n", 0),
    wrapper("ionice", "t", "cn", 0),
    wrapper("time", "alpv", "fo", 0),
    wrapper("timeout", "fpv", "ks", 1),
    wrapper("setsid", "cfw", "", 0),
    wrapper("stdbuf", "", "eio", 0),
    wrapper("caffeinate", "dimsu", "tw", 0),
    wrapper("sshpass", "ev", "dfPp", 0),
    wrapper(XARGS, "0oprtx", "adEIJLnPRSs", 0),
    wrapper("watch", "bcdegtwx", "nq", 0),
];

/// `xargs` flags whose value stands for the text it reads.
const XARGS_REPLACE_FLAGS: &[char] = &['I', 'J'];

/// How deep a script inside a script is followed.
const MAX_DEPTH: usize = 8;

/// Distinct hosts kept. A label shows one and a count.
const MAX_HOSTS: usize = 256;

/// Distinct hosts in the order they appear, the destination of each `ssh`
/// before the hosts it goes through. A host is lowercase and carries no user
/// name, port or path.
pub(super) fn ssh_hosts(command: &str) -> Vec<String> {
    let mut hosts = Hosts::default();
    hosts.script(command, Vec::new(), 0);
    hosts.0
}

#[derive(Default)]
struct Hosts(Vec<String>);

/// What is known about how a command is run.
#[derive(Default)]
struct Context<'w> {
    /// An option of a wrapper was not recognised, so the words after it may
    /// be read wrongly.
    unsure: bool,
    /// Run by `xargs`, which adds words that are not on the line.
    xargs: bool,
    /// The text `xargs` puts something else in place of.
    replaced: Option<&'w str>,
}

impl Hosts {
    fn add(&mut self, host: String) {
        if self.0.contains(&host) {
            return;
        }
        if self.0.len() < MAX_HOSTS {
            self.0.push(host);
        } else if !self.0.iter().any(|h| h == UNKNOWN_HOST) {
            self.0.push(UNKNOWN_HOST.to_string());
        }
    }

    fn add_unknown(&mut self) {
        self.add(UNKNOWN_HOST.to_string());
    }

    /// Every command in `text`. `stdin` goes to the first that could run it.
    fn script(&mut self, text: &str, stdin: Vec<String>, depth: usize) {
        if depth > MAX_DEPTH {
            self.add_unknown();
            return;
        }
        let mut commands = parse(text);
        let runs_stdin = |c: &Command| {
            let mut names = c.words.iter().map(program);
            names.any(|n| n == SSH || SHELLS.contains(&n.as_str()))
        };
        if let Some(reader) = commands.iter().position(runs_stdin) {
            commands[reader].stdin.extend(stdin);
        }
        for command in commands {
            self.command(&command, depth);
        }
    }

    fn command(&mut self, command: &Command, depth: usize) {
        for body in &command.substitutions {
            self.script(body, Vec::new(), depth + 1);
        }
        let mut words = command.words.as_slice();
        let mut context = Context::default();
        let mut wrapped = false;
        let name = loop {
            let command = without_assignments(words);
            // As arguments of `env`, assignments are split like any word.
            let assignments = &words[..words.len() - command.len()];
            context.unsure |= wrapped && assignments.iter().any(|w| w.splits);
            if assignments.iter().any(stores_ssh) {
                self.add_unknown();
            }
            let Some((head, rest)) = command.split_first() else {
                return;
            };
            let name = program(head);
            if KEYWORDS.contains(&head.text.as_str()) {
                words = rest;
            } else if name == COMMAND && has_lookup_flag(rest) {
                return;
            } else if let Some(w) = WRAPPERS.iter().find(|w| w.name == name) {
                words = unwrap(w, rest, &mut context);
                wrapped = true;
            } else {
                words = rest;
                break name;
            }
        };
        if name == SSH {
            self.ssh(words, &command.stdin, &context, depth);
        } else if name == EVAL {
            self.script(&joined(words), Vec::new(), depth + 1);
        } else if SHELLS.contains(&name.as_str()) {
            self.shell(name == SU, words, &command.stdin, depth);
        } else if DECLARATIONS.contains(&name.as_str()) {
            if words.iter().any(stores_ssh) {
                self.add_unknown();
            }
        } else if has_spaced_ssh(&name) {
            // `watch 'ssh h'` runs its one quoted argument as a script.
            self.script(&name, Vec::new(), depth + 1);
        } else if context.unsure || !(is_readonly_head(&name) || LISTS.contains(&name.as_str())) {
            // Some other program may run an `ssh` among its arguments, or
            // may not: `find -exec ssh h`, `apt install ssh curl`.
            if names_ssh(words) || gives_a_shell_ssh(words) {
                self.add_unknown();
            }
        }
    }

    fn shell(&mut self, is_su: bool, args: &[Word], stdin: &[String], depth: usize) {
        let mut args = args.iter();
        let mut takes_script = false;
        let mut reads_stdin = false;
        while let Some(word) = args.next() {
            let Some(flags) = word.text.strip_prefix(['-', '+']) else {
                if !takes_script {
                    if is_su {
                        continue;
                    }
                    if reads_stdin {
                        break;
                    }
                }
                // A script file is not read, only a `-c` script.
                if takes_script {
                    self.script(&word.text, Vec::new(), depth + 1);
                    // `bash -c '"$@"' _ ssh h` runs its later arguments.
                    if word.text.contains('$') && names_ssh(args.as_slice()) {
                        self.add_unknown();
                    }
                }
                return;
            };
            if flags.starts_with('-') {
                if SHELL_VALUE_FLAGS.contains(&word.text.as_str()) {
                    args.next();
                }
                continue;
            }
            takes_script |= flags.contains('c');
            reads_stdin |= flags.contains('s');
            if flags.contains(['o', 'O']) {
                args.next();
            }
        }
        for text in stdin {
            self.script(text, Vec::new(), depth + 1);
        }
    }

    fn ssh(&mut self, args: &[Word], stdin: &[String], context: &Context, depth: usize) {
        let ssh = Invocation::read(args);
        let replaced = |w: &Word| context.replaced.is_some_and(|r| w.text.contains(r));
        let in_reach = &args[..args.len() - ssh.command.len()];
        let unsure = ssh.unsure
            || context.unsure
            || in_reach.iter().any(replaced)
            // `xargs ssh h` appends words, and `ssh` still reads options there.
            || (context.xargs && ssh.command.is_empty());
        match ssh.host {
            Some(w) if !ssh.renamed && !w.unknown && !replaced(w) => {
                self.add(host_of(&w.text));
            }
            Some(_) => self.add_unknown(),
            None => {}
        }
        if unsure {
            self.add_unknown();
        }
        for hop in ssh.jumps.iter().flat_map(|j| j.split(',')) {
            if !hop.starts_with(PROXIED_HOST) {
                self.add(host_and_port(hop));
            }
        }
        for proxy in &ssh.proxies {
            let mut through = Hosts::default();
            through.script(proxy, Vec::new(), depth + 1);
            if through.0.is_empty() {
                through.add_unknown();
            }
            through.0.into_iter().for_each(|h| self.add(h));
        }
        // What it runs over there may go further.
        let remote = joined(ssh.command);
        if remote.is_empty() {
            for text in stdin {
                self.script(text, Vec::new(), depth + 1);
            }
        } else {
            self.script(&remote, stdin.to_vec(), depth + 1);
        }
    }
}

/// The arguments of one `ssh`, sorted by what they mean for the host.
#[derive(Default)]
struct Invocation<'w> {
    host: Option<&'w Word>,
    /// An option replaces the host that is written.
    renamed: bool,
    /// Some word may hold an option that could not be read.
    unsure: bool,
    /// `-J`, `ProxyJump` and `-W` values: hosts it goes through or on to.
    jumps: Vec<&'w str>,
    /// `ProxyCommand` values: commands run on this machine.
    proxies: Vec<&'w str>,
    /// The remote command.
    command: &'w [Word],
}

impl<'w> Invocation<'w> {
    fn read(args: &'w [Word]) -> Self {
        let mut ssh = Self::default();
        let mut rest = args;
        while let Some((word, after)) = rest.split_first() {
            let option = word.text.strip_prefix('-').filter(|o| !o.is_empty());
            // An expansion at the start may turn out to be an option.
            let may_be_option = word.splits || (word.unknown && word.text.starts_with('$'));
            match option {
                Some("-") => {
                    // Ends the options, before the host or after it.
                    let after = if ssh.host.is_none() {
                        ssh.host = after.first();
                        after.get(1..).unwrap_or_default()
                    } else {
                        after
                    };
                    ssh.command = after;
                    return ssh;
                }
                Some(cluster) => rest = ssh.options(word, cluster, after),
                // `ssh` reads options again after the host.
                None if ssh.host.is_none() => {
                    ssh.unsure |= word.splits;
                    ssh.host = Some(word);
                    rest = after;
                }
                None => {
                    ssh.unsure |= may_be_option;
                    ssh.command = rest;
                    return ssh;
                }
            }
        }
        ssh
    }

    /// Read a flag word (`-tp`, `-p22`) and return the words after it and its
    /// value.
    fn options(&mut self, word: &'w Word, cluster: &'w str, after: &'w [Word]) -> &'w [Word] {
        self.unsure |= word.splits;
        for (i, flag) in cluster.char_indices() {
            if SSH_FLAGS.contains(flag) {
                continue;
            }
            if !SSH_VALUE_FLAGS.contains(flag) {
                self.unsure = true;
                return after;
            }
            let attached = &cluster[i + flag.len_utf8()..];
            if !attached.is_empty() {
                self.value(flag, attached, word.unknown);
                return after;
            }
            let Some((value, after)) = after.split_first() else {
                return after;
            };
            self.unsure |= value.splits;
            self.value(flag, &value.text, value.unknown);
            return after;
        }
        after
    }

    fn value(&mut self, flag: char, value: &'w str, unknown: bool) {
        match flag {
            'J' | 'W' if value != NO_PROXY => self.jumps.push(value),
            'F' => self.renamed |= unknown || !NO_CONFIG.contains(&value),
            'o' => self.option(value, unknown),
            _ => {}
        }
    }

    /// `Key=value` or `Key value`, with the key in any case.
    fn option(&mut self, option: &'w str, unknown: bool) {
        let split = |c: char| c == '=' || c.is_whitespace();
        let option = option.trim_start();
        let (key, value) = option.split_once(split).unwrap_or((option, ""));
        let value = value.trim_start_matches(split);
        match key.to_ascii_lowercase().as_str() {
            "proxyjump" if value != NO_PROXY => self.jumps.push(value),
            "proxycommand" if value != NO_PROXY => self.proxies.push(value),
            "proxyjump" | "proxycommand" => {}
            key if NEUTRAL_OPTIONS.contains(&key) => {}
            // `-o $OPT`: the whole option is unread.
            _ if unknown => self.unsure = true,
            _ => self.renamed = true,
        }
    }
}

/// Skip `NAME=value` words. A `/` before the `=` makes the word a path.
pub(super) fn without_assignments(words: &[Word]) -> &[Word] {
    let is_assignment =
        |w: &&Word| matches!(w.text.split_once('='), Some((name, _)) if !name.contains('/'));
    &words[words.iter().take_while(is_assignment).count()..]
}

/// The program a command word names: `/usr/bin/ssh` is `ssh`. Lowercase, as
/// macOS finds `SSH` too.
fn program(word: &Word) -> String {
    let name = word.text.rsplit('/').next().unwrap_or_default();
    if has_spaced_ssh(&word.text) {
        return word.text.clone();
    }
    name.to_ascii_lowercase()
}

/// Is `text` a whole command line with an `ssh` in it, rather than a name?
fn has_spaced_ssh(text: &str) -> bool {
    text.contains(SSH) && text.contains(char::is_whitespace)
}

/// Is this `NAME=value` with an `ssh` command as its value?
fn stores_ssh(word: &Word) -> bool {
    let Some((_, value)) = word.text.split_once('=') else {
        return false;
    };
    let program = value.split_whitespace().next().unwrap_or_default();
    program.rsplit('/').next() == Some(SSH)
}

fn has_lookup_flag(args: &[Word]) -> bool {
    args.first()
        .is_some_and(|w| LOOKUP_FLAGS.contains(&w.text.as_str()))
}

/// Does an `ssh` with arguments stand among `words`?
fn names_ssh(words: &[Word]) -> bool {
    let but_last = words.len().saturating_sub(1);
    words[..but_last].iter().any(|w| program(w) == SSH)
}

/// `find -exec sh -c 'ssh h'`: a shell among `words`, and a script for it.
fn gives_a_shell_ssh(words: &[Word]) -> bool {
    words.iter().any(|w| SHELLS.contains(&program(w).as_str()))
        && words.iter().any(|w| has_spaced_ssh(&w.text))
}

fn joined(words: &[Word]) -> String {
    let texts: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
    texts.join(" ")
}

/// Drop the arguments of `wrapper` itself, up to the command it runs.
fn unwrap<'w>(wrapper: &Wrapper, args: &'w [Word], context: &mut Context<'w>) -> &'w [Word] {
    context.xargs |= wrapper.name == XARGS;
    let mut args = args;
    while let Some((word, after)) = args.split_first() {
        let Some(cluster) = word.text.strip_prefix('-') else {
            break;
        };
        args = after;
        if cluster == "-" {
            break;
        }
        context.unsure |= word.splits;
        for (i, flag) in cluster.char_indices() {
            if wrapper.flags.contains(flag) {
                continue;
            }
            if !wrapper.value_flags.contains(flag) {
                // `--user=x` is one word; anything else may take the next.
                context.unsure |= !(cluster.starts_with('-') && cluster.contains('='));
                break;
            }
            let attached = &cluster[i + flag.len_utf8()..];
            let value = if attached.is_empty() {
                let Some((value, after)) = args.split_first() else {
                    break;
                };
                args = after;
                context.unsure |= value.splits;
                value.text.as_str()
            } else {
                attached
            };
            if wrapper.name == XARGS && XARGS_REPLACE_FLAGS.contains(&flag) {
                context.replaced = Some(value);
            }
            break;
        }
    }
    let operands = wrapper.operands.min(args.len());
    context.unsure |= args[..operands].iter().any(|w| w.splits);
    &args[operands..]
}

/// `[user@]host` or `ssh://[user@]host[:port]` → `host`.
fn host_of(target: &str) -> String {
    match target.strip_prefix("ssh://") {
        Some(url) => host_and_port(url.trim_end_matches('/')),
        None => host_name(target.rsplit('@').next().unwrap_or(target)),
    }
}

/// `[user@]host[:port]`, the form jump hosts use, where an IPv6 address
/// stands in brackets.
fn host_and_port(target: &str) -> String {
    let t = target.strip_prefix("ssh://").unwrap_or(target);
    let t = t.rsplit('@').next().unwrap_or(t);
    if let Some((address, _)) = t.strip_prefix('[').and_then(|t| t.split_once(']')) {
        return host_name(address);
    }
    host_name(t.rsplit_once(':').map_or(t, |(host, _)| host))
}

/// `name` in lowercase, or [`UNKNOWN_HOST`] when it is neither a host name
/// nor an address, or looks like a secret. Checked before the lowercasing,
/// which would hide a secret from its pattern.
fn host_name(name: &str) -> String {
    let is_name = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if (is_name || name.parse::<Ipv6Addr>().is_ok()) && redact(name) == name {
        name.to_ascii_lowercase()
    } else {
        UNKNOWN_HOST.to_string()
    }
}

#[cfg(test)]
mod tests;
