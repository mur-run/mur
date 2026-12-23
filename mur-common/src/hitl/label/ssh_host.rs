//! Which hosts does a shell command reach over `ssh`? For labels only.
//!
//! `dest` answers a stricter question — may this be granted? — and refuses
//! every line it cannot fully model, which is exactly the kind of line a
//! human is asked about. This scan is best effort instead: it names what it
//! can read, says [`UNKNOWN_HOST`] when it cannot, and decides nothing.
//! Not seen: an `ssh` hidden in a variable or a script file, `scp`, `rsync`.

use crate::hitl::dest::SSH_FLAGS_WITH_VALUE;

/// Shown for an `ssh` whose destination is not a literal host name.
pub(super) const UNKNOWN_HOST: &str = "?";

/// Value-taking `ssh` flags that `dest` has no need to know.
const MORE_FLAGS_WITH_VALUE: &[&str] = &["-B", "-e", "-I", "-O", "-P", "-w"];

/// `-o HostName=…` connects somewhere other than the name on the line.
const HOST_OVERRIDE: &str = "hostname";

/// Words that run the command after them, so `ssh` need not come first.
const WRAPPERS: &[&str] = &[
    "sudo", "doas", "exec", "command", "env", "nohup", "nice", "time", "timeout", "sshpass", "if",
    "then", "else", "do", "while", "until", "!",
];

const SSH: &str = "ssh";

/// Distinct hosts in the order they appear. A host is lowercase and carries
/// no user name, port or path.
pub(super) fn ssh_hosts(command: &str) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for (at, _) in command.match_indices(SSH) {
        let after = &command[at + SSH.len()..];
        if !after.starts_with(char::is_whitespace) || !at_command_position(&command[..at]) {
            continue;
        }
        let Some(host) = destination(after) else {
            continue;
        };
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    hosts
}

/// Would a shell run the word that starts right after `before`?
fn at_command_position(before: &str) -> bool {
    let start = before
        .rfind([';', '|', '&', '(', '`', '{', '\n'])
        .map_or(0, |i| i + 1);
    let lead = &before[start..];
    // Drop the directory of a path-qualified `/usr/bin/ssh`.
    let word_start = lead.rfind(char::is_whitespace).map_or(0, |i| i + 1);
    let (lead, dir) = lead.split_at(word_start);
    if !dir.is_empty() && !dir.ends_with('/') {
        return false;
    }
    lead.split_whitespace()
        .find(|w| !w.contains('='))
        .is_none_or(|w| WRAPPERS.contains(&w))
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
        if SSH_FLAGS_WITH_VALUE.contains(&w) || MORE_FLAGS_WITH_VALUE.contains(&w) {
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
}
