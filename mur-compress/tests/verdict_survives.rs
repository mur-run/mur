//! A compressed command output must still say how the command ended. Before
//! this was enforced, a passing and a failing `cargo test` run compressed to
//! the same stub.

use mur_compress::{CompressConfig, CompressEngine, ContentType, RetrieveResult};

const EXIT: &str = "[exit code: 101]";

/// Compress with the default config; assert it really offloaded losslessly.
fn compress(input: &str, expect: ContentType) -> String {
    let dir = tempfile::tempdir().unwrap();
    let eng = CompressEngine::new(dir.path(), CompressConfig::default()).unwrap();
    let res = eng.compress(input, None);
    assert_eq!(res.content_type, expect);
    let hash = res.hash.expect("must offload, or the test proves nothing");
    match eng.retrieve(&hash, None) {
        RetrieveResult::Full {
            original_content, ..
        } => assert_eq!(original_content, input),
        other => panic!("expected Full, got {other:?}"),
    }
    res.compressed
}

/// `cargo test` output, with stderr after stdout as the bash tool joins them.
fn cargo_test(failing: Option<usize>) -> String {
    let mut o = vec!["running 400 tests".to_string()];
    for i in 0..400 {
        let verdict = if failing == Some(i) { "FAILED" } else { "ok" };
        o.push(format!("test suite::case_number_{i} ... {verdict}"));
    }
    if let Some(i) = failing {
        o.push(format!("---- suite::case_number_{i} stdout ----"));
        o.push(format!(
            "thread 'suite::case_number_{i}' panicked at src/a.rs:7:5:"
        ));
        o.push("assertion `left == right` failed: totals differ".into());
        o.push("  left: 41".into());
        o.push(" right: 42".into());
        o.push("test result: FAILED. 399 passed; 1 failed; 0 ignored".into());
    } else {
        o.push("test result: ok. 400 passed; 0 failed; 0 ignored".into());
    }
    o.push("[stderr]".into());
    for i in 0..60 {
        o.push(format!("   Compiling some-crate-{i} v1.0.0"));
    }
    if failing.is_some() {
        o.push(EXIT.into());
    }
    o.join("\n")
}

#[test]
fn passing_run_keeps_its_summary() {
    let out = compress(&cargo_test(None), ContentType::Generic);
    assert!(out.contains("test result: ok. 400 passed"), "{out}");
    assert!(!out.contains("FAILED"), "{out}");
}

#[test]
fn failing_run_names_the_test_the_reason_and_the_exit_code() {
    let out = compress(&cargo_test(Some(200)), ContentType::Generic);
    for want in [
        "test suite::case_number_200 ... FAILED",
        "panicked at src/a.rs:7:5",
        "totals differ",
        "  left: 41",
        " right: 42",
        "test result: FAILED. 399 passed; 1 failed",
        EXIT,
    ] {
        assert!(out.contains(want), "lost {want:?} in:\n{out}");
    }
    assert!(!out.contains("case_number_100 "), "noise must still go");
}

/// Many passing summaries must not crowd out the one failure among them.
#[test]
fn one_failure_among_many_passing_suites_survives() {
    let mut o = Vec::new();
    for i in 0..300 {
        o.push(format!("     Running tests/suite_{i}.rs"));
        o.push(if i == 150 {
            "test result: FAILED. 3 passed; 1 failed; 0 ignored".to_string()
        } else {
            "test result: ok. 4 passed; 0 failed; 0 ignored".to_string()
        });
    }
    let out = compress(&o.join("\n"), ContentType::Generic);
    assert!(out.contains("test result: FAILED"), "{out}");
}

/// A run where everything fails stays bounded, and says lines were left out.
#[test]
fn a_flood_of_failures_stays_bounded() {
    let mut o: Vec<String> = (0..3000)
        .map(|i| format!("test suite::case_{i} ... FAILED"))
        .collect();
    o.push(EXIT.into());
    let out = compress(&o.join("\n"), ContentType::Generic);
    assert!(out.lines().count() < 200, "{} lines", out.lines().count());
    assert!(out.contains(EXIT), "{out}");
    assert!(out.contains("failure lines not shown"), "{out}");
}

