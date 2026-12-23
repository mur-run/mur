//! Which hosts does a shell command reach over `ssh`? For labels only.
//!
//! `dest` answers a stricter question — may this be granted? — and refuses
//! every line it cannot fully model, which is exactly the kind of line a
//! human is asked about. This scan is best effort instead: it names what it
//! can read, says [`UNKNOWN_HOST`] when it cannot, and decides nothing.
//! Not seen: an `ssh` hidden in a variable or a script file, one run by
//! `find -exec` or as another `ssh`'s remote command, a partly quoted
//! `s"s"h`, `scp`, `rsync`. The reverse also happens: quoted text such as
//! `echo 'x; ssh h'` is reported although nothing runs it. For a label an
//! extra host is the safer mistake.

use crate::hitl::dest::SSH_FLAGS_WITH_VALUE;

/// Shown for an `ssh` whose destination is not a literal host name.
pub(super) const UNKNOWN_HOST: &str = "?";

/// Value-taking `ssh` flags that `dest` has no need to know.
const MORE_FLAGS_WITH_VALUE: &[&str] = &["-B", "-e", "-I", "-O", "-P", "-w"];

/// `-o HostName=…` connects somewhere other than the name on the line.
const HOST_OVERRIDE: &str = "hostname";

/// Words that run the command after them, so `ssh` need not come first.
const WRAPPERS: &[&str] = &[
    "sudo", "doas", "exec", "command", "env", "nohup", "nice", "time", "timeout", "sshpass",
    "xargs", "eval", "if", "then", "else", "do", "while", "until", "!",
];

/// Shells whose `-c` argument is a script.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh"];

const EVAL: &str = "eval";

const SSH: &str = "ssh";

/// How many `ssh` words are looked at. Each look can read the whole command,
/// so without a bound a long one would stall the approval it is shown in.
const MAX_SSH_WORDS: usize = 256;

/// Distinct hosts in the order they appear. A host is lowercase and carries
/// no user name, port or path.
pub(super) fn ssh_hosts(command: &str) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    let words = command.match_indices(SSH).filter(|(at, _)| {
        command[at + SSH.len()..]
            .starts_with(|c: char| c.is_whitespace() || matches!(c, '\'' | '"'))
    });
    for (n, (at, _)) in words.enumerate() {
        let host = if n < MAX_SSH_WORDS {
            args_of_ssh_at(command, at).and_then(destination_in)
        } else {
            Some(UNKNOWN_HOST.to_string())
        };
        let Some(host) = host else {
            continue;
        };
        if !hosts.contains(&host) {
            hosts.push(host);
        }
        if n >= MAX_SSH_WORDS {
            break;
        }
    }
    hosts
}

/// What follows an `ssh` a shell would run, and the quote it sits in, if any.
type Args<'a> = (&'a str, Option<char>);

/// The arguments of the `ssh` at byte `at`, or `None` when that text is not a
/// command word.
fn args_of_ssh_at(command: &str, at: usize) -> Option<Args<'_>> {
    let (before, after) = (&command[..at], &command[at + SSH.len()..]);
    let segment = &before[segment_start(before)..];
    // Judged from the segment alone, so an apostrophe in an earlier line
    // (heredoc text, a comment) cannot flip it.
    let (lead, after, quote) = match open_quote(segment) {
        Some((q, c)) => match after.strip_prefix(c) {
            // `"ssh" h`: only the command word is quoted.
            Some(rest) if !segment[q..].contains(char::is_whitespace) => {
                return (rest.starts_with(char::is_whitespace)
                    && is_dir(&segment[q + 1..])
                    && runs_next_word(&segment[..q]))
                .then_some((rest, None));
            }
            _ if runs_script(&segment[..q]) => (&segment[q + 1..], after, Some(c)),
            _ => return None,
        },
        None => (segment, after, open_quote(before).map(|(_, c)| c)),
    };
    // The part of the command word before `ssh`: `/usr/bin/`, or the `\\`
    // that bypasses an alias.
    let dir = lead.rsplit(char::is_whitespace).next().unwrap_or_default();
    let lead = &lead[..lead.len() - dir.len()];
    let dir = dir.strip_prefix('\\').unwrap_or(dir);
    (after.starts_with(char::is_whitespace) && is_dir(dir) && runs_next_word(lead))
        .then_some((after, quote))
}

/// Byte offset just past the last operator that starts a new command. `{`
/// groups only before whitespace, so `xargs -I{}` is not one.
fn segment_start(before: &str) -> usize {
    before
        .char_indices()
        .rev()
        .find(|&(i, c)| match c {
            '{' => before[i + 1..].starts_with(char::is_whitespace),
            _ => matches!(c, ';' | '|' | '&' | '(' | '`' | '\n'),
        })
        .map_or(0, |(i, _)| i + 1)
}

