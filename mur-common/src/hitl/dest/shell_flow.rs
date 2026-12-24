//! Shell control flow and visible variables, for [`super::classify_inner`].
//!
//! `for n in a b; do grep -c x $n; done` is a read: the loop header binds a
//! name to literal words, `do`/`done` are keywords, and the only command is a
//! `grep`. Before this pass every segment went to the head check as written,
//! so `for`, `do grep …` and `done` were three unknown heads and the whole
//! loop fell out of the read lane.
//!
//! This pass rewrites the segment list into plain simple commands:
//!
//! - Leading keywords (`do`, `then`, `else`, `elif`, `if`, `while`, `until`,
//!   `!`) are stripped; the condition of an `if`/`while` IS a command and is
//!   checked like any other. A bare `done` / `fi` is dropped.
//! - A `for NAME in WORDS` header and a `name=value` assignment bind a name to
//!   literal values and run nothing, so they are dropped — but only when the
//!   values are visible: no `$`, and no value that could start with `-` once
//!   expanded (a leading glob or dash), because a value that becomes a flag
//!   (`rg --pre=CMD`) is exactly how a read is turned into an exec.
//! - A word that is exactly `$NAME` / `${NAME}` for a bound name is replaced
//!   by each of its values, and the segment is checked once per value.
//! - A name bound to a `$(…)` marker (see `subst`) is OPAQUE: its value is
//!   output nobody saw. `"$NAME"` may then appear only as an argument to a
//!   sink that prints or compares it — `echo`, `printf` after its format,
//!   `test`, `[` — and nowhere else. A marker anywhere but the whole value of
//!   a binding refuses the command.
//!
//! Assignments and `for` loop names are accepted only for lowercase names
//! (R2f). Tool-steering environment variables (`PATH`, `GIT_EXTERNAL_DIFF`,
//! `LESSOPEN`, …) are uppercase, and a plain assignment to an
//! already-exported name changes what every later child sees.
//!
//! That rule is for the read proof only. [`expand_for_scan`] feeds the tier
//! deny-list, where refusing a name would hide its values:
//! `for X in push; do git "$X"; done` must still be seen as `git push`. There
//! an uppercase loop name is expanded like any other, and its binding segment
//! is kept in the output as well. That relaxation is the only difference
//! between the two modes, and it is limited to `for` loop names:
//! assignments stay lowercase in both, because binding `IFS=:` would make an
//! unquoted `$c` unexpandable and lower the line's tier. The raise-only
//! table in `tool_tier/pr0_raises.rs` pins the result (#2936).
//!
//! Anything else — an unbound `$X`, an unknown keyword form — is left in
//! place, where the head check refuses it. This pass can only remove words it
//! has proved run nothing; it never marks a command read on its own.

use std::collections::{HashMap, HashSet};

mod arith;
#[cfg(test)]
mod depth_tests;

use super::heredoc::has_marker;
use super::subst::{MARK, is_marker};
use super::{SepKind, Token, Word};
pub(super) use arith::expansion_may_assign;

/// Keywords that may open a simple command and are not themselves a command.
const LEADING_KEYWORDS: &[&str] = &["do", "then", "else", "elif", "if", "while", "until", "!"];

/// Keywords that run nothing and must stand alone in their segment: block
/// closers, and the two loop jumps (`break 2` is not modelled).
const STANDALONE_KEYWORDS: &[&str] = &["done", "fi", "break", "continue"];

/// Where an opaque value may go: (head, first argument index allowed). These
/// print or compare a value; none can be steered into running it.
const OPAQUE_SINKS: &[(&str, usize)] = &[("echo", 1), ("printf", 2), ("test", 1), ("[", 1)];

/// Unary `test`/`[` operators allowed beside an opaque value: `OP X`.
const TEST_UNARY_OPS: &[&str] = &["-z", "-n"];
/// Binary `test`/`[` operators allowed beside an opaque value: `X OP Y`.
const TEST_BINARY_OPS: &[&str] = &["=", "!="];

/// Heads bash runs as the `test` builtin, however the word is quoted or
/// wherever it came from.
const TEST_HEADS: &[&str] = &["test", "["];

