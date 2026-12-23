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
    if shown
        .last()
        .is_some_and(|l| l.ends_with(" more failure lines not shown]"))
    {
        shown.pop();
    }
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

/// A real diff with changes near both ends and 300 lines of context between.
fn two_changes(f: &Fixture, args: &[&str]) -> String {
    let body = |w: &str| {
        format!(
            "same first\nCHANGED early {w}\n{}CHANGED late {w}\n{}",
            repeat("same mid", 300),
            repeat("same end", 100)
        )
    };
    f.commit("a.rs", &body("old"), "base");
    std::fs::write(f.repo().join("a.rs"), body("new")).unwrap();
    f.git(args)
}

const LATE: [&str; 2] = ["CHANGED late old", "CHANGED late new"];

fn assert_shows(out: &Checked, wanted: &[&str]) {
    for want in wanted {
        assert!(out.text.contains(want), "lost {want:?} in:\n{}", out.text);
    }
}

/// stderr printed into the middle of a hunk does not end it.
#[test]
fn output_inside_a_hunk_does_not_hide_later_changes() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff", "-U400"]);
    let lines: Vec<&str> = diff.lines().collect();
    let header = lines.iter().position(|l| l.starts_with("@@ ")).unwrap();
    // Right after the header, before the first change, after it, and far in.
    for at in [header + 1, header + 2, header + 4, header + 100] {
        let (a, b) = lines.split_at(at);
        let out = f.check(&format!(
            "{}\nTEXT warning\n{}\n",
            a.join("\n"),
            b.join("\n")
        ));
        assert_eq!(out.kind, ContentType::GitDiff, "at {at}");
        assert!(out.shortened);
        assert_shows(&out, &LATE);
    }
}

/// Hand-edited patches often carry stale counts.
#[test]
fn a_header_that_counts_too_few_lines_does_not_hide_changes() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff", "-U400"]);
    let header = diff.lines().find(|l| l.starts_with("@@ ")).unwrap();
    for stale in [
        "@@ -1,3 +1,3 @@",
        "@@ -1,403 +1,3 @@",
        "@@ -1,3 +1,403 @@",
        "@@ -0,0 +0,0 @@",
        "@@ -0,0 +1,403 @@",
        "@@ -1,403 +0,0 @@",
    ] {
        let out = f.check(&diff.replace(header, stale));
        assert_eq!(out.kind, ContentType::GitDiff, "{stale}");
        assert!(out.shortened);
        assert_shows(&out, &LATE);
    }
}

/// `git diff | head; cargo nextest run`: the indented results fit the missing
/// context exactly, so none of them may be called unchanged.
#[test]
fn test_results_after_a_cut_diff_are_not_called_unchanged() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff", "-U400"]);
    let cut: Vec<&str> = diff.lines().take(9).collect();
    let pass = repeat("        PASS [   0.010s] TEXT", 60);
    let fail = "        FAIL [   0.010s] TEXT broken\n";
    let summary = "     Summary [   9.1s] 121 tests run: 120 passed, 1 failed\n";
    let out = f.check(&format!(
        "{}\n{pass}{fail}{pass}{summary}{pass}",
        cut.join("\n")
    ));
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
    assert_shows(&out, &[fail.trim(), summary.trim()]);
}

#[test]
fn coloured_diff_is_a_diff() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff", "--color=always", "-U400"]);
    assert!(diff.contains("\x1b["), "{diff}");
    let out = f.check(&diff);
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
    assert_shows(&out, &LATE);
    assert_shows(&out, &["\x1b[", "unchanged lines)"]);
}

#[test]
fn crlf_diff_keeps_every_change() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff", "-U400"]).replace('\n', "\r\n");
    let out = f.check(&diff);
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
    assert_shows(&out, &LATE);
}

/// A hunk that promises far more lines than follow must not overflow.
#[test]
fn absurd_line_counts_are_harmless() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff", "-U400"]);
    let header = diff.lines().find(|l| l.starts_with("@@ ")).unwrap();
    let max = usize::MAX;
    let out = f.check(&diff.replace(header, &format!("@@ -1,{max} +1,{max} @@")));
    assert_eq!(out.kind, ContentType::GitDiff);
    assert_shows(&out, &LATE);
    // Too big to be a number at all: not a hunk, and not a panic.
    f.check(&diff.replace(header, &format!("@@ -1,{max}0 +1,{max}0 @@")));
}

