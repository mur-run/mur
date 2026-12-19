//! Arithmetic contexts inside a word: can an expansion assign a variable?
//!
//! Split out of `shell_flow` unchanged; see [`expansion_may_assign`].

use super::is_name;

/// Punctuation an arithmetic span may hold besides names, digits, `$NAME`
/// and blanks. An allowlist: quotes, brackets, braces and anything a future
/// shell adds make the span unproved. `=` never gets here (refused first).
const ARITH_PUNCT: &[u8] = b"+-*/%<>&|^!~?:(),#";

/// Can an expansion inside `w` assign a variable?
///
/// `${NAME=…}` / `${NAME:=…}` assign when `NAME` is unset (or, with `:`,
/// empty), and arithmetic assigns wherever bash evaluates it: `$((IFS=1))`,
/// `$[IFS=1]`, an array subscript `${a[IFS=1]}`, a substring offset
/// `${x:IFS=1}`. Any of these rebinds `IFS` from inside a word, quoted or
/// not, and nothing in [`super::binding`] sees it. The tracker models every binding
/// it trusts, so a word that can bind behind its back refuses the line.
///
/// The operator check is shape-blind on purpose: any `=`, `++` or `--`
/// inside a `${…}`, `$((…))` or `$[…]` body counts, nested bodies included.
/// That over-reports (`${x:-a=b}`, `${x#--}`, a quoted literal); a false hit
/// only refuses.
///
/// The source text alone cannot prove arithmetic read-only, because bash
/// evaluates a variable's value as an expression in turn: `n=IFS=1;
/// echo "${a[n]}"` assigns with no operator inside the brackets. So every
/// name an arithmetic context reads must be one `is_int` vouches for (see
/// [`super::expand`]), and the span itself must pass [`arith_span_ok`]. `${!…}`
/// refuses outright: the target of an indirection can itself be a
/// subscript (`ref='a[n]'; ${!ref}`), and its text is not on the line.
pub(in super::super) fn expansion_may_assign(w: &str, is_int: &dyn Fn(&str) -> bool) -> bool {
    let b = w.as_bytes();
    let mut i = 0;
    while i + 1 < b.len() {
        let (open, close, whole_arith) = match (b[i], b[i + 1]) {
            (b'$', b'{') => (b'{', b'}', false),
            // `$((` only: a `$(…)` command-substitution body is split into
            // its own segments and tracked like the outer line.
            (b'$', b'(') if b.get(i + 2) == Some(&b'(') => (b'(', b')', true),
            (b'$', b'[') => (b'[', b']', true),
            _ => {
                i += 1;
                continue;
            }
        };
        let start = i + 2;
        let body = &w[start..start + closing(&b[start..], open, close)];
        if body.contains('=') || body.contains("++") || body.contains("--") {
            return true;
        }
        if !whole_arith && body.starts_with('!') {
            return true;
        }
        let mut spans = if whole_arith {
            vec![body]
        } else {
            param_arith(body)
        };
        // `${#a[n]}` is a length and `${#:n}` the parameter `#`; bash picks
        // by what follows, so both readings are scanned.
        if !whole_arith && let Some(r) = body.strip_prefix('#') {
            spans.extend(param_arith(r));
        }
        if spans.iter().any(|s| !arith_span_ok(s, is_int)) {
            return true;
        }
        // Rescan from inside the body so nested expansions are seen too.
        i = start;
    }
    false
}

/// Length of `b` up to the byte that closes a body already opened once.
fn closing(b: &[u8], open: u8, close: u8) -> usize {
    let mut depth = 1usize;
    for (j, &c) in b.iter().enumerate() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return j;
            }
        }
    }
    b.len()
}

/// The parts of a `${…}` body bash evaluates as arithmetic, read with the
/// parameter starting at `s[0]`: an indexed subscript (`a[…]`) and a
/// substring offset and length (`x:…`, but not the `:-` `:=` `:?` `:+`
/// operators). The caller handles a leading `#` / `!`.
fn param_arith(s: &str) -> Vec<&str> {
    let mut n = s
        .find(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
        .unwrap_or(s.len());
    // `${@:1:n}`, `${*:n}` and the other one-character parameters.
    if n == 0 && s.starts_with(['@', '*', '?', '$', '!', '#', '-']) {
        n = 1;
    }
    let mut rest = &s[n..];
    let mut out = Vec::new();
    if let Some(r) = rest.strip_prefix('[') {
        let end = closing(r.as_bytes(), b'[', b']');
        let sub = &r[..end];
        if sub != "@" && sub != "*" {
            out.push(sub);
        }
        rest = r.get(end + 1..).unwrap_or("");
    }
    if let Some(r) = rest.strip_prefix(':')
        && !r.starts_with(['-', '=', '?', '+'])
    {
        out.push(r);
    }
    out
}

/// Does every value `span` reads come from a name `is_int` vouches for?
///
/// Allowlist: digits (`0x1f` is one run), names `is_int` accepts, `$NAME` /
/// `${NAME}` for such a name, blanks and [`ARITH_PUNCT`]. A `$` reference
/// glued to a word character is refused, because the expanded text joins
/// it into another name (`n$n` with `n=1` reads `n1`). Base digits
/// (`16#ff`) are over-reported, which only refuses.
fn arith_span_ok(span: &str, is_int: &dyn Fn(&str) -> bool) -> bool {
    let b = span.as_bytes();
    let word = |c: u8| c == b'_' || c.is_ascii_alphanumeric();
    let run_end = |from: usize| (from..b.len()).find(|&j| !word(b[j])).unwrap_or(b.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if word(c) {
            let j = run_end(i);
            if !c.is_ascii_digit() && !is_int(&span[i..j]) {
                return false;
            }
            i = j;
        } else if c == b'$' {
            if i > 0 && word(b[i - 1]) {
                return false;
            }
            let (name, j) = if b.get(i + 1) == Some(&b'{') {
                match span[i + 2..].find('}') {
                    Some(k) => (&span[i + 2..i + 2 + k], i + 3 + k),
                    None => return false,
                }
            } else {
                let j = run_end(i + 1);
                (&span[i + 1..j], j)
            };
            if !is_name(name, false) || !is_int(name) || b.get(j).is_some_and(|&c| word(c)) {
                return false;
            }
            i = j;
        } else if c.is_ascii_whitespace() || ARITH_PUNCT.contains(&c) {
            i += 1;
        } else {
            return false;
        }
    }
    true
}