/// More combinations than this is not a command a reviewer reads; refuse.
const MAX_EXPANSIONS: usize = 64;

/// A block whose body may run zero times, or not at all: a loop, an `if`,
/// a `{ …; }` group (after `||` / `&&`) or a `case` arm. Each closer only
/// closes its own kind, so a stray `}` cannot cancel an enclosing `if`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Block {
    Loop,
    If,
    Brace,
    Case,
}

/// The block a word opens, as a leading keyword or a segment head.
fn opens(word: &str) -> Option<Block> {
    match word {
        "while" | "until" | "for" => Some(Block::Loop),
        "if" => Some(Block::If),
        "{" => Some(Block::Brace),
        "case" => Some(Block::Case),
        _ => None,
    }
}

/// The block a segment head closes.
fn closes(word: &str) -> Option<Block> {
    match word {
        "done" => Some(Block::Loop),
        "fi" => Some(Block::If),
        "}" => Some(Block::Brace),
        "esac" => Some(Block::Case),
        _ => None,
    }
}

fn is_name(s: &str, lowercase_only: bool) -> bool {
    let mut cs = s.chars();
    cs.next().is_some_and(|c| {
        c == '_' || c.is_ascii_alphabetic() && (!lowercase_only || c.is_ascii_lowercase())
    }) && cs.all(|c| {
        c == '_'
            || c.is_ascii_digit()
            || c.is_ascii_alphabetic() && (!lowercase_only || c.is_ascii_lowercase())
    })
}

/// A value whose expansion is the literal text itself, and cannot become a flag.
///
/// A leading `[` may open a glob bracket class (`[ab]c`), but a lone `[` has
/// no closing bracket and stays one literal word under every glob option
/// (`nullglob`, `failglob` included); it is the `[` builtin's own name.
///
/// A heredoc placeholder is never part of a value: after `x=<<E` bash leaves
/// `x` empty, and `"$x"` must not then pass for a heredoc on another command.
fn visible_value(v: &str) -> bool {
    !v.contains('$') && !has_marker(v) && (v == "[" || !v.starts_with(['-', '*', '?', '[']))
}

/// `$NAME` or `${NAME}` → `NAME`.
pub(super) fn var_ref(w: &str) -> Option<&str> {
    let inner = w.strip_prefix('$')?;
    let name = inner
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(inner);
    is_name(name, false).then_some(name)
}

/// The name `w` expands as one whole value, judged on the word as written.
///
/// Only `$NAME`, `${NAME}`, `"$NAME"` and `"${NAME}"` count. Bash keeps
/// `'$t'` literal, ends the name at a quote in `"$t"x`, and word-splits the
/// unquoted part of `$t""`; each of those strips to text that looks like a
/// reference, which is why `text` alone cannot answer this.
pub(super) fn whole_ref_name(w: &Word) -> Option<&str> {
    let raw = w.raw.as_str();
    let inner = raw
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .unwrap_or(raw);
    var_ref(inner)
}

fn strip_keywords(seg: &[Word]) -> &[Word] {
    let mut s = seg;
    while let Some(first) = s.first()
        && !first.quoted
        && LEADING_KEYWORDS.contains(&first.text.as_str())
    {
        s = &s[1..];
    }
    s
}

/// The blocks a segment's head opens, in order: leading keywords and `{`
/// interleave freely (`{ if`, `if {`, `{ {`). `for` and `case` end the walk,
/// since the word after them is a name or a subject, never a keyword.
fn head_blocks(seg: &[Word]) -> Vec<Block> {
    let mut out = Vec::new();
    for w in seg {
        if w.quoted {
            break;
        }
        let t = w.text.as_str();
        if t == "{" || LEADING_KEYWORDS.contains(&t) {
            out.extend(opens(t));
        } else {
            if matches!(t, "for" | "case") {
                out.extend(opens(t));
            }
            break;
        }
    }
    out
}

