//! Command substitution, for [`super::classify_inner`]: "visible command,
//! opaque value".
//!
//! `out=$(gh pr view 2764 --json statusCheckRollup)` used to end the proof at
//! tokenize time, on the grounds that "the output is a command we cannot
//! see". The COMMAND is visible — it sits right there between the parens.
//! Only its OUTPUT is not. So the two halves get two separate rules:
//!
//! 1. **The body must prove read-only, here.** [`lift`] cuts each unquoted
//!    `$(…)` out and hands its body to the caller's proof (the same
//!    `classify_inner` that classified the outer line). Anything other than
//!    a local read — a write, an `ssh`, an unproven head — refuses the whole
//!    command. Nesting depth is one: a `$(` inside a body refuses.
//! 2. **The output is an opaque value that never becomes a flag.** The body is
//!    replaced by a marker word. `shell_flow` accepts that marker in exactly
//!    two places — `NAME=$(…)` and `for NAME in $(…)` — and marks `NAME`
//!    opaque. Every other position (an argument, a command head, part of a
//!    longer word) still refuses; see `shell_flow` for where `"$NAME"` may go.
//!
//! Out of scope, and still refused: backticks, `$(…)` inside double quotes,
//! nested substitution, any `$` expansion inside a body (it is proved apart
//! from the line that bound the name), and a backslash anywhere in a body
//! outside single quotes (an escape is where this scanner and the shell could
//! disagree about where a body ends).

/// Delimits a marker. A control character no real command contains; a line
/// that already carries one is refused, so a marker cannot be forged.
pub(super) const MARK: char = '\u{2}';

fn marker(i: usize) -> String {
    format!("{MARK}SUBST{i}{MARK}")
}

/// Is `w` exactly one marker word — not a marker glued to other text?
pub(super) fn is_marker(w: &str) -> bool {
    w.strip_prefix(MARK)
        .and_then(|s| s.strip_suffix(MARK))
        .and_then(|s| s.strip_prefix("SUBST"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Does a word start at `i`? Bash reads `#` there as a comment to the end of
/// the line, so a quote after it opens nothing (#2776).
fn word_start(b: &[char], i: usize) -> bool {
    i == 0
        || b[i - 1].is_whitespace()
        || matches!(b[i - 1], ';' | '&' | '|' | '(' | ')' | '<' | '>')
}

/// Byte-free char index of the `'` or `"` that closes the quote opened at `i`.
fn quote_end(b: &[char], i: usize) -> Option<usize> {
    let q = b[i];
    Some(b[i + 1..].iter().position(|&c| c == q)? + i + 1)
}

/// Index of the `)` that closes a body starting at `start`, or `None` for any
/// shape this scanner does not model.
fn body_end(b: &[char], start: usize) -> Option<usize> {
    let mut i = start;
    while i < b.len() {
        match b[i] {
            '\'' => i = quote_end(b, i)?,
            '"' => {
                let end = quote_end(b, i)?;
                if b[i + 1..end].iter().any(|c| matches!(c, '\\' | '$')) {
                    return None;
                }
                i = end;
            }
            // Nesting, a subshell, an escape or a backtick: refuse. So is any
            // expansion: a body is proved in isolation, where an opaque name
            // from the outer line would look like an ordinary variable.
            '(' | '\\' | '`' | '$' | MARK => return None,
            // A comment hides the `)` from bash but not from this loop.
            '#' if word_start(b, i) => return None,
            ')' => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Replace every unquoted `$(…)` in `line` with a marker word, after `proves`
/// has accepted its body. `None` = refuse the whole command.
///
/// Quoted text is copied through untouched: a `$(` inside single quotes is
/// data, and one inside double quotes is left for `tokenize` to refuse.
pub(super) fn lift(line: &str, proves: impl Fn(&str) -> bool) -> Option<String> {
    if line.contains(MARK) {
        return None;
    }
    if !line.contains("$(") {
        return Some(line.to_string());
    }
    let b: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut n = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            '\'' | '"' => {
                let end = quote_end(&b, i)?;
                if b[i] == '"' && b[i + 1..end].contains(&'\\') {
                    return None; // `\"` would move the quote's end
                }
                out.extend(&b[i..=end]);
                i = end + 1;
            }
            // Bash reads these quotes differently from the arm above (#2776):
            // `#` at a word start comments out the rest of the line, `\`
            // makes the next byte literal, and `$'…'` / `$"…"` are their own
            // quoting forms. Each can make bash run a `$(…)` this loop would
            // copy through as quoted data, unproved.
            '#' if word_start(&b, i) => return None,
            '\\' => return None,
            '$' if matches!(b.get(i + 1), Some('\'' | '"')) => return None,
            '$' if b.get(i + 1) == Some(&'(') => {
                let end = body_end(&b, i + 2)?;
                let body: String = b[i + 2..end].iter().collect();
                if !proves(&body) {
                    return None;
                }
                out.push_str(&marker(n));
                n += 1;
                i = end + 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Some(out)
}
