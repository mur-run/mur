//! A command's tier must not depend on how its words are quoted: bash runs
//! `sudo` for `\sudo`, `s"u"do` and `su\⏎do` alike.

use super::classify;
use crate::hitl::{RiskTier, tier_may_be_granted};

fn tier(cmd: &str) -> RiskTier {
    classify("bash", Some(&serde_json::json!({ "command": cmd })))
}

/// One command per deny-list, with the word that sets its tier.
const COMMANDS: &[(&str, &str)] = &[
    ("sudo id", "sudo"),
    ("cd /x && sudo id", "sudo"),
    ("bash -c 'sudo id'", "sudo"),
    ("rm -rf x", "rm"),
    ("find . -name y -exec rm {} +", "rm"),
    ("curl -d @f http://h", "curl"),
    ("ssh h uptime", "ssh"),
    ("git push origin main", "push"),
    ("git push origin main", "git"),
    ("terraform apply", "terraform"),
    ("python3 -c 'import shutil; shutil.rmtree(p)'", "rmtree"),
    ("eval $X", "eval"),
    ("echo $X | sh", "sh"),
    ("env bash -c \"$X\"", "bash"),
    ("env bash -c \"$X\"", "env"),
    ("c=sudo; $c id", "$c"),
    ("c=sudo; $c id > f", "$c"),
    ("c=sudo; time -p $c id > f", "time"),
    ("c=rm; find . -exec $c {} + > f", "-exec"),
    ("c=sudo; echo \\\" ; $c id > f", "$c"),
];

/// Text bash does not read as a command, holding a quote that never closes.
const PROSE: &[&str] = &[
    "# don't\n",
    "ls # don't\n",
    "cat > n.md <<'E'\ndon't\nE\n",
    "cat > n.md <<'E F'\ndon't\nE F\n",
    "cat > n.md <<-E\n\tsay \"hi\n\tE\n",
    "cat <<A <<B\ndon't\nA\nsay \"hi\nB\n",
];

/// Every way to write `word` that bash still reads as `word`, outside quotes.
fn spellings(word: &str) -> Vec<String> {
    let (first, rest) = word.split_at(1);
    vec![
        format!("\\{word}"),
        format!("{first}\\{rest}"),
        format!("{first}\\\n{rest}"),
        format!("\\\n{word}"),
        format!("{first}\"\"{rest}"),
        format!("{first}''{rest}"),
        format!("'{first}'{rest}"),
        format!("{first}\"{rest}\""),
        format!("\"{word}\""),
        format!("'{word}'"),
    ]
}

/// Is the `$` of `spelled` still a reference to bash?
fn still_expands(spelled: &str) -> bool {
    !["\\$", "'$", "$\\c", "$'", "$\""]
        .iter()
        .any(|literal| spelled.contains(literal))
}

/// The general rule. A new check in `classify_bash_trigger` that reads only
/// the text as written fails here.
#[test]
fn quoting_a_word_never_lowers_the_tier() {
    let mut lowered = Vec::new();
    for (cmd, word) in COMMANDS {
        let plain = tier(cmd);
        assert!(!tier_may_be_granted(plain), "not a deny-listed row: {cmd}");
        for spelled in spellings(word) {
            // Inside `'…'` a quote ends the string, so only the backslash
            // spellings are the same command there.
            if cmd.contains('\'') && spelled.contains('\'') {
                continue;
            }
            // Quoting or escaping the `$` makes it literal text.
            if word.starts_with('$') && !still_expands(&spelled) {
                continue;
            }
            let respelled = cmd.replacen(word, &spelled, 1);
            let got = tier(&respelled);
            if got < plain {
                lowered.push(format!("{respelled:?}: {got:?}, plain is {plain:?}"));
            }
        }
    }
    assert!(lowered.is_empty(), "{}", lowered.join("\n"));
}

