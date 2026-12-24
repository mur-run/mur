//! Which hosts does a shell command reach over `ssh`? For labels only.
//!
//! `dest` answers a stricter question — may this be granted? — and refuses
//! every line it cannot fully model, which is exactly the kind of line a
//! human is asked about. This scan reads any line and decides nothing. Its
//! one rule: a name is shown only when it was read exactly, and an `ssh`
//! whose host could be something else adds [`UNKNOWN_HOST`].
//!
//! An `ssh` stored in a variable (`S="ssh -v"; $S h`) is unknown too: where
//! the variable is used is not followed. A command whose name is an expansion
//! (`$X h`) could be an `ssh`, so it adds [`UNKNOWN_HOST`] once some host is
//! named; with no host to mistake it for, it adds nothing. The same goes for
//! text that bash may split in another way (`((x=1<<E))`, `"${x#'}"`), and for
//! a heredoc with an `ssh` command in it whose reader may be a shell
//! (`{ bash; } <<E`, `source /dev/stdin <<E`).
//!
//! Not seen, even next to a host that was read: an `ssh` in a script file, in
//! text piped into a shell (`cat <<E | bash`), in a quoted string that a
//! program other than a shell runs (`tmux new 'ssh h'`, `trap`, `flock -c`,
//! `fish -c`), or one that a program starts by itself (`scp`, `git`). Not told
//! apart: what `~/.ssh/config` or a control socket makes of a name.

use std::cell::OnceCell;
use std::net::Ipv6Addr;

use super::redact;
use super::shell_words::{Command, Word, parse};
use crate::hitl::bash_class::is_readonly_head;
use crate::hitl::dest::is_blank;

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
const PROXIED_HOSTS: &[&str] = &["[%h]", "%h"];
const PROXIED_PORT: &str = "%p";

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
const DECLARATIONS: &[&str] = &["alias", "export", "declare", "typeset", "local", "readonly"];

/// Wrappers that start a shell when given one of these flags and no command.
const SHELL_WRAPPERS: &[&str] = &["sudo", "doas"];
const SHELL_WRAPPER_FLAGS: &[char] = &['s', 'i'];
const SHELL_WRAPPER_LONG_FLAGS: &[&str] = &["--shell", "--login"];

const EVAL: &str = "eval";
const XARGS: &str = "xargs";
/// `command -v ssh` looks a command up instead of running it.
const COMMAND: &str = "command";
const LOOKUP_FLAGS: &[&str] = &["-v", "-V"];
/// Programs that print where a command is.
const LOOKUPS: &[&str] = &["which", "type", "whence", "where"];

/// Heads that hold a glob character but are read exactly.
const TESTS: &[&str] = &["[", "[["];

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
    if hosts.unread_command && !hosts.found.is_empty() {
        hosts.add_unknown();
    }
    hosts.found
}

#[derive(Default)]
struct Hosts {
    found: Vec<String>,
    /// Some command is named by an expansion, or was not seen at all, so it
    /// may be an `ssh`.
    unread_command: bool,
}

/// What is known about how a command is run.
#[derive(Default)]
struct Context<'w> {
    /// An option of a wrapper was not recognised, so the words after it may
    /// be read wrongly.
    unsure: bool,
    /// Without a command, a wrapper starts a shell (`sudo -s`).
    shell: bool,
    /// An option that was not recognised holds an `ssh` (`env -S'ssh h'`).
    ssh_in_option: bool,
    /// Run by `xargs`, which adds words that are not on the line.
    xargs: bool,
    /// The text `xargs` puts something else in place of.
    replaced: Option<&'w str>,
}