#[test]
fn log_output_keeps_failed_and_panicked() {
    let mut o: Vec<String> = (0..200).map(|i| format!("INFO step {i}")).collect();
    o[100] = "test a::b ... FAILED".into();
    o[110] = "thread 'a::b' panicked at src/a.rs:7:5:".into();
    let out = compress(&o.join("\n"), ContentType::BuildLog);
    assert!(out.contains("a::b ... FAILED"), "{out}");
    assert!(out.contains("panicked at src/a.rs:7:5"), "{out}");
}

#[test]
fn search_output_keeps_the_exit_code() {
    let mut o: Vec<String> = (0..200)
        .map(|i| format!("src/f{i}.rs:{i}: some hit number {i}"))
        .collect();
    o.push(EXIT.into());
    let out = compress(&o.join("\n"), ContentType::SearchResults);
    assert!(out.lines().any(|l| l == EXIT), "{out}");
}

#[test]
fn diff_output_keeps_a_verdict_printed_after_it() {
    let mut o = vec![
        "diff --git a/x b/x".to_string(),
        "@@ -1,2 +1,2 @@".into(),
        "-old".into(),
        "+new".into(),
    ];
    o.extend((0..200).map(|i| format!("test suite::case_{i} ... ok")));
    o.push("test result: FAILED. 199 passed; 1 failed".into());
    o.push(EXIT.into());
    let out = compress(&o.join("\n"), ContentType::GitDiff);
    assert!(out.contains("test result: FAILED"), "{out}");
    assert!(out.contains(EXIT), "{out}");
}

#[test]
fn common_runners_keep_their_verdicts() {
    for verdict in [
        "        FAIL [   0.012s] mur-core agent::start::reaps",
        "     Summary [   9.1s] 500 tests run: 499 passed, 1 failed, 0 skipped",
        "error[E0308]: mismatched types",
        "error: could not compile `mur-core` (lib) due to 1 previous error",
        "=================== 1 failed, 219 passed in 4.21s ===================",
        "--- FAIL: TestThing (0.00s)",
        "Traceback (most recent call last):",
        "npm ERR! code ELIFECYCLE",
        "make: *** [Makefile:12: test] Error 2",
        "fatal: not a git repository",
    ] {
        let mut o: Vec<String> = (0..300).map(|i| format!("plain output {i}")).collect();
        o[150] = verdict.into();
        let out = compress(&o.join("\n"), ContentType::Generic);
        assert!(out.contains(verdict), "lost {verdict:?} in:\n{out}");
    }
}

/// MCP tools wrap a whole command output in one JSON string.
#[test]
fn json_wrapped_output_keeps_the_verdict() {
    let text = cargo_test(Some(200));
    let input = serde_json::json!([{ "type": "text", "text": text }]).to_string();
    let out = compress(&input, ContentType::Json);
    for want in ["case_number_200 ... FAILED", "totals differ", EXIT] {
        assert!(out.contains(want), "lost {want:?} in:\n{out}");
    }
}

/// gcc-style diagnostics look like grep hits but are the outcome; a grep hit
/// whose source text says FAILED is not.
#[test]
fn search_output_keeps_compiler_errors_but_not_source_mentions() {
    let mut o: Vec<String> = (0..200)
        .map(|i| format!("src/f{i}.c:{i}:9: note: number {i}"))
        .collect();
    o[100] = "src/bad.c:12:5: error: expected ';'".into();
    o[120] = "src/names.rs:7: const S: &str = \"FAILED\";".into();
    let out = compress(&o.join("\n"), ContentType::SearchResults);
    assert!(out.contains("src/bad.c:12:5: error"), "{out}");
    assert!(!out.contains("names.rs"), "{out}");
}

/// Few but very long lines must still shrink now that more lines are kept.
#[test]
fn long_lines_are_clipped() {
    let input = vec!["word ".repeat(1000); 15].join("\n");
    let out = compress(&input, ContentType::Generic);
    assert!(out.len() < input.len() / 8, "{} bytes", out.len());
}

