//! `git` commands that throw away work git cannot give back: files that were
//! never committed, stashes, and branches that are not merged.
//!
//! An option that makes a command destructive counts wherever it is seen. One
//! that makes it harmless (`clean -n`, `restore --staged`) counts only when
//! every word before it is plain text, because it may be something else: in
//! `git clean -f -e -n` the `-n` is a file name, and the files are deleted.

use super::git_sub::{Sub, Word, after_redirection, find_in_layers, next_word};

/// How many words after a subcommand are read. A longer command asks.
const MAX_WORDS: usize = 256;
/// How many unreadable `git`s are passed over in search of a readable one.
const MAX_UNREADABLE: usize = 64;
const UNREADABLE: &str = "git <unreadable options>";

/// One subcommand, and how to read what follows it.
struct Rule {
    sub: &'static str,
    /// What the approval prompt names.
    trigger: &'static str,
    /// Letters whose value is the rest of the word, or else the next word.
    values: &'static str,
    /// Letters whose value can only be the rest of the word.
    attached: &'static str,
    /// Long options whose value is the next word when there is no `=`.
    long_values: &'static [&'static str],
    discards: fn(&Args) -> bool,
}

const PLAIN: Rule = Rule {
    sub: "",
    trigger: "",
    values: "",
    attached: "",
    long_values: &[],
    discards: |_| false,
};

const RULES: &[Rule] = &[
    // `-d` with `-f` is `-D`. Plain `-d` refuses to lose commits.
    Rule {
        sub: "branch",
        trigger: "git branch -D",
        attached: "ut",
        discards: |a| {
            let delete = a.letter("dD") || a.long("delete");
            a.unread || (delete && (a.letter("fD") || a.long("force")))
        },
        ..PLAIN
    },
    // Without `-f` git may still delete: `clean.requireForce` can be off.
    Rule {
        sub: "clean",
        trigger: "git clean",
        values: "e",
        long_values: &["exclude"],
        discards: |a| !a.is_dry_run(),
        ..PLAIN
    },
    Rule {
        sub: "prune",
        trigger: "git prune",
        long_values: &["expire"],
        discards: |a| !a.is_dry_run(),
        ..PLAIN
    },
    Rule {
        sub: "stash",
        trigger: "git stash drop",
        values: "m",
        long_values: &["message"],
        discards: |a| a.first_is(&["drop", "clear"]),
        ..PLAIN
    },
    Rule {
        sub: "reflog",
        trigger: "git reflog delete",
        discards: |a| a.first_is(&["delete", "drop", "expire"]),
        ..PLAIN
    },
    Rule {
        sub: "checkout",
        trigger: "git checkout",
        values: "bBU",
        attached: "t",
        long_values: &[
            "orphan",
            "conflict",
            "pathspec-from-file",
            "unified",
            "inter-hunk-context",
        ],
        discards: checkout_discards,
    },
    Rule {
        sub: "restore",
        trigger: "git restore",
        values: "sU",
        long_values: &[
            "source",
            "conflict",
            "pathspec-from-file",
            "unified",
            "inter-hunk-context",
        ],
        discards: |a| !a.only_unstages(),
        ..PLAIN
    },
    Rule {
        sub: "switch",
        trigger: "git switch -f",
        values: "cC",
        attached: "t",
        long_values: &["create", "force-create", "orphan", "conflict"],
        discards: |a| a.unread || a.letter("f") || a.long("force") || a.long("discard-changes"),
    },
    Rule {
        sub: "reset",
        trigger: "git reset --hard",
        discards: |a| a.unread || a.long("hard") || a.long("merge"),
        ..PLAIN
    },
    // `--stdin` reads deletions that are not in the command.
    Rule {
        sub: "update-ref",
        trigger: "git update-ref -d",
        values: "m",
        discards: |a| {
            let to_zero = a.names.get(1).is_some_and(|id| is_zero_id(id));
            a.unread || a.letter("d") || a.long("stdin") || to_zero
        },
        ..PLAIN
    },
    Rule {
        sub: "worktree",
        trigger: "git worktree remove -f",
        discards: |a| a.first_is(&["remove"]) && (a.unread || a.letter("f") || a.long("force")),
        ..PLAIN
    },
    Rule {
        sub: "checkout-index",
        trigger: "git checkout-index -f",
        discards: |a| a.unread || a.letter("f") || a.long("force"),
        ..PLAIN
    },
    Rule {
        sub: "read-tree",
        trigger: "git read-tree --reset",
        discards: |a| a.unread || (a.long("reset") && a.letter("u")),
        ..PLAIN
    },
];