impl Hosts {
    fn add(&mut self, host: String) {
        if self.found.contains(&host) {
            return;
        }
        if self.found.len() < MAX_HOSTS {
            self.found.push(host);
        } else if !self.found.iter().any(|h| h == UNKNOWN_HOST) {
            self.found.push(UNKNOWN_HOST.to_string());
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
        if !stdin.is_empty() {
            let runs_it = |c: &Command| !only_reads(c) && may_run_stdin(&c.words);
            let reader = commands
                .iter()
                .position(runs_it)
                .or_else(|| commands.iter().position(|c| !only_reads(c)));
            if let Some(reader) = reader {
                commands[reader].stdin.extend(stdin);
            }
        }
        for command in commands {
            self.command(&command, depth);
        }
    }

    /// `stdin` goes to a program that may be a shell, or run one.
    fn unread_stdin(&mut self, stdin: &[String], depth: usize) {
        for text in stdin {
            let mut inside = Hosts::default();
            inside.script(text, Vec::new(), depth + 1);
            self.unread_command |=
                !inside.found.is_empty() || (inside.unread_command && mentions_ssh(text));
        }
    }

    fn command(&mut self, command: &Command, depth: usize) {
        self.unread_command |= command.misread;
        for body in &command.substitutions {
            self.script(body, Vec::new(), depth + 1);
        }
        // Asked again after every keyword and wrapper, but parsed only once.
        let looked_up = OnceCell::new();
        let looks_up = || *looked_up.get_or_init(|| looks_up_ssh(&command.substitutions));
        let stdin = command.stdin.as_slice();
        let mut words = command.words.as_slice();
        let mut context = Context::default();
        let mut wrapped = false;
        let name = loop {
            let command = without_assignments(words);
            // As arguments of `env`, assignments are split like any word.
            let assignments = &words[..words.len() - command.len()];
            context.unsure |= wrapped && assignments.iter().any(|w| w.splits);
            if assignments.iter().any(stores_ssh)
                || (assignments.iter().any(|w| w.unknown) && looks_up())
            {
                self.add_unknown();
            }
            let Some((head, rest)) = command.split_first() else {
                if context.shell {
                    for text in stdin {
                        self.script(text, Vec::new(), depth + 1);
                    }
                } else {
                    // The redirection of a group: `( bash ) <<E`.
                    self.unread_stdin(stdin, depth);
                }
                return;
            };
            if is_unread_name(head, rest) {
                self.unread_command = true;
                if mentions_ssh(&head.text) || looks_up() {
                    self.add_unknown();
                }
            }
            let name = program(head);
            if KEYWORDS.contains(&head.text.as_str()) {
                words = rest;
            } else if name == COMMAND && has_lookup_flag(rest) {
                return;
            } else if let Some(w) = WRAPPERS.iter().find(|w| w.name == name) {
                words = unwrap(w, rest, &mut context);
                wrapped = true;
                if std::mem::take(&mut context.ssh_in_option) {
                    self.add_unknown();
                }
            } else {
                words = rest;
                break name;
            }
        };
        if name == SSH {
            self.ssh(words, stdin, &context, depth);
        } else if name == EVAL {
            self.script(&joined(words), stdin.to_vec(), depth + 1);
        } else if SHELLS.contains(&name.as_str()) {
            self.shell(name == SU, words, stdin, depth);
        } else if DECLARATIONS.contains(&name.as_str()) {
            if words.iter().any(stores_ssh) || (words.iter().any(|w| w.unknown) && looks_up()) {
                self.add_unknown();
            }
        } else if has_spaced_ssh(&name) {
            // `watch 'ssh h'` runs its one quoted argument as a script.
            self.script(&name, stdin.to_vec(), depth + 1);
        } else if context.unsure || !(is_readonly_head(&name) || LISTS.contains(&name.as_str())) {
            // Some other program may run an `ssh` among its arguments, or
            // may not: `find -exec ssh h`, `apt install ssh curl`.
            if names_ssh(words) || gives_a_shell_ssh(words) {
                self.add_unknown();
            }
            self.unread_stdin(stdin, depth);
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
                if !takes_script {
                    // The file may be `/dev/stdin`.
                    self.unread_stdin(stdin, depth);
                } else {
                    self.script(&word.text, stdin.to_vec(), depth + 1);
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
            if !is_proxied_host(hop) {
                self.add(host_and_port(hop));
            }
        }
        for proxy in &ssh.proxies {
            let mut through = Hosts::default();
            through.script(proxy, Vec::new(), depth + 1);
            if through.found.is_empty() {
                through.add_unknown();
            }
            self.unread_command |= through.unread_command;
            through.found.into_iter().for_each(|h| self.add(h));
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
            // The brackets of `[%h]:%p` are an address, not a glob.
            self.unsure |= value.splits && !(flag == 'W' && is_proxied_host(&value.text));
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
    text.contains(SSH) && text.contains(|c| is_blank(c) || c == '\n')
}

/// Is this `NAME=value` with an `ssh` command somewhere in its value? Any
/// word counts: `sshpass -e ssh`, `sudo ssh`, `${SSH:-ssh}`.
fn stores_ssh(word: &Word) -> bool {
    word.text
        .split_once('=')
        .is_some_and(|(_, value)| mentions_ssh(value))
}

/// Is one of the words in `text`, read as a script, a program named `ssh`?
fn mentions_ssh(text: &str) -> bool {
    text.split(|c: char| c.is_whitespace() || "'\"`;|&(){}<>,".contains(c))
        // The default in `${SSH:-ssh}`.
        .map(|w| w.rsplit_once(":-").map_or(w, |(_, default)| default))
        .filter_map(|w| w.rsplit('/').next())
        .any(|name| name.eq_ignore_ascii_case(SSH))
}

/// Could the command `head` names be something else than it reads? In
/// `"$DIR/tool"` the expansion only says where the program is.
fn is_unread_name(head: &Word, args: &[Word]) -> bool {
    let text = head.text.as_str();
    // An unclosed quote leaves a word that is unknown and empty.
    if !head.unknown || text.is_empty() || TESTS.contains(&text) {
        return false;
    }
    // A `case` pattern (`a*)`) reads as a command without arguments.
    if args.is_empty() && !text.contains(['$', '{']) {
        return false;
    }
    let name = text.rsplit('/').next().unwrap_or_default();
    let is_plain = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'));
    head.splits || !is_plain
}

/// Does one of these scripts print the path of `ssh`, as `$(which ssh)` does?
fn looks_up_ssh(scripts: &[&str]) -> bool {
    scripts.iter().flat_map(|s| parse(s)).any(|c| {
        let Some((head, args)) = c.words.split_first() else {
            return false;
        };
        let name = program(head);
        let is_lookup =
            LOOKUPS.contains(&name.as_str()) || (name == COMMAND && has_lookup_flag(args));
        is_lookup && args.iter().any(|w| program(w) == SSH)
    })
}

/// Is `target` the host of the outer `ssh`, with or without a port, and
/// nothing more? `%h.evil.com` is another host.
fn is_proxied_host(target: &str) -> bool {
    let is_port =
        |p: &str| p == PROXIED_PORT || (!p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    PROXIED_HOSTS
        .iter()
        .find_map(|h| target.strip_prefix(h))
        .is_some_and(|rest| rest.is_empty() || rest.strip_prefix(':').is_some_and(is_port))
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

/// Is this a command that takes its input as data: `cat > f <<E`?
fn only_reads(command: &Command) -> bool {
    without_assignments(&command.words)
        .first()
        .is_some_and(|head| !head.unknown && is_readonly_head(&program(head)))
}

/// Do `words` name a program that runs what it reads: `ssh`, a shell, or
/// `sudo -s`?
fn may_run_stdin(words: &[Word]) -> bool {
    let names = |list: &[&str]| words.iter().any(|w| list.contains(&program(w).as_str()));
    names(&[SSH])
        || names(SHELLS)
        || (names(SHELL_WRAPPERS) && words.iter().any(|w| is_shell_flag(&w.text)))
}

/// Does this option of a [`SHELL_WRAPPERS`] program ask for a shell?
fn is_shell_flag(option: &str) -> bool {
    match option.strip_prefix('-') {
        Some(long) if long.starts_with('-') => SHELL_WRAPPER_LONG_FLAGS.contains(&option),
        Some(cluster) => cluster.contains(SHELL_WRAPPER_FLAGS),
        None => false,
    }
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
        context.shell |= SHELL_WRAPPERS.contains(&wrapper.name) && is_shell_flag(&word.text);
        for (i, flag) in cluster.char_indices() {
            if wrapper.flags.contains(flag) {
                continue;
            }
            if !wrapper.value_flags.contains(flag) {
                // `--user=x` is one word; anything else may take the next.
                context.unsure |= !(cluster.starts_with('-') && cluster.contains('='));
                context.ssh_in_option |= has_spaced_ssh(cluster);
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
