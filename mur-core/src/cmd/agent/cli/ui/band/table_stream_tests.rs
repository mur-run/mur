//! Review on #2743: a pipe row whose delimiter had not arrived yet could be
//! committed raw to scrollback when the band overflowed, and the rest of its
//! block — the whole table — was then latched raw behind it. The original
//! tests separated every paragraph with a blank line, the one shape that
//! never takes that path, so this file streams several shapes through every
//! band height and many delta splits and checks the same invariants on each.

use super::table_hold_tests::Run;

/// Prose with no blank lines (the shape that tears), then a table, then prose.
fn dense() -> String {
    let mut s = String::new();
    for i in 0..10 {
        s.push_str(&format!("Para P{i:02} line.\n"));
    }
    s.push_str("| HDRA | HDRB |\n|---|---|\n");
    for i in 0..4 {
        s.push_str(&format!("| T{i:02} | v{i} |\n"));
    }
    s.push_str("\nTail Z00 line.\n");
    s
}

/// The same, paragraphs separated by blank lines.
fn spaced() -> String {
    dense().replace(" line.\n", " line.\n\n")
}

/// Pipe lines that are prose: no delimiter ever follows them.
fn pipe_prose() -> String {
    let mut s = String::new();
    for i in 0..10 {
        s.push_str(&format!("| Pipe Q{i:02} is just prose\n"));
    }
    s.push_str("Tail Z00 line.\n");
    s
}

fn markers(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| {
            w.len() == 3
                && w.as_bytes()[0].is_ascii_uppercase()
                && w[1..].bytes().all(|b| b.is_ascii_digit())
        })
        .map(str::to_string)
        .chain(text.contains("HDRA").then(|| "HDRA".to_string()))
        .collect()
}

/// Stream `text` in the given deltas, settle, and check the invariants.
fn check(text: &str, deltas: &[&str], vh: u16, what: &str) {
    let mut r = Run::with_rows(80, vh, vh + 3);
    for d in deltas {
        r.app.append_delta(d, false);
        r.tick();
    }
    r.app.finish_agent_turn(text.to_string(), None);
    r.app.push_system("next note");
    for _ in 0..3 {
        r.tick();
    }
    let all = [r.scrollback(), r.screen()].concat().join("\n");
    let ctx = || format!("{what} vh={vh}:\n{all}");
    if text.contains("|---|") {
        assert!(
            !all.contains("| HDRA") && !all.contains("|---|") && !all.contains("| T0"),
            "raw table text: {}",
            ctx()
        );
        assert!(
            all.contains('╭') && all.contains('╰'),
            "not framed: {}",
            ctx()
        );
    }
    for m in markers(text) {
        assert_eq!(
            all.matches(m.as_str()).count(),
            1,
            "{m} not exactly once: {}",
            ctx()
        );
    }
}

fn corpora() -> [(&'static str, String); 3] {
    [
        ("dense", dense()),
        ("spaced", spaced()),
        ("pipe_prose", pipe_prose()),
    ]
}

#[test]
fn whole_line_and_char_deltas() {
    for (name, text) in corpora() {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let chars: Vec<String> = text.chars().map(String::from).collect();
        let chars: Vec<&str> = chars.iter().map(String::as_str).collect();
        for vh in 4..=20 {
            check(&text, &[&text], vh, &format!("{name} whole"));
            check(&text, &lines, vh, &format!("{name} by line"));
        }
        // Per-char streaming is the slow case; the heights where the band is
        // short enough to overflow mid-table are the ones that matter.
        for vh in [4u16, 5, 6, 7, 8, 12, 20] {
            check(&text, &chars, vh, &format!("{name} by char"));
        }
    }
}

/// The reply delivered as one head delta ending at each line start, then the
/// rest a line at a time: covers "header complete, delimiter not yet" at every
/// band fill level. Mid-line splits are the char-by-char case above.
#[test]
fn every_line_split() {
    for (name, text) in corpora() {
        let starts: Vec<usize> = text.match_indices('\n').map(|(i, _)| i + 1).collect();
        for vh in [4u16, 5, 6, 7, 8, 10, 14] {
            for &k in &starts {
                let (head, tail) = text.split_at(k);
                let mut deltas = vec![head];
                deltas.extend(tail.split_inclusive('\n'));
                check(&text, &deltas, vh, &format!("{name} split@{k}"));
            }
        }
    }
}