/// Output after a finished diff is still shortened, bullets and all.
#[test]
fn a_finished_diff_does_not_keep_all_later_dashes() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff"]);
    let out = f.check(&format!(
        "{diff}TEXT total\n{}",
        repeat("-rw-r--r-- TEXT", 300)
    ));
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
}

/// Results that outnumber the missing lines use up the hunk's count, so it looks
/// complete. The surplus gives it away.
#[test]
fn test_results_that_fill_a_cut_hunk_are_not_called_unchanged() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff", "-U30"]);
    let cut: Vec<&str> = diff.lines().take(9).collect();
    let fail = "        FAIL [   0.010s] TEXT broken\n";
    let pass = repeat("        PASS [   0.010s] TEXT", 200);
    for before in [5, 15, 30, 100] {
        let head = repeat("        PASS [   0.010s] TEXT", before);
        let out = f.check(&format!("{}\n{head}{fail}{pass}", cut.join("\n")));
        assert!(out.shortened);
        assert_shows(&out, &[fail.trim()]);
    }
}

/// Being careful must not cost whole diffs their "unchanged" labels.
#[test]
fn whole_hunks_still_call_their_context_unchanged() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff", "-U400"]);
    let plain = &diff[diff.find("--- ").unwrap()..];
    for input in [
        diff.clone(),
        format!("{diff}\ncommit TEXT\n"),
        format!("{diff}{diff}"),
        format!("{plain}{plain}"),
    ] {
        let hunks = input.matches("\n@@ ").count();
        let out = f.check(&input);
        assert_eq!(out.text.matches("unchanged lines)").count(), 2 * hunks);
    }
}

/// The interruption may itself be indented, and so use up the hunk's count
/// before the hunk's own lines are through.
#[test]
fn indented_output_inside_a_hunk_does_not_hide_later_changes() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff", "-U400"]);
    let at = diff.find("-CHANGED late").unwrap();
    let (a, b) = diff.split_at(at);
    let trace = repeat("  File \"TEXT.py\", in f", 110);
    let out = f.check(&format!(
        "{a}Traceback (most recent call last):\n{trace}ValueError: TEXT\n{b}"
    ));
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
    assert_shows(&out, &LATE);
}

/// A stale header and an interruption at once.
#[test]
fn output_after_a_stale_count_does_not_hide_later_changes() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff", "-U400"]);
    let header = diff.lines().find(|l| l.starts_with("@@ ")).unwrap();
    let stale = diff.replace(header, "@@ -1,3 +1,3 @@");
    let at = stale.find(" same mid line 50\n").unwrap();
    let (a, b) = stale.split_at(at);
    let out = f.check(&format!("{a}TEXT warning\n{b}"));
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
    assert_shows(&out, &LATE);
}

/// A lone hunk header does not turn bullets far below it into changes.
#[test]
fn a_stray_hunk_header_does_not_make_a_log_a_diff() {
    let f = Fixture::new();
    let log = repeat("INFO TEXT", 500);
    let bullets = repeat("- TEXT item", 40);
    let out = f.check(&format!("@@ -1,2 +1,2 @@\n{log}{bullets}"));
    assert_eq!(out.kind, ContentType::BuildLog);
}

/// Tools that trim trailing spaces leave `- ` in a merge as a bare `-`.
#[test]
fn trimmed_markers_in_a_merge_are_still_changes() {
    let f = Fixture::new();
    let context = repeat("  same", 60);
    let diff = format!(
        "@@@ -1,161 -1,160 +1,160 @@@\n{context}-\n{context}{}",
        repeat("  same", 40)
    );
    let out = f.check(&diff);
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
    assert!(out.text.lines().any(|l| l == "-"), "{}", out.text);
}

/// Not every tool colours with the same escapes git uses.
#[test]
fn other_terminal_escapes_do_not_hide_changes() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff", "-U400"]);
    for escape in ["\x1b(B\x1b[m", "\x1b]8;;file:///a\x1b\\", "\x1b]8;;\x07"] {
        let styled: String = diff.lines().map(|l| format!("{escape}{l}\n")).collect();
        let out = f.check(&styled);
        assert_eq!(out.kind, ContentType::GitDiff, "{escape:?}");
        assert!(out.shortened);
        assert_shows(&out, &LATE);
    }
}