/// Which names [`binding`] accepts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Names {
    /// The read proof: lowercase names only (R2f).
    Proof,
    /// The deny-list scan: any `for` loop name, so no value is hidden from
    /// it. Assignments stay lowercase.
    Scan,
}

/// A name bound to literal values.
struct Binding {
    name: String,
    vals: Vec<String>,
    /// An uppercase name the proof would refuse; only [`Names::Scan`]
    /// yields one.
    steering: bool,
}

/// What a segment binds, if it is a binding and nothing else.
fn binding(seg: &[Word], names: Names) -> Option<Binding> {
    let lowercase_only = names == Names::Proof;
    let head = seg.first()?;
    if head.quoted {
        return None;
    }
    if head.text == "for" {
        let name = seg.get(1)?;
        // R2f: lowercase only in the read proof (`Names::Scan` allows
        // uppercase, see the module docs). `for PATH in /x` changes which
        // `ls` runs; `for IFS in s` changes how words split.
        if name.quoted || !is_name(&name.text, lowercase_only) || seg.get(2)?.text != "in" {
            return None;
        }
        // The written text stands in for the value only when bash passes it
        // through unchanged: a glob, brace or tilde becomes something else.
        if seg[3..].iter().any(|w| w.bare_expansion || w.bare_tilde) {
            return None;
        }
        let vals: Vec<String> = seg[3..].iter().map(|w| w.text.clone()).collect();
        return vals.iter().all(|v| visible_value(v)).then(|| Binding {
            steering: !is_name(&name.text, true),
            name: name.text.clone(),
            vals,
        });
    }
    let assign = match (head.text.as_str(), seg.len()) {
        ("export", 2) => &seg[1],
        (_, 1) => head,
        _ => return None,
    };
    // Same rule as the loop above. A plain assignment only tilde-expands
    // (`x=a:~`); `export` is a command, so its word brace-expands as well.
    if assign.bare_tilde || (seg.len() == 2 && assign.bare_expansion) {
        return None;
    }
    let (k, v) = assign.text.split_once('=')?;
    // Lowercase only, in both modes. The scan's wider rule is for loop names:
    // binding `IFS=:` here would leave an unquoted `$c` unexpanded, and the
    // line would fall to the `Write` fallback below `main`'s tier.
    (is_name(k, true) && visible_value(v)).then(|| Binding {
        steering: false,
        name: k.to_string(),
        vals: vec![v.to_string()],
    })
}