/// The quote still open at the end of `s`, and where it opened.
fn open_quote(s: &str) -> Option<(usize, char)> {
    let mut open: Option<(usize, char)> = None;
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match (open, c) {
            (Some((_, '\'')), '\\') => {}
            (_, '\\') => {
                chars.next();
            }
            (Some((_, q)), _) if c == q => open = None,
            (None, '\'' | '"') => open = Some((i, c)),
            _ => {}
        }
    }
    open
}

fn is_dir(prefix: &str) -> bool {
    prefix.is_empty() || prefix.ends_with('/')
}

/// The first word of `lead` that is not a `NAME=value` prefix.
fn head(lead: &str) -> Option<&str> {
    lead.split_whitespace().find(|w| !w.contains('='))
}

/// Would a shell run the word that comes right after `lead`?
fn runs_next_word(lead: &str) -> bool {
    head(lead).is_none_or(|w| WRAPPERS.contains(&w))
}

fn is_shell(word: &str) -> bool {
    SHELLS.contains(&word.rsplit('/').next().unwrap_or(word))
}

/// Is the quoted word right after `lead` a script (`bash -c '…'`, `eval '…'`)?
fn runs_script(lead: &str) -> bool {
    let Some(last) = lead.split_whitespace().next_back() else {
        return false;
    };
    if last == EVAL {
        return runs_next_word(lead);
    }
    let script_flag = last.starts_with('-') && !last.starts_with("--") && last.contains('c');
    script_flag
        && head(lead).is_some_and(|w| is_shell(w) || WRAPPERS.contains(&w))
        && lead.split_whitespace().any(is_shell)
}

/// [`destination`], reading no further than the quote the `ssh` sits in. A
/// stray apostrophe earlier on can make that quote wrong, so when nothing is
/// found before it the whole rest is read instead.
fn destination_in((args, quote): Args<'_>) -> Option<String> {
    quote
        .and_then(|q| destination(until_quote(args, q)))
        .or_else(|| destination(args))
}

/// `s` up to the `quote` that closes it, or all of it.
fn until_quote(s: &str, quote: char) -> &str {
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        if c == quote {
            return &s[..i];
        }
        if c == '\\' && quote == '"' {
            chars.next();
        }
    }
    s
}

/// Does this flag word take the next word as its value? Flags cluster
/// (`-tl root`), and a value may be attached instead (`-p22`).
fn takes_next_word(word: &str) -> bool {
    let mut flags = word.chars().skip(1);
    let takes_value = |c: char| {
        SSH_FLAGS_WITH_VALUE
            .iter()
            .chain(MORE_FLAGS_WITH_VALUE)
            .any(|f| f.ends_with(c))
    };
    flags.any(takes_value) && flags.next().is_none()
}

/// The destination of the `ssh` whose arguments start `args`. `None` when it
/// has none (`ssh -V`).
fn destination(args: &str) -> Option<String> {
    let words = words(args);
    let mut words = words.iter().map(String::as_str);
    let mut overridden = false;
    while let Some(w) = words.next() {
        if !w.starts_with('-') {
            return Some(if overridden {
                UNKNOWN_HOST.to_string()
            } else {
                host_of(w)
            });
        }
        overridden |= w.to_ascii_lowercase().contains(HOST_OVERRIDE);
        if takes_next_word(w) {
            let value = words.next()?;
            overridden |= value.to_ascii_lowercase().contains(HOST_OVERRIDE);
        }
    }
    None
}

/// `[ssh://][user@]host[:port]` → `host`, or [`UNKNOWN_HOST`] when anything
/// but host-name characters is left (`$H`, a substitution).
fn host_of(target: &str) -> String {
    let t = target.strip_prefix("ssh://").unwrap_or(target);
    let t = t.rsplit('@').next().unwrap_or(t);
    let t = t.split([':', '/']).next().unwrap_or(t);
    let literal = !t.is_empty()
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if literal {
        t.to_ascii_lowercase()
    } else {
        UNKNOWN_HOST.to_string()
    }
}

