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
