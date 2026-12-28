//! Can MUR tell every command a typed text runs?
//!
//! Only whole lines of simple commands, each word written as it will be run,
//! count. Loops, redirections, substitutions and anything else not listed here
//! ask, so a trick nobody thought of is more likely a question than a gap.
//!
//! This is a policy, not a proof: shells differ, and a program can run a script
//! of its own. A longer `ONLY_READS`, `FILTERS` or `PLAIN` lets more through
//! unasked, so review a change to any of these as a security change.

use super::{Reason, words};

/// Programs that only read or print, so an argument the shell works out cannot
/// become a command. None may gain an option that runs or writes something.
const ONLY_READS: &[&str] = &[
    "cat", "cd", "cut", "df", "du", "echo", "grep", "head", "ls", "printenv", "ps", "pwd", "stat",
    "tail", "wc",
];

/// First words that open or continue a block in sh, bash, zsh, fish or csh.
const KEYWORDS: &[&str] = &[
    "and",
    "begin",
    "case",
    "coproc",
    "do",
    "done",
    "elif",
    "else",
    "end",
    "esac",
    "fi",
    "for",
    "foreach",
    "function",
    "if",
    "nocorrect",
    "noglob",
    "not",
    "or",
    "repeat",
    "select",
    "switch",
    "then",
    "time",
    "until",
    "while",
];

/// Words that build a command from text or give a name another meaning, wherever
/// they stand: after `alias ls=env`, `ls $x` runs `$x`.
const BUILDS_COMMANDS: &[&str] = &[
    "abbr",
    "alias",
    "autoload",
    "declare",
    "disable",
    "doskey",
    "enable",
    "eval",
    "functions",
    "hash",
    "iex",
    "invoke-expression",
    "nal",
    "nameref",
    "new-alias",
    "parallel",
    "sal",
    "set-alias",
    "typeset",
    "xargs",
    "zmodload",
];

/// Words that change what later typing becomes, wherever they stand. MUR judges
/// the text it sends, so the shell has to receive that same text: after
/// `bindkey -s x s`, `xudo` arrives as `sudo`; after `stty erase x`, so does
/// `lsxxsudo`; after `print -z sud`, so does `o`; after `setopt correct`, zsh
/// offers to run `sduo` as `sudo`.
const CHANGES_TYPING: &[&str] = &[
    "bind",
    "bindkey",
    "compctl",
    "compdef",
    "complete",
    "emulate",
    "print",
    "reset",
    "set",
    "set-psreadlinekeyhandler",
    "set-psreadlineoption",
    "setopt",
    "shopt",
    "stty",
    "tset",
    "unsetopt",
    "vared",
    "zle",
];

/// Words that leave a command behind for the shell to run by itself later,
/// wherever they stand: after `trap 'sh x' DEBUG`, `sh x` runs before every
/// later line, and `sched +1:00 sh x` runs it in an hour.
const RUNS_LATER: &[&str] = &["add-zsh-hook", "sched", "trap"];

/// Programs that hand a command to a system service, which runs it even after
/// the terminal is closed. Only as the program: `at` is an ordinary word, and
/// `cat /etc/crontab` only reads.
const SCHEDULES: &[&str] = &["at", "batch", "crontab"];

/// Programs and shell words that run the command after them as it is.
const PREFIXES: &[&str] = &[
    "builtin",
    "caffeinate",
    "command",
    "env",
    "exec",
    "gtimeout",
    "ionice",
    "nice",
    "nocorrect",
    "noglob",
    "nohup",
    "setsid",
    "stdbuf",
    "time",
    "timeout",
];

/// Besides `ONLY_READS`, what may stand after a `|` unasked: programs that never
/// run what they read. It is an allow-list because so much does: shells,
/// interpreters, `awk -f -`, `jq -f /dev/stdin`, `source /dev/stdin`, `psql`.
const FILTERS: &[&str] = &[
    "column", "egrep", "fgrep", "fold", "nl", "rev", "sort", "tac", "tr", "uniq",
];

/// Where a program after a `|` may be named by its path. `./grep` is any file.
const SYSTEM_DIRS: &[&str] = &["/bin/", "/usr/bin/"];

/// Words that give a variable another name when `-n` follows: after
/// `local -n p=PATH`, `p=/x` sets `PATH`. Only with an option, because
/// `/usr/local` and the like are ordinary words.
const DECLARES: &[&str] = &["export", "float", "integer", "local", "readonly"];

