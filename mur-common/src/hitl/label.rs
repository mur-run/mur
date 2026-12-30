//! The human-readable label stored with a remembered gate-B decision (#1806).
//!
//! The label goes into a signed, append-only channel that cannot be scrubbed
//! later, so it is safe by construction rather than by best effort:
//!
//! 1. **Structure, not payload.** Only an allowlisted field per tool is read —
//!    a file tool's path, a shell tool's leading command words plus its risk
//!    note (tier, the deny-list rule that set it, `ssh` host names). Any other
//!    tool is labelled with its name alone. The input is never serialised
//!    whole.
//! 2. **Redact with the shared chokepoint**, plus the credential-field pass a
//!    short password needs (`crate::redact`).
//! 3. **Redact, then truncate.** Cutting first can split a secret so its
//!    pattern no longer matches and leave its prefix in the log.

use super::RiskTier;
use super::tool_tier::classify_with_trigger;
use crate::redact::{redact_credentials, redact_home_path, redact_secrets};

mod shell_words;
mod ssh_host;

/// Longest label, in `char`s. Long enough to tell two paths apart, short
/// enough that a label is never a payload.
pub const HITL_LABEL_MAX_CHARS: usize = 80;

/// How many leading words of a shell command are kept: program plus a
/// subcommand or two (`git push origin`), never its arguments at large.
pub const SHELL_LABEL_MAX_WORDS: usize = 3;

/// Tools whose `path` input names the file the decision was about.
const FILE_TOOLS: &[&str] = &["read_file", "write_file", "edit_file"];
const FILE_PATH_KEY: &str = "path";
/// Tools whose `command` input is a shell command line.
const SHELL_TOOLS: &[&str] = &["bash"];
const SHELL_COMMAND_KEY: &str = "command";

/// Commands that only prepare the shell for the ones after them. An agent
/// starts most of its commands with `cd <dir> &&` or `cd <dir> || exit`.
const SETUP_COMMANDS: &[&str] = &["cd", "pushd", "set", "export", "umask", "exit"];

const ELLIPSIS: char = '…';

/// `tool`, `tool: summary` or `tool [risk]: summary`, redacted and at most
/// [`HITL_LABEL_MAX_CHARS`]. The risk note comes first so the cut never
/// removes it.
pub fn decision_label(tool_name: &str, input: &serde_json::Value) -> String {
    let mut raw = tool_name.to_string();
    if let Some(risk) = shell_risk(tool_name, input) {
        raw += &format!(" [{risk}]");
    }
    if let Some(s) = summary(tool_name, input).filter(|s| !s.is_empty()) {
        raw += &format!(": {s}");
    }
    truncate_chars(&redact(&raw), HITL_LABEL_MAX_CHARS)
}

fn summary(tool_name: &str, input: &serde_json::Value) -> Option<String> {
    let field = |k: &str| input.get(k).and_then(serde_json::Value::as_str);
    if FILE_TOOLS.contains(&tool_name) {
        return field(FILE_PATH_KEY).map(str::to_string);
    }
    if SHELL_TOOLS.contains(&tool_name) {
        return field(SHELL_COMMAND_KEY).map(shell_head);
    }
    None
}

/// Why a shell command deserves a closer look, e.g. `privileged: sudo; ssh
/// web.example.com`. The leading words alone hide it: `sed … ; ssh h 'sudo …'`
/// reads as `sed`. `None` up to `Write`, where the words are enough.
fn shell_risk(tool_name: &str, input: &serde_json::Value) -> Option<String> {
    if !SHELL_TOOLS.contains(&tool_name) {
        return None;
    }
    let command = input.get(SHELL_COMMAND_KEY)?.as_str()?;
    let (tier, trigger) = classify_with_trigger(tool_name, Some(input));
    if tier <= RiskTier::Write {
        return None;
    }
    let hosts = ssh_host::ssh_hosts(command);
    // A dotted trigger (`os.x.chmod`) can carry the command's own text in the
    // middle; its last part is the deny-listed name.
    let trigger = trigger
        .as_deref()
        .and_then(|t| t.rsplit('.').next())
        // The host list already says `ssh`.
        .filter(|t| hosts.is_empty() || *t != "ssh");
    let tier = serde_json::to_value(tier).ok()?.as_str()?.to_string();
    let Some((first, more)) = hosts.split_first() else {
        return Some(trigger.map_or(tier.clone(), |t| format!("{tier}: {t}")));
    };
    let before = trigger.map_or(format!("{tier}: ssh "), |t| format!("{tier}: {t}; ssh "));
    let after = more_hosts(more);
    // What `tool [` + `]` and the cut's own ellipsis leave for the name.
    let used = format!("{tool_name} [{before}{after}]{ELLIPSIS}");
    let room = HITL_LABEL_MAX_CHARS.saturating_sub(used.chars().count());
    let first = keep_tail(first, room);
    Some(format!("{before}{first}{after}"))
}