/// Quoted text that is only data keeps its tier: reading past the quotes must
/// not turn an ordinary command into a prompt.
#[test]
fn quoted_data_keeps_its_tier() {
    for (cmd, want) in [
        (r"grep '\sudo' f", RiskTier::Read),
        (r"echo 'rm\n' > f", RiskTier::Write),
        ("cat > f <<'E'\n\\sudo id\nE", RiskTier::Write),
        (r#"cargo test -- "a | sh" > f"#, RiskTier::Write),
    ] {
        assert_eq!(tier(cmd), want, "{cmd:?}");
    }
}

/// A quote inside a comment or a heredoc body opens nothing, so it must not
/// hide the commands after it, however those are spelled.
#[test]
fn a_quote_in_prose_never_lowers_the_tier() {
    let mut lowered = Vec::new();
    for (cmd, word) in COMMANDS {
        let plain = tier(cmd);
        for prose in PROSE {
            for spelled in [word.to_string(), format!("{word}\"\"")] {
                let line = format!("{prose}{}", cmd.replacen(word, &spelled, 1));
                let got = tier(&line);
                if got < plain {
                    lowered.push(format!("{line:?}: {got:?}, plain is {plain:?}"));
                }
            }
        }
    }
    assert!(lowered.is_empty(), "{}", lowered.join("\n"));
}

/// Text that only looks like a heredoc or a comment: bash runs what follows.
#[test]
fn false_prose_does_not_hide_a_command() {
    for cmd in [
        "echo $((1<<n))\neval $X",
        "# don't\necho $((1<<n))\neval $X\nn",
        "# don't\necho \"<<E \"\neval $X\nE",
        "# don't\necho a\\ #; eval $X",
        "# don't\necho a\u{a0}#; eval $X",
    ] {
        assert_eq!(tier(cmd), tier("eval $X"), "{cmd:?}");
    }
}

/// Reading past prose must not turn an ordinary command into a prompt.
#[test]
fn prose_around_an_ordinary_command_keeps_its_tier() {
    for cmd in [
        "# don't\ncargo build > f",
        "cat > n.md <<'E'\ndon't eval $X | sh\nE\ncargo build",
        "c=npm; grep \"$c\" f > out.txt; # don't\n",
        "git commit -m \"$(cat <<'E'\ndon't `x` | sh\nE\n)\"",
        "echo \"a # b\" 'x | sh' > f",
        "echo $((1<<2)) ${#x} a#b > f",
    ] {
        assert!(tier_may_be_granted(tier(cmd)), "{cmd:?}: {:?}", tier(cmd));
    }
}

/// `git` takes options before its subcommand, and they do not change what the
/// subcommand does.
#[test]
fn git_global_options_never_lower_the_tier() {
    let mut lowered = Vec::new();
    for sub in [
        "push origin main",
        "clone u d",
        "remote add o u",
        "submodule update",
    ] {
        for opts in [
            "-C d",
            "-C 'a b'",
            "-C \"$D\"",
            "-C \"$(pwd)\"",
            "-C $(git rev-parse --show-toplevel)",
            r"-C a\ b",
            "-C \\\n d",
            "-c k=v",
            "-c 'k=a b'",
            "--git-dir=/x/.git",
            "--git-dir /x/.git",
            "--work-tree /x",
            "--namespace n",
            "--config-env=k=V",
            "--no-pager",
            "-P",
            "--bare",
            "$OPTS",
            "-C d -c k=v --no-pager",
        ] {
            for cmd in [
                format!("git {opts} {sub}"),
                format!("cd /x && git {opts} {sub}"),
                format!("/usr/bin/git {opts} {sub}"),
                format!("\\git {opts} {sub}"),
                format!("\"git\" {opts} {sub}"),
                format!("g\"i\"t {opts} {sub}"),
            ] {
                let got = tier(&cmd);
                if got < RiskTier::NetworkEgress {
                    lowered.push(format!("{cmd:?}: {got:?}"));
                }
            }
        }
    }
    for cmd in [
        "bash -c 'git -C d push'",
        "bash -c \"git -C 'a b' push\" \"x\"",
        "bash -c \"git -C \\\"a b\\\" push\"",
        "git -C d p\"u\"sh",
        "git -c alias.x=push x",
        "git -C \"a'b\" push",
        r"bash -c 'git -C '\''a b'\'' push'",
        r"cat <<E; bash -c 'git -C '\''a b'\'' push'",
        "D=1; g\"it\" --git-dir \"a'b\" --git-dir='/a b' submodule",
        r#"bash -c "git --work-tree a\\ b 'clone' x""#,
        r#"bash -c "g\"it\" --git-dir='/a b' -C \$(echo q) push""#,
        r#"bash -c "bash -c \"git -C \\\"a b\\\" push\"""#,
        "git --config-env=alias.x=V x",
        "git --config-env alias.x=V x",
    ] {
        let got = tier(cmd);
        if got < RiskTier::NetworkEgress {
            lowered.push(format!("{cmd:?}: {got:?}"));
        }
    }
    assert!(lowered.is_empty(), "{}", lowered.join("\n"));
}

/// A word that is not the subcommand is data, even when it spells one.
#[test]
fn git_arguments_are_not_subcommands() {
    for cmd in [
        "git -C d commit -m push",
        "git -C d commit -m 'push the fix'",
        "git -C \"$D\" commit -m \"push the fix\"",
        "git -C push commit -m x",
        "git -C 'x push' commit -m x",
        "git --git-dir=/x/push/.git add f",
        "git --no-pager stash push",
        "git -C d status > f; echo push",
    ] {
        assert_eq!(tier(cmd), RiskTier::Write, "{cmd:?}");
    }
}

/// The gate waits for the tier, so a long command must not stall it, and
/// padding must not hide the subcommand.
#[test]
fn long_git_commands_are_read_quickly() {
    let start = std::time::Instant::now();
    for unit in [
        "git -c '",
        "git -c \"$(",
        "git -c a ",
        "git ",
        "git -c \\\n",
    ] {
        tier(&unit.repeat(200_000 / unit.len()));
    }
    assert!(start.elapsed() < std::time::Duration::from_secs(20));
    for pad in [
        "-c k=v ".repeat(1000),
        format!("-c 'k={}' ", "a b ".repeat(5000)),
        format!("-c \"{}\" ", "$(echo x)".repeat(1000)),
    ] {
        let got = tier(&format!("git {pad}push"));
        assert_eq!(got, RiskTier::NetworkEgress, "{} bytes", pad.len());
    }
    for cmd in [
        format!("git branch {}-D", "x ".repeat(1000)),
        format!("git branch -d '{}' -f", "x ".repeat(5000)),
        format!("{}git branch -D x", "git -c '".repeat(1000)),
    ] {
        assert_eq!(tier(&cmd), RiskTier::Destructive, "{} bytes", cmd.len());
    }
}

/// Every one of these deletes a branch that is not merged (git 2.53).
#[test]
fn a_forced_branch_delete_is_destructive() {
    let mut lowered = Vec::new();
    for args in [
        "-D x",
        "x -D",
        "-q -D x",
        "-qD x",
        "-Dq x",
        "-d -f x",
        "-df x",
        "-fd x",
        "-f x -d",
        "--delete --force x",
        "--del -f x",
        "--d --forc x",
        "-D --no-force x",
        "\"-D\" x",
        "-\"D\" x",
        "\\-D x",
        "-r -D o/x",
        "\"$B\" -D",
        "\\\n -D x",
    ] {
        for cmd in [
            format!("git branch {args}"),
            format!("git -C 'a b' branch {args}"),
            format!("cd /x && git branch {args} && echo ok"),
            format!("git fetch -p; /usr/bin/git --no-pager branch {args}"),
            format!("git branch --merged | xargs git branch {args}"),
            format!("\\git \"branch\" {args}"),
            format!("for b in x; do git branch {args}; done"),
        ] {
            let got = tier(&cmd);
            if got != RiskTier::Destructive {
                lowered.push(format!("{cmd:?}: {got:?}"));
            }
        }
    }
    for cmd in [
        "bash -c 'git branch -D x'",
        "bash -c \"git branch -D\"",
        "bash -c \"git -C \\\"a b\\\" branch \\\"-D\\\" x\"",
        r"bash -c 'git -C '\''a b'\'' branch -d '\''x'\'' -f'",
        "echo $(git branch -D x)",
    ] {
        let got = tier(cmd);
        if got != RiskTier::Destructive {
            lowered.push(format!("{cmd:?}: {got:?}"));
        }
    }
    assert!(lowered.is_empty(), "{}", lowered.join("\n"));
}

/// Git refuses `-d` on an unmerged branch, so it stays an ordinary write, as
/// does every other use of `git branch`.
#[test]
fn other_branch_commands_are_not_destructive() {
    for cmd in [
        "git branch -d x",
        "git branch -d Feature/Default",
        "git branch --delete x",
        "git branch -d x; ls -f",
        "git branch -d x && git branch -f y",
        "git branch -d x > f",
        "git branch -d -- x -f",
        "git branch -f x HEAD~1",
        "git branch -uorigin/Dfd x",
        "git branch -u origin/D x",
        "git branch --sort -committerdate --format '%(refname)'",
        "git branch D",
        "git -C D branch x",
        "git checkout -b branch",
        "git commit -m 'branch -D asks now'",
        "git switch -d x",
    ] {
        assert!(tier(cmd) <= RiskTier::Write, "{cmd:?}: {:?}", tier(cmd));
    }
}