/// What in `text` throws work away, if anything does. `text` is the command as
/// written, because case tells `-D` from `-d`.
pub(super) fn discarding_command(text: &str) -> Option<&'static str> {
    let mut unreadable = 0;
    find_in_layers(text, |sub| match sub {
        Sub::Named { word, args } => {
            let rule = RULES.iter().find(|r| word.is(r.sub))?;
            (rule.discards)(&Args::read(&word, args, rule)).then_some(rule.trigger)
        }
        Sub::Unreadable => {
            unreadable += 1;
            (unreadable > MAX_UNREADABLE).then_some(UNREADABLE)
        }
        Sub::Alias => None,
    })
}

/// `git checkout` both switches branches, which keeps changed files, and
/// restores files, which does not. A lone word may be either, and counts as a
/// file only when it looks like one.
fn checkout_discards(args: &Args) -> bool {
    let forced = args.letter("fp23")
        || ["force", "patch", "ours", "theirs", "pathspec-from-file"]
            .iter()
            .any(|name| args.long(name));
    // With nothing after it, `xargs` supplies the names.
    let bare = args.names.is_empty() && args.options.is_empty();
    args.unread
        || forced
        || bare
        || args.separator
        || args.names.len() > 1
        || args.names.iter().any(|n| is_path(n))
}

/// Is this a path rather than a branch? Git allows no branch name that starts
/// with `.`, ends in `/` or `.lock`, or holds `:`, `*`, `?` or `[`. A file
/// extension is a guess, which at worst asks about a branch named like a file.
fn is_path(name: &str) -> bool {
    if name.starts_with(['.', ':']) || name.ends_with('/') || name.contains(['*', '?', '[']) {
        return true;
    }
    let file = name.rsplit('/').next().unwrap_or(name);
    file.rsplit_once('.').is_some_and(|(stem, extension)| {
        // `1.x` is a release branch.
        let version = stem.ends_with(|c: char| c.is_ascii_digit()) && extension.len() == 1;
        !extension.is_empty() && !version && extension.chars().all(|c| c.is_ascii_alphabetic())
    })
}

/// The all-zero id, which tells `update-ref` to delete.
fn is_zero_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c == '0')
}

struct Opt {
    /// `-x` as `x`, `--name=value` as `--name`.
    name: String,
    /// Git reads this word as this option, whatever the shell expands.
    sure: bool,
}

/// The words after a subcommand, sorted the way git's option parser does it.
#[derive(Default)]
struct Args {
    options: Vec<Opt>,
    names: Vec<String>,
    /// The first name up to its first quote; see [`Word::lead`].
    first_lead: Option<String>,
    /// There is a `--`.
    separator: bool,
    /// Too long to read to the end.
    unread: bool,
}

