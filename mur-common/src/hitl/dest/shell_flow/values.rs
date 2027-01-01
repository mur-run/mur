//! The words bash makes of `$NAME`, and what may change the name unseen.

use std::collections::HashMap;

use super::{Names, Word, is_name, whole_ref_name};

/// Builtins and keywords that can set or unset a name they are given.
const REBINDERS: &[&str] = &[
    "eval",
    "builtin",
    "command",
    "declare",
    "typeset",
    "local",
    "readonly",
    "export",
    "unset",
    "read",
    "readarray",
    "mapfile",
    "getopts",
    "let",
    "printf",
    "wait",
    "trap",
    "compgen",
    "fc",
    "coproc",
    "time",
    "for",
    "select",
    "function",
    "case",
    "{",
    "[[",
];

/// Builtins that run a file nobody showed.
const SOURCES: &[&str] = &[".", "source"];

/// May `seg` give `name` a value this pass does not see? `x=a y=b` changes
/// both names; a program the shell starts changes none.
pub(super) fn may_rebind(seg: &[Word], name: &str) -> bool {
    let names_it = |w: &Word| {
        w.text
            .split(|c: char| c != '_' && !c.is_ascii_alphanumeric())
            .any(|part| part == name)
    };
    let is_assignment = |w: &&Word| w.text.contains('=');
    if seg.iter().take_while(is_assignment).any(names_it) {
        return true;
    }
    let Some((head, args)) = seg
        .iter()
        .position(|w| !is_assignment(&w))
        .and_then(|at| seg[at..].split_first())
    else {
        return false;
    };
    // Anywhere in the word: `printf -vx` sets `x`.
    let may_set =
        |w: &Word| !w.is_exact() || w.text.contains(name) || SOURCES.contains(&w.text.as_str());
    match head.text.as_str() {
        _ if !head.is_exact() => true,
        // Without `-v NAME` it only prints.
        "printf"
            if args
                .first()
                .is_some_and(|w| !w.text.starts_with(['-', '$'])) =>
        {
            false
        }
        h if SOURCES.contains(&h) => true,
        h => REBINDERS.contains(&h) && args.iter().any(may_set),
    }
}

/// More combinations than this is not a command a reviewer reads.
const MAX_EXPANSIONS: usize = 64;

/// `seg` once for each combination of the values its names hold, or `None`
/// past [`MAX_EXPANSIONS`]. The proof leaves an unquoted `a$x` as written, so
/// it asks; the deny-list reads its values too.
pub(super) fn fill_all(
    seg: &[Word],
    held: &[(&String, &Vec<String>)],
    names: Names,
) -> Option<Vec<Vec<Word>>> {
    let mut combos: Vec<HashMap<&str, &str>> = vec![HashMap::new()];
    for (name, vals) in held {
        if combos.len() * vals.len() > MAX_EXPANSIONS {
            return None;
        }
        let with =
            |c: &HashMap<_, _>, v| c.clone().into_iter().chain([(name.as_str(), v)]).collect();
        combos = combos
            .iter()
            .flat_map(|c| vals.iter().map(move |v| with(c, v.as_str())))
            .collect();
    }
    let segs = combos.iter().map(|c| {
        seg.iter()
            .flat_map(|w| fill(w, c, names))
            .collect::<Vec<_>>()
    });
    Some(segs.filter(|s| !s.is_empty()).collect())
}

/// `$NAME` or `${NAME}` at the start of `s`, and what follows it.
pub(in crate::hitl::dest) fn plain_ref(s: &str) -> Option<(&str, &str)> {
    let s = s.strip_prefix('$')?;
    let (body, close) = match s.strip_prefix('{') {
        Some(body) => (body, "}"),
        None => (s, ""),
    };
    let end = body
        .find(|c: char| c != '_' && !c.is_ascii_alphanumeric())
        .unwrap_or(body.len());
    let (name, rest) = body.split_at(end);
    is_name(name, false).then_some((name, rest.strip_prefix(close)?))
}

/// The words bash makes of `w` when each name in `held` has that value. An
/// unquoted value is split at blanks, so it may give several words or none.
fn fill(w: &Word, held: &HashMap<&str, &str>, names: Names) -> Vec<Word> {
    let unquoted_too = names == Names::Scan || whole_ref_name(w).is_some();
    let blank = Word {
        text: String::new(),
        raw: String::new(),
        ..w.clone()
    };
    let mut out = Vec::new();
    let mut cur = blank.clone();
    let mut started = false;
    let mut quote = None;
    let mut rest = w.raw.as_str();
    while let Some(c) = rest.chars().next() {
        if quote != Some('\'')
            && (quote.is_some() || unquoted_too)
            && let Some((name, after)) = plain_ref(rest)
            && let Some(value) = held.get(name)
        {
            rest = after;
            if quote.is_some() {
                cur.text.push_str(value);
                // Closes the double quotes and opens them again.
                cur.raw.extend(["\"", &as_quoted(value), "\""]);
                continue;
            }
            for (i, part) in value.split([' ', '\t', '\n']).enumerate() {
                if i > 0 && std::mem::take(&mut started) {
                    out.push(std::mem::replace(&mut cur, blank.clone()));
                }
                started |= !part.is_empty();
                cur.text.push_str(part);
                cur.raw.push_str(&as_unquoted(part));
            }
            continue;
        }
        rest = &rest[c.len_utf8()..];
        cur.raw.push(c);
        started = true;
        match quote {
            Some(q) if q == c => quote = None,
            None if matches!(c, '\'' | '"') => quote = Some(c),
            _ => cur.text.push(c),
        }
    }
    if started {
        out.push(cur);
    }
    out
}

/// `value` spelled so that every character stands for itself.
fn as_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'"'"'"#))
}

/// Bash still matches `*?[` in an unquoted value against file names, but
/// quotes and braces in it are ordinary characters.
fn as_unquoted(part: &str) -> String {
    let mut raw = String::new();
    for c in part.chars() {
        match c {
            '\'' => raw.push_str(r#""'""#),
            '"' | '{' => raw.extend(['\'', c, '\'']),
            c => raw.push(c),
        }
    }
    raw
}
