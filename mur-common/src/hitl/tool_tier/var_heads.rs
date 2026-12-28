//! Values a variable head runs, for the whole-text fallback scan (#2942).
//!
//! When `dest::unproven_text` cannot rewrite a line (a heredoc, a
//! here-string, a `for IFS` loop), the deny-list scans the text as written.
//! There `c=sudo; $c ls` shows the word `c=sudo` and the word `$c`, never
//! `sudo`, so the line fell to `Write` while `export IFS=:; c=sudo; $c ls`
//! (which the rewrite handles) came out `Privileged`.
//!
//! This appends, for every command head that is a bare reference (`$c`,
//! `${c}`, `"$c"`), each literal value the text binds to that name
//! (`c=…`, `export c=…`, `for c in …`). It can only ADD words to the scan,
//! so it can only raise a tier. It does not model word splitting: a value
//! is appended as written, which is what every IFS-free run would execute.

/// Reserved words that may precede the real head of a simple command.
const KEYWORDS: &[&str] = &[
    "do", "then", "else", "elif", "if", "while", "until", "!", "{",
];

/// Commands that run another command named later in their arguments. Their
/// options and option values (`time -p`, `nice -n 5`, `timeout 5s`) sit
/// between them and the head, so every reference after one, up to the end
/// of the simple command, is treated as a head. Over-reading is the safe
/// direction on this fallback scan: it can only raise a tier.
const RUNNERS: &[&str] = &[
    "time", "env", "command", "exec", "nohup", "builtin", "nice", "timeout", "xargs", "setsid",
    "stdbuf", "ionice",
];

/// `find` actions whose next words are a command it runs.
const EXEC_ACTIONS: &[&str] = &["-exec", "-execdir", "-ok", "-okdir"];

/// Characters that end a simple command outside quotes.
const SEPARATORS: &[char] = &[';', '&', '|', '\n', '(', ')', '`'];

enum Tok {
    Word(String),
    Sep,
}

/// `text`, plus ` ; <value>` for each value a variable head may run, in the
/// text as written or in another reading of it (`$c"" ls`, `\time $c ls`).
pub(super) fn with_values(text: &str) -> String {
    append_values(text, text)
}

/// `scanned`, plus the values the variable heads of `text` may run.
pub(super) fn append_values(scanned: &str, text: &str) -> String {
    // Reading a backslash as an escape can join a head to the word before it,
    // so the text is read without that as well: a reading is only ever added.
    let mut values = head_values(split(text, false));
    let mut add = |reading: &str| {
        for v in head_values(split(reading, true)) {
            if !values.contains(&v) {
                values.push(v);
            }
        }
    };
    add(text);
    for reading in crate::hitl::quoting::readings(text) {
        add(&reading);
    }
    let mut out = scanned.to_string();
    for v in values {
        out.push_str(" ; ");
        out.push_str(&v);
    }
    out
}

/// Each value `toks` binds to a name it uses as a command head.
fn head_values(toks: Vec<Tok>) -> Vec<String> {
    let mut bound: Vec<(String, String)> = Vec::new();
    let mut heads: Vec<String> = Vec::new();
    let mut at_head = true;
    // After a runner or a `find -exec`: every reference is a head.
    let mut runs_rest = false;
    let mut i = 0;
    while i < toks.len() {
        let Tok::Word(w) = &toks[i] else {
            at_head = true;
            runs_rest = false;
            i += 1;
            continue;
        };
        if let Some((k, v)) = assignment(w) {
            bound.push((k.to_string(), dequote(v)));
            i += 1;
            continue;
        }
        if w == "for"
            && let Some(Tok::Word(name)) = toks.get(i + 1)
            && matches!(toks.get(i + 2), Some(Tok::Word(kw)) if kw == "in")
        {
            i += 3;
            while let Some(Tok::Word(v)) = toks.get(i) {
                bound.push((name.clone(), dequote(v)));
                i += 1;
            }
            continue;
        }
        if RUNNERS.contains(&w.as_str()) || EXEC_ACTIONS.contains(&w.as_str()) {
            runs_rest = true;
        } else if runs_rest || (at_head && !KEYWORDS.contains(&w.as_str())) {
            if let Some(name) = reference(w) {
                heads.push(name.to_string());
            }
            at_head = false;
        }
        i += 1;
    }
    bound
        .into_iter()
        .filter(|(k, v)| heads.contains(k) && !v.is_empty())
        .map(|(_, v)| v)
        .collect()
}