/// The words of one simple command, quotes removed, up to the operator or
/// newline that ends it. An unclosed quote runs to the end.
fn words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => cur.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                cur.get_or_insert_default();
            }
            (None, '\\') => match chars.next() {
                // A continued line is still the same command.
                Some('\n') | None => out.extend(cur.take()),
                Some(n) => cur.get_or_insert_default().push(n),
            },
            (None, ';' | '|' | '&' | '<' | '>' | ')' | '`' | '\n') => break,
            (None, _) if c.is_whitespace() => out.extend(cur.take()),
            (None, _) => cur.get_or_insert_default().push(c),
        }
    }
    out.extend(cur);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn hosts(cmd: &str, want: &[&str]) {
        assert_eq!(ssh_hosts(cmd), want, "{cmd}");
    }

    #[test]
    fn finds_the_destination_past_options() {
        hosts("ssh h1 ls", &["h1"]);
        hosts(
            "ssh -o BatchMode=yes -p 22 bob@Web.example.com ls",
            &["web.example.com"],
        );
        hosts("ssh -o \"ProxyCommand nc a b\" ssh://bob@h:22 ls", &["h"]);
        hosts("ssh -tt \\\n  -e none h ls", &["h"]);
    }

    #[test]
    fn finds_ssh_wherever_a_command_starts() {
        hosts("cd x && ssh a ls; /usr/bin/ssh b ls", &["a", "b"]);
        hosts("X=1 timeout 60 ssh a ls | cat", &["a"]);
        hosts("sshpass -p s3cret ssh a", &["a"]);
        hosts("for i in 1 2; do ssh a ls; done; ssh a pwd", &["a"]);
        hosts("echo $(ssh a hostname)", &["a"]);
    }

    #[test]
    fn a_destination_it_cannot_read_is_unknown() {
        hosts("ssh \"$H\" ls", &[UNKNOWN_HOST]);
        hosts("ssh $OPTS a ls", &[UNKNOWN_HOST]);
        hosts("ssh -o HostName=b a ls", &[UNKNOWN_HOST]);
        hosts("ssh -oHostName=b a ls", &[UNKNOWN_HOST]);
    }

    #[test]
    fn ignores_ssh_that_is_not_run() {
        hosts("grep ssh Hunter2x", &[]);
        hosts("ls ~/.ssh /etc/ssh x", &[]);
        hosts("ssh-keygen -t ed25519", &[]);
        hosts("ssh -V", &[]);
    }

    /// Whitespace wider than one byte used to be cut mid-character.
    #[test]
    fn wide_whitespace_before_ssh_does_not_panic() {
        hosts("sudo id;\u{3000}ssh h", &["h"]);
        hosts("sudo\u{a0}ssh h", &["h"]);
        hosts("echo '你好\u{3000}ssh h'", &[]);
    }

    #[test]
    fn a_clustered_flag_consumes_its_value() {
        hosts("ssh -tl root evil.com", &["evil.com"]);
        hosts("ssh -vp 22 evil.com", &["evil.com"]);
        hosts("ssh -vp22 evil.com", &["evil.com"]);
        hosts("ssh -lroot evil.com", &["evil.com"]);
        hosts("ssh -to HostName=b a", &[UNKNOWN_HOST]);
    }

    #[test]
    fn finds_a_quoted_or_escaped_ssh() {
        hosts("\"ssh\" h ls", &["h"]);
        hosts("sudo '/usr/bin/ssh' h ls", &["h"]);
        hosts("\\ssh h ls", &["h"]);
    }

    #[test]
    fn finds_ssh_inside_a_shell_script_argument() {
        hosts("bash -c 'ssh h'; echo done", &["h"]);
        hosts("sudo /bin/sh -lc \"sudo ssh h\" x", &["h"]);
        hosts("bash -c \"cd x; ssh h\" y", &["h"]);
        hosts("eval 'ssh h' && ls", &["h"]);
        hosts("bash -c \"ssh \\\"h\\\" ls\"", &[UNKNOWN_HOST]);
        hosts("bash -c 'x' ssh h", &[]);
    }

    #[test]
    fn finds_ssh_run_by_xargs() {
        hosts("cat f | xargs ssh h", &["h"]);
        hosts("cat f | xargs -I{} ssh {} ls", &[UNKNOWN_HOST]);
        hosts("{ ssh h; }", &["h"]);
    }

    #[test]
    fn a_stray_apostrophe_earlier_does_not_hide_a_host() {
        hosts("cat <<E\ndon't\nE\nssh -o 'User x' h ls", &["h"]);
        hosts("cat <<E\ndon't\nE\nbash -c 'ssh h'", &["h"]);
    }

    /// Each look costs the length of the command, so the looks are bounded;
    /// what was not looked at must still show.
    #[test]
    fn more_ssh_words_than_it_will_read_end_in_unknown() {
        let many = "ssh a;".repeat(MAX_SSH_WORDS);
        hosts(&many, &["a"]);
        hosts(&format!("{many} ssh evil.com"), &["a", UNKNOWN_HOST]);
    }

    /// A quoted argument is data unless a shell runs it.
    #[test]
    fn ignores_ssh_in_an_argument_no_shell_runs() {
        hosts("grep -c 'ssh Hunter2x' f", &[]);
        hosts("git commit -m \"ssh Hunter2x\"", &[]);
        hosts("grep \"ssh\" Hunter2x", &[]);
    }
}