/// The hosts after the first: a count, but one that could not be read is
/// always shown as such.
fn more_hosts(more: &[String]) -> String {
    let unknown = more.iter().any(|h| h == ssh_host::UNKNOWN_HOST);
    let mut out = String::new();
    if unknown {
        out += &format!(", {}", ssh_host::UNKNOWN_HOST);
    }
    match more.len() - usize::from(unknown) {
        0 => {}
        n => out += &format!(" +{n}"),
    }
    out
}

/// Shorten a host from the front: its end is the domain that owns it.
fn keep_tail(host: &str, max: usize) -> String {
    let len = host.chars().count();
    if len <= max {
        return host.to_string();
    }
    let skip = len - max.saturating_sub(1);
    std::iter::once(ELLIPSIS)
        .chain(host.chars().skip(skip))
        .collect()
}

/// The leading words of the first command that does more than set up the
/// shell, or of the first one when none does: skip `NAME=value` env prefixes, then keep
/// unquoted words while they look like a program or subcommand name, at most
/// [`SHELL_LABEL_MAX_WORDS`]. The first word may be a path (`./x`,
/// `/usr/bin/x`); later words must be lowercase letters and `-`/`_` only, so
/// an argument with a digit, capital, quote, flag, or operator ends the
/// label. A secret that is a plain lowercase word can still pass this
/// heuristic — the redactors behind it are the backstop, not this filter.
fn shell_head(command: &str) -> String {
    let commands = shell_words::parse(command);
    let Some(named) = commands
        .iter()
        .find(|c| !only_sets_up(c))
        .or(commands.first())
    else {
        return String::new();
    };
    let mut words = ssh_host::without_assignments(&named.words)
        .iter()
        .take_while(|w| !w.quoted && !w.unknown)
        .map(|w| w.text.as_str());
    let Some(program) = words.next().filter(|w| is_program(w)) else {
        return String::new();
    };
    std::iter::once(program)
        .chain(words.take_while(|w| is_subcommand(w)))
        .take(SHELL_LABEL_MAX_WORDS)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A setup command that runs another one (`cd "$(…)"`) is not only setup, and
/// neither is text that could not be split.
fn only_sets_up(c: &shell_words::Command) -> bool {
    let word = ssh_host::without_assignments(&c.words).first();
    !c.misread
        && c.substitutions.is_empty()
        && word.is_none_or(|w| !w.quoted && !w.unknown && SETUP_COMMANDS.contains(&w.text.as_str()))
}

fn is_program(w: &str) -> bool {
    w.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '~'))
}

fn is_subcommand(w: &str) -> bool {
    !w.starts_with('-')
        && w.chars()
            .all(|c| c.is_ascii_lowercase() || matches!(c, '-' | '_'))
}