/// Colours may separate their parameters with colons (`38:5:1`).
#[test]
fn colon_separated_colours_do_not_hide_anything() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff", "-U400"]);
    let styled: String = diff
        .lines()
        .map(|l| format!("\x1b[38:5:1m{l}\x1b[0m\n"))
        .collect();
    let out = f.check(&styled);
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
    assert_shows(&out, &LATE);

    let text = repeat("TEXT", 100);
    let out = f.check(&format!(
        "{text}\x1b[38:2::255:0:0mFAIL\x1b[0m broken\n{text}"
    ));
    assert!(out.shortened);
    assert_shows(&out, &["broken"]);
}

/// A blank line right after the header fits no side of a one-sided hunk, and
/// uses up the count of a one-line hunk. Neither may hide what follows.
#[test]
fn a_blank_line_after_the_header_does_not_hide_changes() {
    let f = Fixture::new();
    let text = repeat("TEXT", 80);
    for (header, body) in [
        ("@@ -1,2 +0,0 @@", "-CHANGED a\n-CHANGED b\n"),
        ("@@ -0,0 +1,2 @@", "+CHANGED a\n+CHANGED b\n"),
        ("@@ -1 +1 @@", "-CHANGED a\n+CHANGED b\n"),
    ] {
        for gap in ["\n", "\n\n", "TEXT warning\n\n", "\nTEXT warning\n"] {
            // Text on both sides, so that no line is kept for its position.
            let out = f.check(&format!("{text}{header}\n{gap}{body}{text}"));
            assert_eq!(out.kind, ContentType::GitDiff, "{header} {gap:?}");
            assert!(out.shortened);
            assert_shows(&out, &["CHANGED a", "CHANGED b"]);
        }
    }
}

/// Blank lines must not make a stray header reach bullets far below it.
#[test]
fn a_stray_header_and_blank_lines_do_not_make_a_log_a_diff() {
    let f = Fixture::new();
    let log = repeat("INFO TEXT\n\nINFO TEXT", 200);
    let bullets = repeat("- TEXT item", 40);
    for header in ["@@ -1,2 +1,2 @@", "@@ -1,2 +0,0 @@", "@@ -1 +1 @@"] {
        for gap in [log.as_str(), &"\n".repeat(25)] {
            let out = f.check(&format!("{header}\n{gap}{bullets}"));
            assert_ne!(out.kind, ContentType::GitDiff, "{header} {gap:?}");
        }
    }
}

/// Code in a cut hunk that mentions errors must not use up the room for the
/// failures printed after it.
#[test]
fn code_in_a_cut_hunk_does_not_crowd_out_failures() {
    let f = Fixture::new();
    let body = |w: &str| format!("CHANGED {w}\n{}", repeat("same ERROR", 300));
    f.commit("a.rs", &body("old"), "base");
    std::fs::write(f.repo().join("a.rs"), body("new")).unwrap();
    let diff = f.git(&["diff", "-U400"]);
    let cut: Vec<&str> = diff.lines().take(150).collect();
    let out = f.check(&format!(
        "{}\n{}",
        cut.join("\n"),
        repeat("FAILED TEXT", 50)
    ));
    assert_eq!(out.kind, ContentType::GitDiff);
    assert!(out.shortened);
    assert_eq!(out.text.matches("FAILED TEXT").count(), 50, "{}", out.text);
    assert!(out.text.contains("more failure lines not shown]"));
}

/// An indented reason belongs to the error above it, even inside a hunk.
#[test]
fn an_error_inside_a_hunk_keeps_its_indented_reason() {
    let f = Fixture::new();
    let diff = two_changes(&f, &["diff", "-U400"]);
    let at = diff.find(" same mid line 150\n").unwrap();
    let (a, b) = diff.split_at(at);
    let out = f.check(&format!("{a}error: TEXT broke\n   --> TEXT why\n{b}"));
    assert!(out.shortened);
    assert_shows(&out, &["error: TEXT broke", "TEXT why"]);
    assert_shows(&out, &LATE);
}
