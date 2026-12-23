//! A shortened diff must not say anything false about what it left out.
//!
//! Fixtures come from real git, and every line says what it is: `CHANGED` for
//! a changed line, `same` for context, `TEXT` for output that is not part of a
//! hunk. The checks read those words, never the diff markers, so they cannot
//! share a mistake with the parser they test.

use std::path::Path;
use std::process::Command;

use mur_compress::{CompressConfig, CompressEngine, ContentType};

struct Fixture {
    dir: tempfile::TempDir,
    engine: CompressEngine,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let engine = CompressEngine::new(store, CompressConfig::default()).unwrap();
        let f = Self { dir, engine };
        std::fs::create_dir(f.repo()).unwrap();
        f.git(&["init", "-q", "-b", "main"]);
        f
    }

    fn repo(&self) -> std::path::PathBuf {
        self.dir.path().join("repo")
    }

    /// Run git isolated from the machine's config. Exit status is returned, not
    /// asserted, because a conflicting merge is supposed to fail.
    fn try_git(&self, args: &[&str]) -> (bool, String) {
        let out = Command::new("git")
            .args(["-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"])
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "merge.conflictStyle=merge"])
            .args(args)
            .current_dir(self.repo())
            .env("GIT_CONFIG_GLOBAL", Path::new("/dev/null"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8(out.stdout).unwrap() + &String::from_utf8_lossy(&out.stderr),
        )
    }

    fn git(&self, args: &[&str]) -> String {
        let (ok, out) = self.try_git(args);
        assert!(ok, "git {args:?}: {out}");
        out
    }

    fn commit(&self, file: &str, body: &str, message: &str) -> String {
        std::fs::write(self.repo().join(file), body).unwrap();
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
        self.git(&["rev-parse", "HEAD"]).trim().to_string()
    }

    /// Compress and check every claim the result makes about `input`.
    fn check(&self, input: &str) -> Checked {
        let res = self.engine.compress(input, None);
        if res.hash.is_none() {
            assert_eq!(res.compressed, input, "no hash means nothing was removed");
        } else if res.content_type == ContentType::GitDiff {
            assert_honest(input, &res.compressed);
        }
        Checked {
            kind: res.content_type,
            shortened: res.hash.is_some(),
            text: res.compressed,
        }
    }
}

struct Checked {
    kind: ContentType,
    shortened: bool,
    text: String,
}

/// `(count, says_unchanged)` when `line` stands in for removed lines.
fn marker(line: &str) -> Option<(usize, bool)> {
    let inner = line.strip_prefix("... (")?.strip_suffix(')')?;
    let (n, what) = inner.split_once(' ')?;
    let unchanged = match what {
        "unchanged lines" => true,
        "lines omitted" => false,
        _ => return None,
    };
    Some((n.parse().ok()?, unchanged))
}

/// Walk `out` against `input`: shown lines are verbatim and in order, markers
/// count exactly what they replace, no changed line is missing, and only real
/// context is called unchanged.
fn assert_honest(input: &str, out: &str) {
    let lines: Vec<&str> = input.lines().collect();
    let mut shown: Vec<&str> = out.lines().collect();
    let footer = shown.pop().unwrap();
    let (mut pos, mut removed) = (0, 0);
    for line in shown {
        if let Some((n, unchanged)) = marker(line) {
            assert!(pos + n <= lines.len(), "{line:?} overruns the input");
            for hidden in &lines[pos..pos + n] {
                assert!(!hidden.contains("CHANGED"), "hid {hidden:?} in:\n{out}");
                assert!(
                    !unchanged || hidden.contains("same"),
                    "called {hidden:?} unchanged in:\n{out}"
                );
            }
            pos += n;
            removed += n;
        } else {
            assert_eq!(
                Some(&line),
                lines.get(pos),
                "at input line {pos} of:\n{out}"
            );
            pos += 1;
        }
    }
    assert_eq!(pos, lines.len(), "the end of the input is unaccounted for");
    assert!(footer.contains(&format!("; {removed} lines ")), "{footer}");
}

fn repeat(word: &str, n: usize) -> String {
    (0..n).map(|i| format!("{word} line {i}\n")).collect()
}

/// 60 lines of context, `middle`, 60 more.
fn around(middle: &str) -> String {
    format!(
        "{}{middle}{}",
        repeat("same top", 60),
        repeat("same end", 60)
    )
}

/// The reported bug: in a conflict, git marks lines from one side in the
/// second column, and those were hidden as "unchanged".
#[test]
fn conflict_keeps_both_sides() {
    let f = Fixture::new();
    f.commit("a.rs", &around("CHANGED base\n"), "base");
    f.git(&["checkout", "-q", "-b", "other"]);
    f.commit("a.rs", &around(&repeat("CHANGED theirs", 40)), "theirs");
    f.git(&["checkout", "-q", "main"]);
    f.commit("a.rs", &around(&repeat("CHANGED ours", 40)), "ours");
    assert!(!f.try_git(&["merge", "other"]).0, "must conflict");

    // The conflict markers themselves are changed lines too.
    let diff = f.git(&["diff", "-U60"]);
    assert!(diff.contains("@@@ "), "{diff}");
    let out = f.check(&diff);
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
    for want in ["<<<<<<< ", "=======", ">>>>>>> "] {
        assert!(out.text.contains(want), "lost {want:?} in:\n{}", out.text);
    }
}