/// Variables that decide what later commands run, or that a shell runs by
/// itself. Setting one asks, however it is set: `PATH=/x`, `export PATH=/x`,
/// `setenv PATH /x`. Reading one, as in `echo $PATH`, does not.
const SETS_LATER: &[&str] = &[
    "BASH_ENV",
    "ENV",
    "IFS",
    "PATH",
    "PROMPT",
    "PROMPT_COMMAND",
    "PS0",
    "PS1",
    "PS2",
    "PS4",
    "SHELLOPTS",
    "ZDOTDIR",
    // How zsh and csh also spell PATH.
    "path",
];

/// The loader's variables: they can put code into every program started later.
const SETS_LATER_PREFIXES: &[&str] = &["LD_", "DYLD_"];

/// Besides letters and digits, what means itself to every shell.
const PLAIN: &str = "_-./:,@+=~";

/// One simple command.
#[derive(Default)]
struct Command {
    words: Vec<String>,
    /// Has a word that is more than its own text.
    worked_out: bool,
    piped_into: bool,
}

impl Command {
    fn is_clear(&self) -> bool {
        let Some(first) = self.words.first() else {
            return false;
        };
        let names = |list: &[&str]| {
            self.words
                .iter()
                .flat_map(|w| words(w))
                .any(|w| list.contains(&w.as_str()))
        };
        // At the start of a line `~C` and the like are for ssh itself. `~.` has
        // its own check.
        let ssh_escape = first.starts_with('~') && !first.starts_with("~/") && first != "~.";
        let asks = ssh_escape
            || KEYWORDS.contains(&first.as_str())
            || names(BUILDS_COMMANDS)
            || names(CHANGES_TYPING)
            || names(RUNS_LATER)
            || self.schedules()
            || self.renames_variable()
            || self
                .words
                .iter()
                .any(|w| sets_later(w) && (w.contains('=') || !self.only_reads()))
            || (self.piped_into && !self.only_filters());
        !asks
    }

    /// Never runs what is piped into it.
    fn only_filters(&self) -> bool {
        let Some(first) = self.words.first() else {
            return false;
        };
        let name = SYSTEM_DIRS
            .iter()
            .find_map(|dir| first.strip_prefix(dir))
            .unwrap_or(first);
        // `sort --compress-program=sh` hands its input to `sh`.
        let sort_option = name == "sort" && self.words.iter().any(|w| w.starts_with("--"));
        (ONLY_READS.contains(&name) || FILTERS.contains(&name)) && !sort_option
    }

    fn schedules(&self) -> bool {
        program_starts(&self.words)
            .into_iter()
            .any(|i| SCHEDULES.contains(&program_name(&self.words[i]).as_str()))
    }

    fn renames_variable(&self) -> bool {
        self.words
            .windows(2)
            .any(|w| DECLARES.contains(&w[0].as_str()) && w[1].starts_with(['-', '+']))
    }

    fn only_reads(&self) -> bool {
        self.words
            .first()
            .is_some_and(|w| ONLY_READS.contains(&w.as_str()))
    }
}