impl Args {
    fn read(sub: &Word<'_>, mut rest: &str, rule: &Rule) -> Self {
        let mut args = Self {
            unread: sub.cut,
            ..Self::default()
        };
        // Past an unclosed quote the words belong to the script's caller.
        let mut outside = sub.open;
        let mut sure = !sub.open && is_plain(sub.raw);
        let mut is_value = false;
        for _ in 0..MAX_WORDS {
            let Some(word) = next_word(rest) else {
                // A redirection may stand between the words of a command.
                match after_redirection(rest) {
                    Some(after) => rest = after,
                    None => return args,
                }
                sure = false;
                continue;
            };
            rest = word.rest;
            if word.raw.starts_with('#') {
                return args;
            }
            // The `2` of `2>file`.
            if rest.starts_with(['<', '>']) && word.raw.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            sure &= is_plain(word.raw);
            if !std::mem::take(&mut is_value) {
                let value = word.value();
                let lead = word.lead().filter(|l| *l != value);
                if value == "--" || lead == Some("--") {
                    if !outside {
                        args.separator = true;
                        args.add_names(rest);
                    }
                    return args;
                }
                if value.len() > 1 && value.starts_with('-') {
                    is_value = args.add_options(&value, sure, rule);
                } else if !outside {
                    if args.names.is_empty() {
                        args.first_lead = lead.map(str::to_string);
                    }
                    args.names.push(value);
                }
                // The start of `-f" "x"` is an option of the script it ends.
                if let Some(lead) = lead {
                    if lead.len() > 1 && lead.starts_with('-') {
                        args.add_options(lead, false, rule);
                    } else if !outside && is_path(lead) {
                        args.names.push(lead.to_string());
                    }
                }
            }
            if word.cut {
                break;
            }
            outside |= word.open;
            sure &= !word.open;
        }
        args.unread = true;
        args
    }

    /// Everything after `--` is a name.
    fn add_names(&mut self, mut rest: &str) {
        while let Some(word) = next_word(rest).filter(|_| self.names.len() < MAX_WORDS) {
            self.names.push(word.value());
            if word.cut || word.open {
                return;
            }
            rest = word.rest;
        }
    }

    /// Adds the options in one word. True when the next word is their value.
    fn add_options(&mut self, word: &str, sure: bool, rule: &Rule) -> bool {
        if let Some(long) = word.strip_prefix("--") {
            let name = long.split('=').next().unwrap_or(long);
            self.options.push(Opt {
                name: format!("--{name}"),
                sure,
            });
            return !long.contains('=') && rule.long_values.iter().any(|v| v.starts_with(name));
        }
        let mut letters = word.chars().skip(1);
        while let Some(letter) = letters.next() {
            self.options.push(Opt {
                name: letter.to_string(),
                sure,
            });
            if rule.attached.contains(letter) {
                return false;
            }
            if rule.values.contains(letter) {
                return letters.next().is_none();
            }
        }
        false
    }

    fn letter(&self, any: &str) -> bool {
        self.options.iter().any(|o| any.contains(o.name.as_str()))
    }

    fn long(&self, name: &str) -> bool {
        self.options.iter().any(|o| o.is_long(name))
    }

    fn first_is(&self, any: &[&str]) -> bool {
        [self.names.first(), self.first_lead.as_ref()]
            .into_iter()
            .flatten()
            .any(|n| any.contains(&n.as_str()))
    }

    fn is_dry_run(&self) -> bool {
        !self.unread && self.is_on("n", "dry-run")
    }

    /// `git restore --staged` takes changes out of the index and leaves the
    /// files alone.
    fn only_unstages(&self) -> bool {
        !self.unread && self.is_on("S", "staged") && !self.letter("W") && !self.long("worktree")
    }

    /// Is an option surely given, and not undone by a later `--no-…`?
    fn is_on(&self, letter: &str, name: &str) -> bool {
        let undone = format!("no-{name}");
        self.options.iter().fold(false, |on, o| {
            !o.is_long(&undone) && (on || (o.sure && (o.name == letter || o.is_long(name))))
        })
    }
}

impl Opt {
    /// Git accepts a long option cut short: `--forc`.
    fn is_long(&self, name: &str) -> bool {
        self.name
            .strip_prefix("--")
            .is_some_and(|n| !n.is_empty() && name.starts_with(n))
    }
}

/// Does the shell pass this on as written: no quotes, variables or globs?
fn is_plain(raw: &str) -> bool {
    raw.chars()
        .all(|c| c.is_alphanumeric() || "-_./=:,@+%~^".contains(c))
}