/// nextest indents its verdict lines, so they look like diff context.
#[test]
fn diff_output_keeps_indented_verdicts_after_the_hunk() {
    let fail = "        FAIL [   0.012s] mur-core agent::start::reaps";
    let summary = "     Summary [   9.1s] 200 tests run: 199 passed, 1 failed, 0 skipped";
    let mut o = vec![
        "diff --git a/x b/x".to_string(),
        "@@ -1,2 +1,2 @@".into(),
        " same".into(),
        "-old".into(),
        "+new".into(),
    ];
    o.extend((0..200).map(|i| format!("        PASS [   0.010s] mur-core case_{i}")));
    o.insert(100, fail.into());
    o.push(summary.into());
    o.extend((0..20).map(|i| format!("    trailing {i}")));
    let out = compress(&o.join("\n"), ContentType::GitDiff);
    assert!(out.contains(fail), "{out}");
    assert!(out.contains(summary), "{out}");
}

/// Source text inside a hunk is not an outcome, whatever it says.
#[test]
fn diff_context_that_mentions_a_failure_is_still_trimmed() {
    let mut o = vec!["diff --git a/x b/x".to_string(), "@@ -1,40 +1,41 @@".into()];
    o.extend((0..40).map(|i| format!(" context {i}")));
    o[20] = " assert FAILED here".into();
    o.push("+new".into());
    let out = compress(&o.join("\n"), ContentType::GitDiff);
    assert!(!out.contains("assert FAILED here"), "{out}");
}

#[test]
fn coloured_linker_and_go_failures_survive() {
    for verdict in [
        "test a::b ... \u{1b}[31mFAILED\u{1b}[0m",
        "\u{1b}[1m\u{1b}[31merror[E0308]\u{1b}[0m\u{1b}[1m: mismatched types\u{1b}[0m",
        "clang: error: linker command failed with exit code 1",
        "collect2: error: ld returned 1 exit status",
        "a.o: in function `main': undefined reference to `foo'",
        "LINK : fatal error LNK1120: 1 unresolved externals",
        "panic: runtime error: index out of range [3] with length 3",
        "fatal error: all goroutines are asleep - deadlock!",
        "test_login...FAILED",
        "app:ERROR:cannot bind port",
    ] {
        let mut o: Vec<String> = (0..300).map(|i| format!("plain output {i}")).collect();
        o[150] = verdict.into();
        let out = compress(&o.join("\n"), ContentType::Generic);
        assert!(out.contains(verdict), "lost {verdict:?} in:\n{out}");
    }
}

/// Reading a source file must not report failures that never happened.
#[test]
fn source_code_is_not_a_failure() {
    for code in [
        "        Error::NotFound => None,",
        "    tracing::event!(Level::ERROR, \"x\");",
        "    logging.ERROR,",
        "    error: Option<String>,",
        "    FAILED::from(x)",
    ] {
        let mut o: Vec<String> = (0..300).map(|i| format!("    let v{i} = {i};")).collect();
        o.splice(100..200, std::iter::repeat_n(code.to_string(), 100));
        let out = compress(&o.join("\n"), ContentType::Generic);
        assert!(!out.contains("not shown"), "{code:?} in:\n{out}");
        assert!(!out.contains(code), "{code:?} in:\n{out}");
    }
}

/// The "not shown" count is about what the reader sees, not the rescue cap.
#[test]
fn omitted_count_ignores_lines_that_are_shown() {
    // The log compressor shows every ERROR line, past the rescue cap.
    let mut o: Vec<String> = (0..100).map(|i| format!("ERROR boom {i}")).collect();
    o.extend((0..2000).map(|i| format!("INFO step {i}")));
    let out = compress(&o.join("\n"), ContentType::BuildLog);
    assert!(out.contains("ERROR boom 50"), "{out}");
    assert!(!out.contains("not shown"), "a shown line was counted");

    // Plain text does leave some out, and says exactly how many.
    let mut o: Vec<String> = (0..100).map(|i| format!("case_{i} ... FAILED")).collect();
    o.extend((0..2000).map(|i| format!("plain output {i}")));
    let out = compress(&o.join("\n"), ContentType::Generic);
    let shown = out.lines().filter(|l| l.ends_with("FAILED")).count();
    let note = format!("[{} more failure lines not shown]", 100 - shown);
    assert!(out.contains(&note), "want {note:?} in:\n{out}");
}
