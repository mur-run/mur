//! `git` commands that throw away work nobody committed. What each line does
//! was measured with git 2.53 in a scratch repository.

use super::{classify, classify_with_trigger};
use crate::hitl::RiskTier;

fn tier(cmd: &str) -> RiskTier {
    classify("bash", Some(&serde_json::json!({ "command": cmd })))
}

const DISCARDS: &[&str] = &[
    "clean -f",
    "clean -df",
    "clean -d -f",
    "clean -xfd",
    "clean -Xf",
    "clean -q -f",
    "clean --forc",
    "clean -f -- x",
    "clean 2>/dev/null -f",
    // Not a dry run: `-n` is undone, or is the value of `-e`.
    "clean -f --no-dry-run",
    "clean -n --no-dry-run -f",
    "clean -f -e -n",
    "clean -fen",
    "clean -f --exclude -n",
    "clean -f -- -n",
    "clean -f # not -n",
    "clean -f \"$X\" -n",
    "stash drop",
    "stash drop -q",
    "stash \"drop\" stash@{1}",
    "stash clear",
    "checkout .",
    "checkout -- .",
    "checkout -- a",
    "checkout --",
    "checkout ./a",
    "checkout ../a",
    "checkout d/",
    "checkout :/",
    "checkout '*'",
    "checkout a b",
    "checkout HEAD a",
    "checkout HEAD -- a",
    "checkout HEAD .",
    "checkout -f",
    "checkout -f x",
    "checkout -qf x",
    "checkout --forc x",
    "checkout -b x -f",
    "checkout --theirs a",
    "checkout -2 a",
    "checkout -p",
    "checkout --pathspec-from-file=l",
    "checkout x &>/dev/null -f",
    "restore .",
    "restore a",
    "restore -- a",
    "restore -W .",
    "restore -SW .",
    "restore --staged --worktree .",
    "restore --staged -W a",
    "restore --source HEAD~1 a",
    "restore -s HEAD a",
    // `-S` and `--staged` are values or paths here.
    "restore -sS a",
    "restore -s --staged a",
    "restore -- --staged",
    "switch -f x",
    "switch --discard-changes x",
    "switch --disc x",
    "reset --har",
    "reset --merge",
    "update-ref -d refs/heads/x",
    "update-ref --no-deref -d refs/heads/x",
    "update-ref --stdin",
    "worktree remove -f x",
    "worktree remove x -f",
    "worktree remove -ff x",
    "worktree remove --forc x",
    "checkout-index -fa",
    "checkout-index -f -a",
    "read-tree --reset -u HEAD",
    "read-tree -u --reset HEAD",
    "reflog delete stash@{0}",
    "prune",
    "checkout",
    "checkout Cargo.lock",
    "checkout src/main.rs",
    "update-ref refs/heads/x 0000000000000000000000000000000000000000",
];

#[test]
fn discarding_uncommitted_work_is_destructive() {
    let mut lowered = Vec::new();
    for args in DISCARDS {
        for cmd in [
            format!("git {args}"),
            format!("git -C 'a b' {args}"),
            format!("cd /x && /usr/bin/git --no-pager {args}\necho ok"),
            format!("(\\git {args}\n)"),
        ] {
            let got = tier(&cmd);
            if got != RiskTier::Destructive {
                lowered.push(format!("{cmd:?}: {got:?}"));
            }
        }
    }
    for cmd in [
        "bash -c 'git clean -f'",
        // Words outside the script are not options of the `git` in it.
        "bash -c \"git clean -f\" -n",
        "bash -c 'git clean' -n",
        "bash -c \"git clean\" \"-n\"",
        "bash -c \"git stash drop\" \"x\"",
        "bash -c \"git clean -f \" a\" -n\"",
        "bash -c \"git restore a\" --staged",
        "bash -c \"git -C \\\"a b\\\" checkout -- .\"",
        r"bash -c 'git -C '\''a b'\'' stash drop'",
        "git ls-files -m | xargs git checkout --",
        "git status && git stash clear && ls",
        "echo $(git checkout -- .)",
    ] {
        let got = tier(cmd);
        if got != RiskTier::Destructive {
            lowered.push(format!("{cmd:?}: {got:?}"));
        }
    }
    assert!(lowered.is_empty(), "{}", lowered.join("\n"));
}

/// Git refuses these when work would be lost, or they lose none.
#[test]
fn keeping_uncommitted_work_is_not_destructive() {
    let mut raised = Vec::new();
    for args in [
        "clean -n",
        "clean -nfd",
        "clean -f --dry-run",
        "clean -n \"$X\"",
        "clean -nd -e x",
        "stash",
        "stash -u",
        "stash push -m drop",
        "stash push -- a",
        "stash pop",
        "stash apply",
        "stash list",
        "checkout x",
        "checkout feat/x-1.2",
        "checkout -q x",
        "checkout -",
        "checkout x 2>/dev/null",
        "checkout x >/dev/null 2>&1",
        "checkout x # back to x",
        "checkout -b x",
        "checkout -b x origin/main",
        "checkout -bfoo",
        "checkout -B x origin/main",
        "checkout --orphan x",
        "checkout --track origin/x",
        "checkout --detach x",
        "checkout -m x",
        "restore --staged .",
        "restore --staged a b",
        "restore -S a",
        "restore -qS a",
        "restore a --staged",
        "restore --source=HEAD~1 --staged a",
        "restore -s HEAD --staged a",
        "switch x",
        "switch -c x",
        "switch -c x origin/main",
        "reset",
        "reset --soft HEAD~1",
        "reset --mixed",
        "reset -- a",
        "update-ref refs/heads/x HEAD",
        "worktree remove x",
        "worktree add -f x",
        "worktree prune",
        "checkout-index -a",
        "read-tree HEAD",
        "read-tree -u -m HEAD",
        "reflog",
        "prune -n",
        "stash -m drop",
        "checkout release/1.x",
        "checkout HEAD~1",
        "checkout \"$B\"",
        "update-ref -m d refs/heads/x HEAD",
        "commit -m 'clean -f asks now'",
    ] {
        for cmd in [
            format!("git {args}"),
            format!("git -C \"$D\" {args}"),
            format!("cd /x && git {args}\nls -f a b"),
        ] {
            let got = tier(&cmd);
            if got > RiskTier::Write {
                raised.push(format!("{cmd:?}: {got:?}"));
            }
        }
    }
    for cmd in [
        "bash -c \"git clean -n\"",
        "bash -c 'git checkout x' a b",
        "bash -c \"git restore --staged a\"",
    ] {
        let got = tier(cmd);
        if got > RiskTier::Write {
            raised.push(format!("{cmd:?}: {got:?}"));
        }
    }
    assert!(raised.is_empty(), "{}", raised.join("\n"));
}

#[test]
fn the_trigger_names_what_discards() {
    for (cmd, why) in [
        ("git -C d branch -D x", "git branch -D"),
        ("git clean -f", "git clean"),
        ("git stash drop", "git stash drop"),
        ("git checkout -- a", "git checkout"),
    ] {
        let input = serde_json::json!({ "command": cmd });
        let (tier, trigger) = classify_with_trigger("bash", Some(&input));
        assert_eq!(tier, RiskTier::Destructive, "{cmd:?}");
        assert_eq!(trigger.as_deref(), Some(why), "{cmd:?}");
    }
}