/// Every name a word expands: `$NAME` and `${NAME…}`. Over-reports on purpose
/// (`${x:-y}` yields `x`); a false hit only refuses.
fn referenced_names(w: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = w;
    while let Some(at) = rest.find('$') {
        rest = &rest[at + 1..];
        // `${!x}` / `${#x}` still read `x`.
        let s = rest
            .strip_prefix('{')
            .map_or(rest, |s| s.trim_start_matches(['!', '#']));
        let end = s
            .find(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
            .unwrap_or(s.len());
        if end > 0 {
            out.push(&s[..end]);
        }
    }
    out
}

/// Every name any segment hands to `export`. The export attribute outlives
/// the line that set it (`export x=ok; x=$(…)` puts the output in the
/// environment), so this is collected over the whole script, in any order.
fn exported_names(segs: &[Vec<Word>]) -> HashSet<String> {
    let mut out = HashSet::new();
    for seg in segs {
        let s = strip_keywords(seg);
        if s.first().is_some_and(|h| !h.quoted && h.text == "export") {
            for w in &s[1..] {
                let name = w.text.split_once('=').map_or(w.text.as_str(), |(k, _)| k);
                out.insert(name.to_string());
            }
        }
    }
    out
}

/// Is this `test` / `[` command one of the shapes proved safe beside an
/// opaque value? `seg[0]` is the head and `head` the name bash runs for it
/// (see [`resolved_heads`]); the head is not re-checked here.
fn test_shape_ok(seg: &[Word], head: &str, opaque: &HashSet<String>) -> bool {
    let uses = |w: &Word| {
        referenced_names(&w.text)
            .iter()
            .any(|n| opaque.contains(*n))
    };
    // `test`/`[` read some operands as more than a string: `-v` names a
    // variable and expands an array index (`a[$(…)]`) in bash 4.2+. The
    // integer operators (`-eq`, `-lt`, …) take a plain integer here (bash
    // evaluates arithmetic only inside `[[ ]]`), but they are held too: the
    // rule allows the fixed string shapes rather than proving each operator.
    // An opaque value can itself *be* an operator at run time, so checking
    // literal words is not enough: beside an opaque value only the fixed
    // shapes `OP X` and `X OP Y` are accepted, with OP a literal string
    // operator, so every opaque word is an operand.
    let lit = |w: &Word, ops: &[&str]| !w.quoted && !uses(w) && ops.contains(&w.text.as_str());
    let mut args = &seg[1..];
    if head == "[" {
        match args.split_last() {
            Some((close, rest)) if !close.quoted && close.text == "]" => args = rest,
            _ => return false,
        }
    }
    // The shape is counted in written words, but `test` dispatches on the
    // number of arguments bash hands it (POSIX `test`: the 0-4 argument
    // rules; beyond four is unspecified). `test "$x" = $y` is three words
    // and, with `y='a -o -v *'`, six arguments. Quoting alone does not
    // fix the count either: `"$@"` and `"${a[@]}"` expand to any number
    // of arguments, and `"${y@P}"` runs code while expanding.
    //
    // So operands are allowlisted, not screened. An operand is either
    //  - a reference to an opaque name and nothing else: `$NAME` or
    //    `${NAME}` inside quotes. `Word::quoted` is set by either quote
    //    kind and adjacent quoted pieces join, so `'$x'` (the literal
    //    text) and `"$x"''` land here too; both are one argument.
    //  - a word with no `$` and no backtick. This branch leans on the
    //    tokenizer: it refuses backslashes and `$'…'` outright and marks
    //    unquoted globs and braces as `bare_expansion`. What is left can
    //    still tilde-expand (`~`, `~/a`), which yields exactly one
    //    argument and runs nothing.
    // Everything else asks. The differential test in `tests.rs` runs
    // each accepted form in a real bash and compares argument counts.
    let one = |w: &Word| {
        if w.bare_expansion {
            return false;
        }
        if uses(w) {
            return w.quoted && var_ref(&w.text).is_some_and(|n| opaque.contains(n));
        }
        !w.text.contains(['$', '`'])
    };
    match args {
        [op, a] => lit(op, TEST_UNARY_OPS) && one(a),
        [a, op, b] => lit(op, TEST_BINARY_OPS) && one(a) && one(b),
        _ => false,
    }
}

/// May this segment stand beside the opaque names? Two rules, both
/// structural, because naming the variable is not the only way to read it:
/// bash evaluates a bare name as arithmetic inside an array subscript
/// (`${y[x]}`), an offset (`${y:x}`) and `$[x]`, and a value of `a[$(cmd)]`
/// runs `cmd`. Nothing in such a word has to mention the opaque variable (it
/// can arrive through a visible one: `y=x; "${arr[y]}"`), so with any opaque
/// name in play:
///  - a word holding `$` must be exactly `$NAME` / `${NAME}` (any other
///    expansion form asks); and
///  - a use of an opaque name is only ever quoted, in a sink, at or past the
///    sink's first value position, as that whole word. `${x@P}` re-expands
///    the value as a prompt string, `${x:-$(…)}` and `${!x}` run code: all
///    refused by the first rule or the second.
///
/// `head` is the command name bash runs for `seg`, which [`resolved_heads`]
/// works out from `seg[0]`; it is checked once per possible name.
fn opaque_uses_ok(seg: &[Word], head: &str, opaque: &HashSet<String>) -> bool {
    if opaque.is_empty() {
        return true;
    }
    let sink = OPAQUE_SINKS
        .iter()
        .find(|(h, _)| head == *h)
        .map(|(_, from)| *from);
    let uses = |w: &Word| {
        referenced_names(&w.text)
            .iter()
            .any(|n| opaque.contains(*n))
    };
    // The whole word is one reference to an opaque name and nothing else.
    let whole_ref = |w: &Word| var_ref(&w.text).is_some_and(|n| opaque.contains(n));
    // `echo` and `printf` only print, so they skip the shape rules; any other
    // sink gets them by default.
    if sink.is_some() && !matches!(head, "echo" | "printf") && !test_shape_ok(seg, head, opaque) {
        return false;
    }
    seg.iter().enumerate().all(|(i, w)| {
        if w.text.contains('$') && var_ref(&w.text).is_none() {
            return false;
        }
        !uses(w)
            || (w.quoted && !w.bare_expansion && sink.is_some_and(|from| i >= from) && whole_ref(w))
    })
}

/// Every command name bash may run for `head`, before the line is expanded.
///
/// Quoting does not change which builtin runs (`'test'` is `test`), and a
/// head that is one reference to a visible binding (`$t`, `"$t"`) runs one of
/// that binding's values. An unquoted `$t` whose value would word-split or
/// glob is no sink name, so such a head is never mistaken for one: the
/// values that match a sink (`echo`, `printf`, `test`, `[`) contain no IFS
/// character, and a lone `[` is not a glob. Anything else is returned as
/// written, which names no sink and so gets the strict rules.
///
/// A line that binds `IFS` itself (`for IFS in s`) can make any unquoted
/// value split, so there the head is never resolved. Only bindings the
/// tracker records reach this check; every other way to change `IFS` on the
/// line (`declare`, `read`, `printf -v`, `unset`, a prefix `IFS=… cmd`,
/// `${IFS:=…}`) is refused before it, pinned by `ifs_binding_tests` (#2907).
fn resolved_heads(head: &Word, vars: &HashMap<String, Vec<String>>) -> Vec<String> {
    if !head.quoted && vars.contains_key("IFS") {
        return vec![head.text.clone()];
    }
    match whole_ref_name(head).and_then(|n| vars.get(n)) {
        Some(vals) if !vals.is_empty() => vals.clone(),
        _ => vec![head.text.clone()],
    }
}

/// Group tokens into simple commands, as [`super::segments`] does, marking
/// the ones that surely run in this shell: both neighbours are `;` or a line
/// end. After `&&` / `||` a command may be skipped, and each side of a `|`
/// runs in a subshell whose bindings never come back.
fn split(tokens: Vec<Token>) -> Vec<(Vec<Word>, bool)> {
    let mut out = Vec::new();
    let mut cur: Vec<Word> = Vec::new();
    // A `&&` / `||` / `|` stood since the last command ended.
    let mut after_binary = false;
    for t in tokens {
        match t {
            Token::Word(w) => cur.push(w),
            Token::Sep(k) => {
                let binary = k == SepKind::Binary;
                if cur.is_empty() {
                    after_binary |= binary;
                } else {
                    out.push((std::mem::take(&mut cur), !after_binary && !binary));
                    after_binary = binary;
                }
            }
        }
    }
    if !cur.is_empty() {
        out.push((cur, !after_binary));
    }
    out
}

/// Rewrite the tokens into simple commands, or `None` when the shape is refused.
///
/// Also returns every name bound to an opaque value. The classifier cannot
/// see what the shell INHERITS: a name already exported in the environment it
/// starts with keeps that attribute across `x=$(…)`, so the value reaches
/// every child. The runtime closes that by dropping these names from the
/// child's environment ([`super::opaque_names`]).
///
/// `in_subst` is set for the body of a `$(…)`. A body is proved apart from
/// the line that runs it, yet inherits that line's opaque names, bound before
/// or after it is written (`for …; do y=$(test …); x=$(…); done`); so a body
/// is held to the `test` shapes as if an opaque name were in play.
pub(super) fn expand(
    tokens: Vec<Token>,
    in_subst: bool,
) -> Option<(Vec<Vec<Word>>, HashSet<String>)> {
    expand_with(tokens, in_subst, Names::Proof)
}

/// [`expand`] for the tier deny-list scan, never for a read proof: an
/// uppercase `for` loop name is expanded too and its binding segment kept.
/// Assignments are still lowercase only, as in [`expand`].
pub(super) fn expand_for_scan(tokens: Vec<Token>) -> Option<Vec<Vec<Word>>> {
    expand_with(tokens, false, Names::Scan).map(|(segs, _)| segs)
}

fn expand_with(
    tokens: Vec<Token>,
    in_subst: bool,
    names: Names,
) -> Option<(Vec<Vec<Word>>, HashSet<String>)> {
    let (segs, sure_seps): (Vec<Vec<Word>>, Vec<bool>) = split(tokens).into_iter().unzip();
    let mut vars: HashMap<String, Vec<String>> = HashMap::new();
    let mut opaque: HashSet<String> = HashSet::new();
    let exported = exported_names(&segs);
    // Where each name is first bound by a segment that surely ran, in this
    // shell, before anything later on the line: see `is_int` below.
    let mut sure_at: HashMap<String, usize> = HashMap::new();
    let mut blocks: Vec<Block> = Vec::new();
    let mut body: Vec<(usize, Vec<Word>)> = Vec::new();
    for (idx, seg) in segs.iter().enumerate() {
        let s = strip_keywords(seg);
        let keywords = &seg[..seg.len() - s.len()];
        let opened = head_blocks(seg);
        let group_head = s
            .first()
            .is_some_and(|w| !w.quoted && matches!(w.text.as_str(), "{" | "case"));
        let top = blocks.is_empty() && keywords.is_empty() && !group_head && sure_seps[idx];
        // `{ {`, `{ if`, `if {`, `{ case`: every opener at the head, in order.
        blocks.extend(opened);
        if s.is_empty() {
            continue;
        }
        if !s[0].quoted
            && let Some(kind) = closes(&s[0].text)
            && blocks.pop() != Some(kind)
        {
            // A closer with nothing of its kind open is not a shape this
            // pass models. The proof refuses rather than guess which block
            // it ends; the deny-list scan keeps going, because dropping the
            // line would hide every value already expanded from it (I4).
            if names == Names::Proof {
                return None;
            }
            blocks.clear();
        }
        if STANDALONE_KEYWORDS.contains(&s[0].text.as_str()) && !s[0].quoted {
            if s.len() > 1 {
                return None; // `done <file`, `fi x` — not a shape this pass models
            }
            continue;
        }
        if let Some(Binding {
            name,
            vals,
            steering,
        }) = binding(s, names)
        {
            // A loop header never proves a value: `for n in; do …; done`
            // runs no iteration and leaves the inherited `n` in place.
            if top && s[0].text != "for" {
                sure_at.entry(name.clone()).or_insert(idx);
            }
            if steering {
                body.push((idx, s.to_vec()));
            }
            if vals.iter().any(|v| v.contains(MARK)) {
                // `x=a$(…)`: output glued to text word-splits into anything.
                if !vals.iter().all(|v| !v.contains(MARK) || is_marker(v)) {
                    return None;
                }
                // Output nobody saw must not land in the environment: no
                // `export` on this line or any other, and no uppercase name
                // (`for PATH in $(…)`).
                if s[0].text == "export" || exported.contains(&name) || !is_name(&name, true) {
                    return None;
                }
                opaque.insert(name);
            } else {
                vars.entry(name).or_default().extend(vals);
            }
            continue;
        }
        body.push((idx, s.to_vec()));
    }
    // A name that was ever opaque stays opaque, whatever else it was bound to.
    vars.retain(|n, _| !opaque.contains(n));
    // A name arithmetic may read at segment `at`: every binding on the line
    // is plain digits (a loop can run a later one first), and one of them
    // surely ran before `at`, so no inherited value is still in place
    // (`echo "${a[n]}"; n=1` reads whatever `n` the shell started with).
    //
    // `_` is never proved: bash rewrites it to the last argument of every
    // command, so `_=1; echo x; echo "${a[_]}"` reads `x`.
    let is_int_at = |at: usize, n: &str| {
        n != "_"
            && sure_at.get(n).is_some_and(|&b| b < at)
            && vars.get(n).is_some_and(|vs| {
                !vs.is_empty()
                    && vs
                        .iter()
                        .all(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()))
            })
    };
    for (at, seg) in &body {
        let is_int = |n: &str| is_int_at(*at, n);
        if seg
            .iter()
            .any(|w| w.text.contains(MARK) || expansion_may_assign(&w.text, &is_int))
            || !resolved_heads(&seg[0], &vars)
                .iter()
                .all(|h| opaque_uses_ok(seg, h, &opaque))
        {
            return None;
        }
    }

    let mut out = Vec::new();
    for (_, seg) in body {
        let mut combos: Vec<Vec<Word>> = vec![Vec::new()];
        for w in seg {
            let name = whole_ref_name(&w).filter(|n| vars.contains_key(*n));
            // An unquoted value on a line that binds `IFS` splits on
            // characters this pass does not track: `for IFS in s` turns
            // `xs-delete` into `x -delete`.
            if name.is_some() && !w.quoted && vars.contains_key("IFS") {
                return None;
            }
            let vals = name.and_then(|n| vars.get(n));
            match vals {
                Some(vals) if !vals.is_empty() => {
                    if combos.len() * vals.len() > MAX_EXPANSIONS {
                        return None;
                    }
                    combos = combos
                        .into_iter()
                        .flat_map(|c| {
                            vals.iter().map(move |v| {
                                let mut c = c.clone();
                                c.push(Word {
                                    text: v.clone(),
                                    quoted: w.quoted,
                                    bare_expansion: w.bare_expansion,
                                    bare_tilde: w.bare_tilde,
                                    // The value, not `$t`: an expanded
                                    // word must not read as a reference.
                                    raw: v.clone(),
                                });
                                c
                            })
                        })
                        .collect();
                }
                _ => combos.iter_mut().for_each(|c| c.push(w.clone())),
            }
        }
        out.extend(combos);
    }
    // Beside an opaque value `test -v 'a[x]'` evaluates `x` with no `$` on
    // the line, so every `test` / `[` bash will run is held to a proved
    // shape. `opaque_uses_ok` above already checks the written words, once
    // for each name `resolved_heads` gives for the head, but it returns at
    // once when nothing is opaque. This pass checks the expanded commands,
    // where the head and operands are the ones bash runs (`'test'`, `"["`,
    // and `t=test; $t` all land on the builtin), and it also runs for a
    // `$(…)` body with no opaque name of its own.
    //
    // Inside a `$(…)` body (`in_subst`) the shape applies even with nothing
    // opaque in sight, so `y=$(test -f README.md)` asks while
    // `test -f README.md` is a read, and `y=$(test -n a)` stays a read. This
    // is a deliberate, conservative boundary, not an oversight: the body runs
    // with the variables of the shell around it, an opaque binding can come
    // after the body in a loop, and `-v` reads an operand as a variable name
    // (expanding an array index), so "no opaque name in the body" proves
    // nothing. Pinned by `known_limitation_a_test_inside_a_substitution_is_held`;
    // narrowing it needs its own safety argument and security review (#2896).
    let is_test = |seg: &Vec<Word>| {
        seg.first()
            .is_some_and(|h| TEST_HEADS.contains(&h.text.as_str()))
    };
    // `test -v 'a[i]'` / `[ -v 'a[i]' ]` evaluates the index as arithmetic
    // in bash 4.2+: `a[IFS=1]` rebinds `IFS` and `a[$(cmd)]` runs `cmd`,
    // and no `${…}` / `$((…))` is there for `expansion_may_assign` to see.
    // Checked on the expanded words, so `t=test; v='a[n]'; $t -v "$v"` is
    // held too. Any `[` in an operand asks, not only after a literal `-v`,
    // because an operator can arrive through a value.
    if out
        .iter()
        .any(|seg| is_test(seg) && seg[1..].iter().any(|w| w.text.contains('[')))
    {
        return None;
    }
    if (in_subst || !opaque.is_empty())
        && out
            .iter()
            .any(|seg| is_test(seg) && !test_shape_ok(seg, &seg[0].text, &opaque))
    {
        return None;
    }
    Some((out, opaque))
}
