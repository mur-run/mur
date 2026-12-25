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