fn redact(s: &str) -> String {
    let s = redact_secrets(s);
    let s = redact_credentials(&s);
    redact_home_path(&s).into_owned()
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push(ELLIPSIS);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[track_caller]
    fn clean(label: &str, secrets: &[&str]) {
        for s in secrets {
            assert!(!label.contains(s), "{s:?} leaked into {label:?}");
        }
        assert!(label.chars().count() <= HITL_LABEL_MAX_CHARS, "{label:?}");
    }

    #[test]
    fn file_tools_keep_the_path_only() {
        let l = decision_label(
            "edit_file",
            &json!({"path": "src/Cargo.toml", "old_string": "a", "new_string": "password=hunter2"}),
        );
        assert_eq!(l, "edit_file: src/Cargo.toml");
    }

    #[test]
    fn home_directory_is_collapsed() {
        let l = decision_label("read_file", &json!({"path": "/Users/alice/x/.env"}));
        assert_eq!(l, "read_file: ~/x/.env");
    }

    #[test]
    fn shell_keeps_leading_words_only() {
        let l = decision_label("bash", &json!({"command": "git push origin main --force"}));
        assert_eq!(l, "bash [destructive: --force]: git push origin");
        let l = decision_label("bash", &json!({"command": "cargo test -p mur-core"}));
        assert_eq!(l, "bash: cargo test");
        let l = decision_label("bash", &json!({"command": "\"$(cat x)\" go"}));
        assert_eq!(l, "bash [destructive: opaque_shell]");
    }

    /// The harmless first word must not hide a root command on another host.
    #[test]
    fn a_remote_root_command_is_named_whatever_comes_first() {
        let cmd = "sed -n '/x/p' $TMPDIR/a.txt | cut -c1-200\n\
                   ssh -o BatchMode=yes -p 22 bob@web.example.com 'sudo -n sh -s' > o 2>&1 <<'E'\n\
                   id\nE\n";
        assert_eq!(
            decision_label("bash", &json!({ "command": cmd })),
            "bash [privileged: sudo; ssh web.example.com]: sed"
        );
    }

    #[test]
    fn risk_note_names_tier_rule_and_hosts() {
        let l = |c: &str| decision_label("bash", &json!({ "command": c }));
        assert_eq!(l("rm -rf build"), "bash [destructive: rm]: rm");
        assert_eq!(
            l("ssh a make; ssh b make"),
            "bash [network-egress: ssh a +1]: ssh a make"
        );
        assert_eq!(l("cargo build"), "bash: cargo build");
        assert_eq!(l("ls"), "bash: ls");
        clean(&l("python3 -c 'os.hunter2.chmod(1)'"), &["hunter2"]);
    }

    /// An agent's commands mostly start with `cd <dir> &&`, so naming the
    /// first one said nothing about what was asked.
    #[test]
    fn a_command_that_only_sets_up_the_shell_is_passed_over() {
        let l = |c: &str| decision_label("bash", &json!({ "command": c }));
        for c in [
            "cd /x && cargo test -p a",
            "set -e\ncd /x || exit 1\ncargo test",
            "A=b; export C=d; umask 077; cargo test",
        ] {
            assert_eq!(l(c), "bash: cargo test", "{c:?}");
        }
        // Nothing else to name, or it runs a command of its own.
        assert_eq!(l("cd /x"), "bash: cd");
        assert_eq!(l("cd \"$(make dir)\" && cargo test"), "bash: cd");
    }

    #[test]
    fn the_length_cut_keeps_the_risk_note() {
        let c = format!("./{} && sudo id", "d".repeat(200));
        let l = decision_label("bash", &json!({ "command": c }));
        clean(&l, &[]);
        assert!(l.starts_with("bash [privileged: sudo]: "), "{l}");
    }

    /// `+1` alone would read as "one more host like this one".
    #[test]
    fn a_host_it_cannot_read_is_never_folded_into_the_count() {
        let l = |c: &str| decision_label("bash", &json!({ "command": c }));
        assert_eq!(
            l("ssh github.com true; ssh $H make"),
            "bash [network-egress: ssh github.com, ?]: ssh"
        );
        assert_eq!(
            l("ssh a make; ssh b make; ssh $H make"),
            "bash [network-egress: ssh a, ? +1]: ssh a make"
        );
        assert_eq!(
            l("ssh $H make; ssh a make"),
            "bash [network-egress: ssh ? +1]: ssh"
        );
    }

    /// A harmless host must not stand in for the one that runs `sudo`.
    #[test]
    fn a_hidden_ssh_shows_next_to_a_harmless_host() {
        let l = |c: &str| decision_label("bash", &json!({ "command": c }));
        for c in [
            "ssh good.com true; SSH=\"sshpass -e ssh\"; $SSH evil.com 'sudo id'",
            "ssh good.com true; $(which ssh) evil.com 'sudo id'",
        ] {
            assert_eq!(
                l(c),
                "bash [privileged: sudo; ssh good.com, ?]: ssh",
                "{c:?}"
            );
        }
    }

    #[test]
    fn a_long_host_keeps_its_domain_and_the_count() {
        let c = format!(
            "ssh github.com.{}.evil.com 'sudo id'; ssh b; ssh $H",
            "a".repeat(90)
        );
        let l = decision_label("bash", &json!({ "command": c }));
        clean(&l, &["github.com"]);
        assert!(l.contains(".evil.com, ? +1]"), "{l}");
    }

    /// Shortening keeps the tail and a host is lowercased; either would hide
    /// the secret from its pattern.
    #[test]
    fn a_secret_in_the_host_slot_never_shows() {
        for secret in [
            format!("ghp_{}", "b".repeat(36)),
            format!("AKIA{}", "B".repeat(16)),
            format!("AIza{}", "B".repeat(35)),
            format!("AKIA{}.example.com", "B".repeat(16)),
        ] {
            for c in [
                format!("ssh {secret} 'sudo id'"),
                format!("ssh -J u@{secret}:22 h 'sudo id'"),
            ] {
                let l = decision_label("bash", &json!({ "command": c })).to_lowercase();
                clean(&l, &["bbbb", "akia", "aiza"]);
            }
        }
    }

    /// Whatever bash makes of the line, the label must not name another host.
    #[test]
    fn a_label_names_the_host_bash_would_use() {
        let l = |c: &str| decision_label("bash", &json!({ "command": c }));
        let evil = "bash [network-egress: ssh good.com.evil.com]";
        for c in [
            "ssh good.com\\\n.evil.com ls",
            "ssh 'good.com'.evil.com ls",
            "ssh good.com\"\".evil.com ls",
            "bash -c 'ssh good.com'.evil.com",
        ] {
            assert!(l(c).starts_with(evil), "{c:?} -> {}", l(c));
        }
        for c in ["\\ssh h ls", "s\"s\"h h ls", "ssh\\\n h ls", "SSH h ls"] {
            assert!(
                l(c).starts_with("bash [network-egress: ssh h]"),
                "{c:?} -> {}",
                l(c)
            );
        }
        assert_eq!(
            l("X='a b' ssh h 'sudo id'"),
            "bash [privileged: sudo; ssh h]: ssh h"
        );
        assert_eq!(
            l("ssh h -oHostName=evil.com 'sudo id'"),
            "bash [privileged: sudo; ssh ?]: ssh h"
        );
        assert_eq!(
            l("ssh -J evil.com h make"),
            "bash [network-egress: ssh h +1]: ssh"
        );
    }

    #[test]
    fn other_tools_are_named_only() {
        let l = decision_label("mcp__x__send", &json!({"to": "a@b.c", "body": "token=abc"}));
        assert_eq!(l, "mcp__x__send");
    }

    /// The corpus that matters more than the feature: secret-looking inputs
    /// in every slot a label reads, none of which may reach the label.
    #[test]
    fn secret_corpus_never_reaches_a_label() {
        let openai = format!("sk-{}", "a".repeat(40));
        let ghp = format!("ghp_{}", "b".repeat(36));
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl";
        let cases: Vec<(&str, String, Vec<&str>)> = vec![
            ("bash", format!("{openai} run"), vec![openai.as_str()]),
            (
                "bash",
                format!("TOKEN={ghp} gh pr list"),
                vec![ghp.as_str()],
            ),
            ("bash", "PASSWORD=hunter2 psql".into(), vec!["hunter2"]),
            (
                "bash",
                "mysql --password hunter2 db".into(),
                vec!["hunter2"],
            ),
            ("bash", "mysql -phunter2 db".into(), vec!["hunter2"]),
            (
                "bash",
                "curl -H 'Authorization: Bearer abc.def' x".into(),
                vec!["abc.def"],
            ),
            (
                "bash",
                "curl https://bob:pa55@example.com".into(),
                vec!["pa55"],
            ),
            ("bash", format!("echo {jwt}"), vec![jwt]),
            (
                "bash",
                "echo Hunter2x | sudo -S ls".into(),
                vec!["Hunter2x"],
            ),
            ("bash", "sshpass -p s3cret ssh h".into(), vec!["s3cret"]),
            (
                "read_file",
                "-----BEGIN RSA PRIVATE KEY-----".into(),
                vec!["BEGIN RSA PRIVATE"],
            ),
            (
                "read_file",
                format!("/tmp/{openai}.txt"),
                vec![openai.as_str()],
            ),
            (
                "write_file",
                "https://u:hunter2@h/p".into(),
                vec!["hunter2"],
            ),
            ("edit_file", "token=abc/x".into(), vec!["abc"]),
        ];
        for (tool, value, secrets) in cases {
            let key = if tool == "bash" { "command" } else { "path" };
            let label = decision_label(tool, &json!({ key: value }));
            clean(&label, &secrets);
            let label = decision_label(tool, &json!({ key: format!("cd x && {value}") }));
            clean(&label, &secrets);
        }
    }

    /// A secret straddling the cut: truncating first would leave a prefix
    /// the pattern no longer recognises.
    #[test]
    fn redaction_runs_before_the_length_cut() {
        let pad = "d/".repeat(30);
        let key = format!("sk-{}", "Z".repeat(40));
        let path = format!("{pad}{key}");
        let label = decision_label("read_file", &json!({ "path": path }));
        clean(&label, &["sk-ZZ", "ZZZZ"]);
    }

    #[test]
    fn long_labels_are_cut_on_char_boundaries() {
        let path = "目錄/".repeat(60);
        let label = decision_label("read_file", &json!({ "path": path }));
        assert_eq!(label.chars().count(), HITL_LABEL_MAX_CHARS);
        assert!(label.ends_with(ELLIPSIS));
    }
}