/// Split into words and separators, keeping quotes inside words. With
/// `escapes`, a backslash takes the next character into the word.
fn split(text: &str, escapes: bool) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let flush = |cur: &mut String, out: &mut Vec<Tok>| {
        if !cur.is_empty() {
            out.push(Tok::Word(std::mem::take(cur)));
        }
    };
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                cur.push(c);
                if escapes && c == '\\' && q == '"' {
                    cur.extend(chars.next());
                } else if c == q {
                    quote = None;
                }
            }
            None if escapes && c == '\\' => {
                cur.push(c);
                cur.extend(chars.next());
            }
            None if c == '\'' || c == '"' => {
                cur.push(c);
                quote = Some(c);
            }
            None if c == '$' && chars.peek() == Some(&'(') => {
                flush(&mut cur, &mut out);
                chars.next();
                out.push(Tok::Sep);
            }
            None if SEPARATORS.contains(&c) => {
                flush(&mut cur, &mut out);
                out.push(Tok::Sep);
            }
            None if c.is_whitespace() => flush(&mut cur, &mut out),
            None => cur.push(c),
        }
    }
    flush(&mut cur, &mut out);
    out
}

fn is_name(s: &str) -> bool {
    let mut cs = s.chars();
    cs.next()
        .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && cs.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// `name=value` with an unquoted, valid name.
fn assignment(w: &str) -> Option<(&str, &str)> {
    let (k, v) = w.split_once('=')?;
    is_name(k).then_some((k, v))
}

/// `$name`, `${name}`, or either in double quotes.
fn reference(w: &str) -> Option<&str> {
    let w = w
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(w);
    let r = w.strip_prefix('$')?;
    let r = r
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(r);
    is_name(r).then_some(r)
}

fn dequote(v: &str) -> String {
    v.chars().filter(|c| *c != '\'' && *c != '"').collect()
}

#[cfg(test)]
mod tests {
    use super::with_values;

    #[test]
    fn a_variable_head_adds_its_values() {
        for (cmd, want) in [
            ("read IFS <<< :; c=sudo; $c ls", "sudo"),
            ("for IFS in :; do c=rm; $c -rf /; done", "rm"),
            ("c='curl -s'; \"$c\" http://x <<< y", "curl -s"),
            ("for h in sudo doas; do ${h} ls; done > f", "doas"),
            ("x=1 $c ls; c=sudo", "sudo"),
        ] {
            let got = with_values(cmd);
            assert!(got.ends_with(want), "{cmd} -> {got}");
        }
    }

    #[test]
    fn a_head_behind_prefix_options_or_an_exec_slot_adds_its_values() {
        for (cmd, want) in [
            ("read IFS <<< :; c=sudo; time -p $c ls", "sudo"),
            ("read IFS <<< :; c=sudo; nice -n 5 $c ls", "sudo"),
            ("read IFS <<< :; c=sudo; timeout 5s $c ls", "sudo"),
            ("read IFS <<< :; c=sudo; env -i $c ls", "sudo"),
            ("read IFS <<< :; c=rm; find . -exec $c {} +", "rm"),
            ("read IFS <<< :; c=rm; find . -execdir \"$c\" {} \\;", "rm"),
            ("read IFS <<< :; c=rm; find . -ok ${c} {} \\;", "rm"),
            ("read IFS <<< :; c=rm; ls | xargs -0 $c", "rm"),
        ] {
            let got = with_values(cmd);
            assert!(got.ends_with(want), "{cmd} -> {got}");
        }
    }

    #[test]
    fn a_value_used_only_as_an_argument_adds_nothing() {
        for cmd in [
            "c=rm; echo $c > f",
            "c=sudo; printf %s \"$c\" <<< x",
            "c=sudo; $d ls <<< x",
        ] {
            assert_eq!(with_values(cmd), cmd);
        }
    }
}