/// Does `word` name a variable that sets what later commands run, alone or
/// before a `=` or `+=`?
fn sets_later(word: &str) -> bool {
    let name = word.split_once('=').map_or(word, |(name, _)| name);
    let name = name.strip_suffix('+').unwrap_or(name);
    SETS_LATER.contains(&name) || SETS_LATER_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Why MUR cannot tell what `text` runs, `None` when it can.
pub(super) fn unclear(text: &str) -> Option<Reason> {
    let Some(body) = text.strip_suffix('\n') else {
        return Some(Reason::Unfinished);
    };
    body.split('\n').find_map(|line| match commands(line) {
        Err(reason) => Some(reason),
        Ok(commands) => {
            let clear = commands.iter().all(Command::is_clear)
                && (commands.iter().all(Command::only_reads)
                    || !commands.iter().any(|c| c.worked_out));
            (!clear).then_some(Reason::Unclear)
        }
    })
}

/// `command` with single spaces and without the keywords before it, so
/// `then make x` is `make x`. A keyword on its own stays.
pub(super) fn without_keywords(command: &str) -> String {
    let words: Vec<&str> = command.split_whitespace().collect();
    let start = words.iter().position(|w| !KEYWORDS.contains(w));
    words[start.unwrap_or(0)..].join(" ")
}

/// `command` once from each place its program may start, so `env X=1 make x`
/// is also `make x`.
pub(super) fn without_prefixes(command: &str) -> Vec<String> {
    let words: Vec<&str> = command.split_whitespace().collect();
    program_starts(&words)
        .into_iter()
        .map(|i| words[i..].join(" "))
        .collect()
}

/// Where in `words` the program may start, behind `X=1` and [`PREFIXES`].
/// Whether an option takes a value is not known, so both places count.
fn program_starts<S: AsRef<str>>(words: &[S]) -> Vec<usize> {
    let mut reached = vec![false; words.len() + 2];
    reached[0] = true;
    let mut starts = Vec::new();
    for (i, word) in words.iter().enumerate() {
        if !reached[i] {
            continue;
        }
        let word = word.as_ref();
        let option = i > 0 && word.starts_with('-');
        // The `5` of `timeout 5 make x`.
        let number = i > 0 && word.starts_with(|c: char| c.is_ascii_digit());
        if option || number || assigns(word) || PREFIXES.contains(&program_name(word).as_str()) {
            reached[i + 1] = true;
            reached[i + 2] |= option;
        } else {
            starts.push(i);
        }
    }
    starts
}

/// Is `word` `NAME=value` or `NAME+=value`?
fn assigns(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let name = name.strip_suffix('+').unwrap_or(name);
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The last part of a program's path, in lower case.
fn program_name(word: &str) -> String {
    word.rsplit('/').next().unwrap_or(word).to_ascii_lowercase()
}

/// The text of each command of `line`, `None` when it cannot be split.
pub(super) fn command_texts(line: &str) -> Option<Vec<String>> {
    let commands = commands(line).ok()?;
    Some(commands.iter().map(|c| c.words.join(" ")).collect())
}

/// The commands of one line, or why it cannot be split into them.
fn commands(line: &str) -> Result<Vec<Command>, Reason> {
    let mut done = Vec::new();
    let mut now = Command::default();
    let mut word: Option<String> = None;
    let mut chars = line.chars().peekable();
    // Does the last operator need a command after it?
    let mut wants_more = false;
    while let Some(c) = chars.next() {
        match c {
            ' ' => now.words.extend(word.take()),
            ';' | '&' | '|' => {
                let in_word = word.is_some();
                now.words.extend(word.take());
                let double = c != ';' && chars.next_if_eq(&c).is_some();
                // `a&b` is two commands for sh and one word for fish.
                if c == '&' && !double && in_word && chars.peek().is_some_and(|n| *n != ' ') {
                    return Err(Reason::Unclear);
                }
                let piped_into = c == '|' && !double;
                wants_more = piped_into || double;
                let next = Command {
                    piped_into,
                    ..Command::default()
                };
                // One with no words is not clear, so `|&` and `;;` ask.
                done.push(std::mem::replace(&mut now, next));
            }
            '\'' | '"' => {
                let word = word.get_or_insert_default();
                loop {
                    let q = chars.next().ok_or(Reason::Unfinished)?;
                    if q == c {
                        break;
                    }
                    match q {
                        // Escapes the quote in fish, but not in sh.
                        '\\' if c == '"' || chars.peek() == Some(&c) => {
                            return Err(Reason::Unclear);
                        }
                        '`' if c == '"' => return Err(Reason::Unclear),
                        '$' if c == '"' => variable(&mut chars)?,
                        _ => {}
                    }
                    // Quoted text may be a script: `sh -c 's$x'`.
                    now.worked_out |= !(is_plain(q) || q == ' ');
                    word.push(q);
                }
            }
            // `%` is a job for sh and a variable for Windows' cmd.
            '$' | '*' | '?' | '%' => {
                if c == '$' {
                    variable(&mut chars)?;
                }
                now.worked_out = true;
                word.get_or_insert_default().push(c);
            }
            c if is_plain(c) => word.get_or_insert_default().push(c),
            _ => return Err(Reason::Unclear),
        }
    }
    now.words.extend(word);
    if !now.words.is_empty() {
        done.push(now);
    } else if wants_more {
        return Err(Reason::Unfinished);
    }
    Ok(done)
}

/// Text that is not ASCII asks for itself, so it does not have to here.
fn is_plain(c: char) -> bool {
    c.is_ascii_alphanumeric() || PLAIN.contains(c) || !c.is_ascii()
}

/// After a `$`: only a plain name, not `$(`, `${` or `$'`.
fn variable(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Result<(), Reason> {
    chars
        .peek()
        .is_some_and(|c| c.is_ascii_alphabetic() || *c == '_')
        .then_some(())
        .ok_or(Reason::Unclear)
}