#[test]
fn merge_of_three_parents_keeps_every_change() {
    let f = Fixture::new();
    f.commit("a.rs", &around("CHANGED base\n"), "base");
    let mut parents = Vec::new();
    for side in ["one", "two", "three"] {
        f.git(&["checkout", "-q", "-b", side, "main"]);
        parents.push(f.commit(
            "a.rs",
            &around(&repeat(&format!("CHANGED {side}"), 20)),
            side,
        ));
    }
    f.git(&["checkout", "-q", "main"]);
    let merged = format!(
        "{}{}",
        repeat("CHANGED one", 20),
        repeat("CHANGED merged", 20)
    );
    f.commit("a.rs", &around(&merged), "tree");
    let mut args = vec!["commit-tree", "HEAD^{tree}", "-m", "octopus"];
    for p in &parents {
        args.extend(["-p", p.as_str()]);
    }
    let commit = f.git(&args);

    let diff = f.git(&["show", "--cc", "-U60", commit.trim()]);
    assert!(diff.contains("@@@@ "), "{diff}");
    let out = f.check(&diff);
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
}

/// Commit messages and `--stat` rows are not context.
#[test]
fn show_with_stat_does_not_call_the_message_unchanged() {
    let f = Fixture::new();
    f.commit("a.rs", &around("CHANGED old\n"), "base");
    for i in 0..60 {
        std::fs::write(f.repo().join(format!("TEXT{i}.rs")), "CHANGED new\n").unwrap();
    }
    let message = format!("subject\n\n{}", repeat("TEXT body", 80));
    f.commit("a.rs", &around("CHANGED new\n"), &message);
    let out = f.check(&f.git(&["show", "--stat", "-p", "-U60"]));
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
    // Every changed file is still named.
    assert_eq!(out.text.matches("diff --git ").count(), 61);
}

/// Cutting at every line covers a hunk that ends early anywhere. (Text indented
/// with spaces is only tried after a whole hunk: inside a cut one it reads
/// exactly like the missing context.)
#[test]
fn diff_cut_anywhere_and_followed_by_text() {
    let f = Fixture::new();
    f.commit("a.rs", &around("CHANGED old\n"), "base");
    std::fs::write(f.repo().join("a.rs"), around("CHANGED new\n")).unwrap();
    let diff = f.git(&["diff", "-U12"]);
    let lines: Vec<&str> = diff.lines().collect();
    for cut in 1..=lines.len() {
        let head = lines[..cut].join("\n");
        for text in ["TEXT", "\tTEXT", "- TEXT"] {
            f.check(&format!("{head}\n{}", repeat(text, 80)));
        }
    }
}

#[test]
fn missing_final_newline_does_not_end_the_hunk() {
    let f = Fixture::new();
    let body = |w: &str| format!("{}CHANGED {w}", repeat("same", 60));
    f.commit("a.rs", &body("old"), "base");
    std::fs::write(f.repo().join("a.rs"), body("new")).unwrap();
    let diff = f.git(&["diff", "-U60"]);
    assert!(diff.contains("\\ No newline"), "{diff}");
    // `-old`, the marker, `+new`: the last change comes after the marker.
    let out = f.check(&format!("{diff}{}", repeat("TEXT", 80)));
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
    assert!(out.text.contains("+CHANGED new"), "{}", out.text);
}

/// Deleting `-- x` prints `--- x`, which looks like a file header.
#[test]
fn changed_lines_that_look_like_headers_stay_in_their_hunk() {
    let f = Fixture::new();
    f.commit("a.sql", &around("-- CHANGED a\n++ CHANGED b\n"), "base");
    std::fs::write(
        f.repo().join("a.sql"),
        around("++ CHANGED c\n-- CHANGED d\n"),
    )
    .unwrap();
    let out = f.check(&f.git(&["diff", "-U60"]));
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
}

/// `git diff | head` is still a diff, and what it shows must survive.
#[test]
fn diff_cut_by_the_end_of_the_output() {
    let f = Fixture::new();
    f.commit("a.rs", &around(&repeat("CHANGED old", 40)), "base");
    std::fs::write(f.repo().join("a.rs"), around("CHANGED new\n")).unwrap();
    let diff = f.git(&["diff", "-U60"]);
    let head: Vec<&str> = diff.lines().take(90).collect();
    let out = f.check(&head.join("\n"));
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
}

/// Text that only mentions diffs is not one.
#[test]
fn mentioning_diff_syntax_is_not_a_diff() {
    let f = Fixture::new();
    for mention in [
        "if content.contains(\"diff --git\") {",
        "diff --git a/x b/x",
        "@@ not a hunk header @@",
        "@@ -1,2 +1,2 @@ but nothing of a hunk follows",
        "--- \ntitle: x\n+++ ",
    ] {
        let input = format!("{}{mention}\n{}", repeat("TEXT", 80), repeat("TEXT", 80));
        assert_eq!(f.check(&input).kind, ContentType::Generic, "{mention:?}");
    }
}

/// A source file with a diff pasted in it is mostly not a diff.
#[test]
fn text_around_an_embedded_diff_is_not_called_unchanged() {
    let f = Fixture::new();
    f.commit("a.rs", &around("CHANGED old\n"), "base");
    std::fs::write(f.repo().join("a.rs"), around("CHANGED new\n")).unwrap();
    let diff = f.git(&["diff"]);
    let text = repeat("    TEXT", 120);
    let out = f.check(&format!("{text}{diff}{text}"));
    assert!(out.shortened);
    assert!(out.text.contains("+CHANGED new"), "{}", out.text);
}
