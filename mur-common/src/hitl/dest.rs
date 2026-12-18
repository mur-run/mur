//! Destination-scoped read-only classification of a `bash` command.
//!
//! ## Why this exists
//!
//! The session grant is keyed on the TOOL NAME (`session_tool_allow`), and the
//! ceiling that bounds it (`tier_may_be_granted`) stops at `Write`. Together
//! those two facts make "don't ask again for `bash`" a lie for the one workflow
//! that needs it most: remote diagnosis. Every `ssh host tail -n 120 log`
//! classifies as `NetworkEgress`, `tier_may_be_granted` returns false, the
//! session grant is never consulted, and the operator is asked again — with no
//! feedback explaining why the answer they already gave did not stick.
//!
//! The grant was also the wrong SHAPE. `bash` is not a blast radius; a host is.
//! "I trust reading on `karajan@people.example.edu`" is a sentence an operator
//! can actually mean, and can actually audit. "I trust `bash`" is not.
//!
//! So a grant here is keyed on a DESTINATION plus a read-only proof:
//!
//! ```text
//! ssh:karajan@people.example.edu:ro     ← reads on that host, this session
//! local:ro                              ← reads on this machine, this session
//! ```
//!
//! Nothing that writes is ever grantable, at either end. A write still asks
//! every time, which is the whole reason the read grant can be this wide.
//!
//! ## What is proved, and what is not
//!
//! Same posture as [`super::bash_class`]: this is a deny-list over command
//! heads wrapped in a quote-aware parser, and a deny-list is only as good as
//! its last audit. Every uncertainty returns `None` (→ an ordinary prompt).
//! In particular:
//!
//! - **Unknown head ⇒ not read-only.** Never the other way round.
//! - **Substitution: visible command, opaque value.** A backtick, a `$(…)`
//!   inside double quotes, or a nested one ends the classification. A bare
//!   `$(…)` is proved only when its body is itself a local read, and only in
//!   `NAME=$(…)` / `for NAME in $(…)`; the bound name is then opaque. See
//!   `subst` and `shell_flow`.
//! - **Redirection is fatal.** `>`, `>>` and `<` all mean bytes move somewhere
//!   this parser is not modelling. Heredocs are the one exception, because
//!   they are parsed (below) rather than guessed at.
//! - **One hop only.** An `ssh` inside an `ssh` payload is a second
//!   destination; the human named one. Two hops ⇒ `None`.
//! - **One destination per command.** `ssh a … && ssh b …` is not grantable
//!   under either host's key.
//!
//! ## Heredocs, recursively
//!
//! The command that provoked this module looks like:
//!
//! ```text
//! ssh -o BatchMode=yes user@host 'sh -s' <<'REMOTE'
//! cd /srv/app || exit 1
//! echo --TAIL--; tail -n 120 storage/logs/app.log
//! REMOTE
//! ```
//!
//! The interesting half is inside the heredoc, so a parser that stops at the
//! `<<` has classified nothing. [`strip_heredocs`] lifts each body out and
//! leaves a placeholder token in its place, which keeps the body bound to the
//! exact segment that redirected it. Each body is then classified by the same
//! entry point that classified the outer line — so a heredoc inside a heredoc
//! is handled by construction, not by a second code path.
//!
//! A heredoc whose tag is UNQUOTED (`<<EOF`, not `<<'EOF'`) is expanded by the
//! local shell before it is sent. If such a body contains `$` or a backtick,
//! the expansion is local execution this parser cannot see, and the whole
//! command is refused.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fmt;

use super::bash_class;

mod shell_flow;
mod subst;

/// Where a command's effects land.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Destination {
    /// This machine.
    Local,
    /// One `ssh` hop, stored as the operator wrote it (`[user@]host`),
    /// lowercased so `Host` and `host` cannot buy two separate grants.
    Remote(String),
}

impl fmt::Display for Destination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local => f.write_str("this machine"),
            Self::Remote(h) => f.write_str(h),
        }
    }
}

/// A grantable scope: one destination, proved read-only there.
///
/// Constructed ONLY by [`classify`], and only when the proof succeeded — there
/// is deliberately no way to build a writing scope, because a writing scope is
/// not a thing a session grant may hold.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Scope {
    pub dest: Destination,
}

impl Scope {
    /// The session-grant key. Carries `:ro` even though every scope is
    /// read-only today, so that a future writing scope cannot silently inherit
    /// a key an operator granted for reads.
    pub fn key(&self) -> String {
        match &self.dest {
            Destination::Local => "local:ro".to_string(),
            Destination::Remote(h) => format!("ssh:{h}:ro"),
        }
    }

    /// The menu-row wording. Says the destination and the limit, because a
    /// grant an operator cannot restate is a grant they cannot audit.
    pub fn label(&self) -> String {
        match &self.dest {
            Destination::Local => {
                "Yes, and don't ask again for read-only commands on this machine this session"
                    .to_string()
            }
            Destination::Remote(h) => {
                format!("Yes, and don't ask again for read-only commands on `{h}` this session")
            }
        }
    }
}

/// Heads that read, on top of [`bash_class`]'s audited list, and that a remote
/// diagnosis session cannot do without.
///
/// DELIBERATELY ABSENT — do not add without reading why:
///   `sed`  — `-i` edits in place and a `w` command writes a file; telling
///            those apart from `/warn/p` needs a sed parser, not a guard.
///   `sort` — `-o FILE` overwrites (already noted in `bash_class`).
///   `env`  — execs its argv, so it is arbitrary execution wearing a read's
///            clothes (already noted in `bash_class`).
///   `php`/`python`/`perl` — arbitrary programs. `php artisan tinker` is the
///            exact call this module must keep asking about.
const EXTRA_READONLY_HEADS: &[&str] = &[
    // `exit` and `cd` change the shell's own state, not any bytes — and both
    // are unavoidable in a remote script (`cd /srv/app || exit 1`).
    "cd", "exit", "test", "[", "ps", "uptime", "free", "id", "groups", "vmstat", "iostat", "lsof",
    "netstat", "ss", "last",
];

/// `awk` reads UNLESS its program writes. `print > "f"`, `printf >> "f"` and
/// `system("…")` all escape, and all of them need a character this test can
/// look for. Checked against the WHOLE segment, so a redirect hidden inside
/// the quoted program is still seen.
const AWK_WRITE_MARKERS: &[&str] = &["system(", ">", "close(", "|&", "ENVIRON["];

/// One parsed token. `quoted` records whether the operator wrapped it, which
/// is what distinguishes `ssh host 'cd /x && tail f'` (one remote payload)
/// from `ssh host cd /x && tail f` (a local `tail` after the hop).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Word {
    pub text: String,
    pub quoted: bool,
    /// Some `$`, `*`, `?`, `[` or `{` stood outside every quote: bash may
    /// word-split, glob or brace-expand this word into any number of
    /// arguments. `quoted` alone cannot tell `"$x"` (one argument) from
    /// `$x''` (split and globbed), since both strip to the text `$x`.
    pub bare_expansion: bool,
    /// A `~` stood outside every quote. Bash replaces it at the start of a
    /// word and after `=` or `:` in an assignment-shaped one, so the written
    /// text is not the value. Any position counts: over-reporting only asks.
    pub bare_tilde: bool,
    /// The word as written, quotes included. `text` cannot tell `'$t'`
    /// (literal), `"$t"` (one value) or `$t""` (split by IFS) apart; only
    /// the source says which of them bash expands, and how.
    pub raw: String,
}

/// Unquoted bytes that let one written word become several arguments.
const BARE_EXPANSION_CHARS: &[char] = &['$', '*', '?', '[', '{'];

/// What a tokenizer pass produced: words and the operators between them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token {
    Word(Word),
    /// A separator that ends one simple command: `;` `&&` `||` `|` or newline.
    Sep(SepKind),
}

/// Which separator a [`Token::Sep`] was. Most callers only split on it; the
/// kind matters to one that must tell a well-formed line from one bash would
/// refuse (`rm a;` runs, `rm a &&` is a syntax error).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SepKind {
    /// `;` or a newline: a command may end on it.
    Semi,
    /// `&&`, `||`, `|`: needs a command on its right.
    Binary,
}

/// Placeholder left in the line where a heredoc body was lifted out. Uses
/// control characters so no real command can collide with it.
fn heredoc_marker(i: usize) -> String {
    format!("\u{1}HEREDOC{i}\u{1}")
}

/// A heredoc body lifted out of a command line.
struct Heredoc {
    body: String,
    /// `<<'TAG'` / `<<"TAG"` — the body is sent literally. An unquoted tag is
    /// expanded locally first, which is a different (and more dangerous) thing.
    tag_quoted: bool,
}

/// Lift every heredoc body out of `cmd`, leaving a placeholder word where the
/// `<<TAG` operator stood.
///
/// The placeholder matters: it keeps each body attached to the segment that
/// redirected it, so `a <<X` and `b <<Y` cannot have their bodies swapped by a
/// later pass. Returns `None` if a heredoc is opened and never terminated —
/// an unterminated body is content this parser never sees.
fn strip_heredocs(cmd: &str) -> Option<(String, Vec<Heredoc>)> {
    let mut line = String::new();
    let mut docs: Vec<Heredoc> = Vec::new();
    let mut rest = cmd.to_string();
    loop {
        let Some(pos) = find_heredoc_op(&rest) else {
            line.push_str(&rest);
            return Some((line, docs));
        };
        line.push_str(&rest[..pos]);
        // Past the `<<`, and past a `-` (tab-stripping form).
        let after = &rest[pos + 2..];
        let after = after.strip_prefix('-').unwrap_or(after);
        let after = after.trim_start_matches(' ');
        let (tag, tag_quoted, consumed) = read_heredoc_tag(after)?;
        let body_start = &after[consumed..];
        // The body begins on the NEXT line.
        let nl = body_start.find('\n')?;
        let (head_tail, body_and_rest) = body_start.split_at(nl + 1);
        let (body, remainder) = split_at_tag(body_and_rest, &tag)?;
        line.push_str(&heredoc_marker(docs.len()));
        line.push_str(head_tail);
        docs.push(Heredoc { body, tag_quoted });
        rest = remainder;
    }
}

/// Byte offset of the next `<<` that is a heredoc operator — outside quotes,
/// and not the `<<<` here-string (whose word is data, not a body).
fn find_heredoc_op(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < b.len() {
        let c = b[i];
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => {
                if c == b'\'' || c == b'"' {
                    quote = Some(c);
                } else if c == b'<' && b.get(i + 1) == Some(&b'<') {
                    if b.get(i + 2) == Some(&b'<') {
                        return None; // here-string: not a body, refuse later
                    }
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

/// Read the heredoc tag at the start of `s`. Returns the tag, whether it was
/// quoted, and how many bytes it occupied.
fn read_heredoc_tag(s: &str) -> Option<(String, bool, usize)> {
    let b = s.as_bytes();
    let first = *b.first()?;
    if first == b'\'' || first == b'"' {
        let end = s[1..].find(first as char)? + 1;
        return Some((s[1..end].to_string(), true, end + 1));
    }
    let end = s
        .find(|c: char| c.is_whitespace() || c == ';' || c == '&' || c == '|')
        .unwrap_or(s.len());
    if end == 0 {
        return None;
    }
    Some((s[..end].to_string(), false, end))
}

/// Split a heredoc body at its terminator line. The terminator is a line that
/// is exactly the tag (after trimming, which covers the `<<-` form).
fn split_at_tag(s: &str, tag: &str) -> Option<(String, String)> {
    let mut offset = 0usize;
    for line in s.split_inclusive('\n') {
        if line.trim() == tag {
            let body = s[..offset].to_string();
            let rest = s[offset + line.len()..].to_string();
            return Some((body, rest));
        }
        offset += line.len();
    }
    None
}

/// Tokenize one heredoc-free command line.
///
/// Returns `None` the moment it sees something whose behaviour it cannot
/// model: command substitution, any redirection, a background `&`, or a
/// subshell. Each of those is a place where bytes or control go somewhere the
/// segment list does not describe.
pub fn tokenize(line: &str) -> Option<Vec<Token>> {
    let mut out: Vec<Token> = Vec::new();
    let mut cur = String::new();
    let mut cur_quoted = false;
    let mut cur_bare = false;
    let mut cur_tilde = false;
    let mut cur_raw = String::new();
    let mut have_cur = false;
    let b: Vec<char> = line.chars().collect();
    let mut i = 0usize;

    macro_rules! flush {
        () => {
            if have_cur {
                out.push(Token::Word(Word {
                    text: std::mem::take(&mut cur),
                    quoted: cur_quoted,
                    bare_expansion: cur_bare,
                    bare_tilde: cur_tilde,
                    raw: std::mem::take(&mut cur_raw),
                }));
                #[allow(unused_assignments)]
                {
                    cur_quoted = false;
                    cur_bare = false;
                    cur_tilde = false;
                    have_cur = false;
                }
            }
        };
    }

    while i < b.len() {
        let c = b[i];
        match c {
            '\'' => {
                let end = b[i + 1..].iter().position(|&x| x == '\'')? + i + 1;
                cur.push_str(&b[i + 1..end].iter().collect::<String>());
                cur_raw.extend(&b[i..=end]);
                cur_quoted = true;
                have_cur = true;
                i = end + 1;
            }
            '"' => {
                let end = b[i + 1..].iter().position(|&x| x == '"')? + i + 1;
                let inner: String = b[i + 1..end].iter().collect();
                // A double-quoted string still expands `$(…)` and backticks.
                // A backslash can escape the closing `"`, so the end found
                // above may not be where bash ends the string.
                if inner.contains('`') || inner.contains("$(") || inner.contains('\\') {
                    return None;
                }
                cur.push_str(&inner);
                cur_raw.extend(&b[i..=end]);
                cur_quoted = true;
                have_cur = true;
                i = end + 1;
            }
            // Substitution: the output is a command we cannot see.
            '`' => return None,
            '$' if b.get(i + 1) == Some(&'(') => return None,
            // Bash reads these quotes differently from the two arms above:
            // `#` at the start of a word comments out the rest of the line
            // (so a quote after it opens nothing), `\` makes the next byte
            // literal, and `$'…'` / `$"…"` are their own quoting forms. Any
            // of them can end bash's string where this loop thinks one
            // begins, and the line in between runs as a command.
            '#' if !have_cur => return None,
            '\\' => return None,
            '$' if matches!(b.get(i + 1), Some('\'' | '"')) => return None,
            // #1878: `2>/dev/null`, `>/dev/null`, `2>&1` only discard or join
            // the command's own streams; they cannot write a file. Skip them
            // whole. Every other redirect is still refused below.
            '>' | '1' | '2' if !have_cur => match harmless_redirect_len(&b[i..]) {
                Some(n) => i += n,
                None if c == '>' => return None,
                None => {
                    cur.push(c);
                    cur_raw.push(c);
                    have_cur = true;
                    i += 1;
                }
            },
            // Redirection of any kind (heredocs were lifted out already).
            '>' | '<' => return None,
            // Subshells and process substitution.
            '(' | ')' => return None,
            ';' | '\n' => {
                flush!();
                out.push(Token::Sep(SepKind::Semi));
                i += 1;
            }
            '&' => {
                if b.get(i + 1) == Some(&'&') {
                    flush!();
                    out.push(Token::Sep(SepKind::Binary));
                    i += 2;
                } else {
                    return None; // background: the command outlives the gate
                }
            }
            '|' => {
                flush!();
                out.push(Token::Sep(SepKind::Binary));
                i += if b.get(i + 1) == Some(&'|') { 2 } else { 1 };
            }
            c if c.is_whitespace() => {
                flush!();
                i += 1;
            }
            c => {
                cur.push(c);
                cur_raw.push(c);
                cur_bare |= BARE_EXPANSION_CHARS.contains(&c);
                cur_tilde |= c == '~';
                have_cur = true;
                i += 1;
            }
        }
    }
    flush!();
    Some(out)
}

/// Length of a stream-discard/join redirect at the start of `rest`, or `None`.
///
/// Accepts exactly `[1|2]>/dev/null` and `[1|2]>&[1|2]`, optionally with
/// spaces after `>` before `/dev/null`, and only when followed by whitespace,
/// an operator, or the end of the line — so `2>/dev/nullx`, `2>/dev/null/x`
/// and `2>'/dev/null'` stay unparseable. `&>` and `>&-` never match.
fn harmless_redirect_len(rest: &[char]) -> Option<usize> {
    let mut i = usize::from(matches!(rest.first(), Some('1' | '2')));
    if rest.get(i) != Some(&'>') {
        return None;
    }
    i += 1;
    let tail_ok = |j: usize| {
        rest.get(j)
            .is_none_or(|c| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '\n'))
    };
    if rest.get(i) == Some(&'&') {
        return (matches!(rest.get(i + 1), Some('1' | '2')) && tail_ok(i + 2)).then_some(i + 2);
    }
    while rest.get(i).is_some_and(|c| *c == ' ') {
        i += 1;
    }
    let target: Vec<char> = DEV_NULL.chars().collect();
    let end = i + target.len();
    (rest.get(i..end) == Some(&target[..]) && tail_ok(end)).then_some(end)
}

/// The only file a redirect may name and still leave a read a read.
const DEV_NULL: &str = "/dev/null";

/// Group tokens into simple commands, dropping empty runs (`a ;; b`).
pub fn segments(tokens: Vec<Token>) -> Vec<Vec<Word>> {
    let mut out: Vec<Vec<Word>> = Vec::new();
    let mut cur: Vec<Word> = Vec::new();
    for t in tokens {
        match t {
            Token::Sep(_) => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            Token::Word(w) => cur.push(w),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// `ssh` flags that consume the NEXT argument, so the target host is not
/// mistaken for an option's value.
const SSH_FLAGS_WITH_VALUE: &[&str] = &[
    "-o", "-p", "-i", "-l", "-F", "-c", "-m", "-b", "-D", "-L", "-R", "-W", "-J", "-Q", "-E", "-S",
];

/// Conversion characters a `printf` format may use and still only print.
/// An allowlist, not a denylist: `%n` assigns a variable, and any conversion
/// not listed here (including `%(...)T` and ones a future shell adds) asks.
const PRINTF_PRINT_CONVERSIONS: &[char] = &[
    'd', 'i', 'o', 'u', 'x', 'X', 'f', 'F', 'e', 'E', 'g', 'G', 'a', 'A', 'c', 's', 'b', 'q', '%',
];

/// Could a `printf` format do anything besides print? Walks it the way
/// `printf` does: flags / width / precision / length sit between `%` and the
/// conversion character, which must be in [`PRINTF_PRINT_CONVERSIONS`]
/// (`%%` is a literal). A dangling `%` or unknown conversion counts as a write.
fn printf_format_writes(fmt: &str) -> bool {
    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            continue;
        }
        let conv = chars.by_ref().find(|c| {
            !matches!(
                c,
                '-' | '+' | ' ' | '#' | '0'
                    ..='9' | '.' | '*' | '\'' | 'h' | 'l' | 'L' | 'j' | 'z' | 't'
            )
        });
        match conv {
            Some(c) if PRINTF_PRINT_CONVERSIONS.contains(&c) => {}
            _ => return true,
        }
    }
    false
}

/// Is this one simple command a read, ignoring where it runs?
pub fn segment_is_readonly(seg: &[Word]) -> bool {
    let Some(head) = seg.first() else {
        return false;
    };
    let whole = seg
        .iter()
        .map(|w| w.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    match head.text.as_str() {
        // `awk` reads unless its program writes or shells out.
        "awk" | "gawk" | "mawk" => !AWK_WRITE_MARKERS.iter().any(|m| whole.contains(m)),
        // `cd` moves the cursor, it does not touch bytes.
        "cd" => true,
        // `printf` prints, but `-v NAME` assigns a shell variable, `%n`
        // stores a byte count into the variable its argument names, and a
        // non-literal format is a value steering the output: require a
        // literal, flag-free format string with no `%n` directive. The
        // shell rewrites words before `printf` sees them: a bare glob can
        // turn into a file named `%n` or `-v`, and `${x:=v}` assigns while
        // expanding. So the format must not expand at all, and an operand
        // may only reference a plain name (`$x`, `${x}`), nothing fancier.
        // An unquoted `~` becomes `$HOME`, which may itself be `%n`; bash
        // expands it mid-word too when the word looks like `a=~`.
        "printf" => seg.get(1).is_some_and(|f| {
            !f.bare_expansion
                && !f.bare_tilde
                && !f.text.starts_with('-')
                && !f.text.contains('$')
                && !printf_format_writes(&f.text)
                && seg[2..]
                    .iter()
                    .all(|w| !w.text.contains('$') || shell_flow::var_ref(&w.text).is_some())
        }),
        other => {
            if EXTRA_READONLY_HEADS.contains(&other) {
                return true;
            }
            // Delegate to the audited list, carrying the quoting through: a
            // metacharacter inside a quoted word is data this pass already
            // unquoted, not an operator, and re-checking the re-joined text
            // would reject it.
            let words: Vec<(&str, bool)> =
                seg.iter().map(|w| (w.text.as_str(), w.quoted)).collect();
            bash_class::is_readonly_words(&words)
        }
    }
}

/// Classify a whole `bash` command into a grantable scope, or `None`.
///
/// `None` means "not grantable" and NEVER means "safe": every caller must
/// treat it as an ordinary prompt.
pub fn classify_bash(cmd: &str) -> Option<Scope> {
    classify_inner(cmd, 0, false, &RefCell::default())
}

/// Variables that make bash run code or change options before the script's
/// first line: `BASH_ENV`/`ENV` source a file, and `SHELLOPTS`/`BASHOPTS`
/// can switch on `allexport`, which would export every opaque binding. The
/// proof cannot see any of that, so a runner drops these from a proved
/// command's environment together with [`opaque_names`] — for every proved
/// command, not only one with an opaque binding: the shape rules read
/// `test`/`echo`/`printf` as the bash builtins (#2908), and a startup file
/// could redefine them. Exported `BASH_FUNC_<name>%%` functions go for the
/// same reason.
pub const SHELL_STARTUP_ENV: &[&str] = &["BASH_ENV", "ENV", "SHELLOPTS", "BASHOPTS"];

/// Names a proved `cmd` binds to `$(…)` output, which the runner must drop
/// from the child's environment before it starts.
///
/// The proof covers what the script does, not what it inherits: a name
/// already exported where bash starts keeps the attribute through `x=$(…)`,
/// so output nobody saw would reach every child as `x`. Removing the name from
/// the environment is what makes the opaque binding a shell-local variable.
/// Empty when `cmd` is not proved — a human approved that one as written.
///
/// The runner must also drop [`SHELL_STARTUP_ENV`] whenever [`classify_bash`]
/// proves `cmd`, empty or not.
pub fn opaque_names(cmd: &str) -> Vec<String> {
    let names = RefCell::default();
    match classify_inner(cmd, 0, false, &names) {
        Some(_) => names.into_inner().into_iter().collect(),
        None => Vec::new(),
    }
}

/// The text of every segment of `cmd` that is NOT proved read-only, joined by
/// `;` — what the tier deny-list should still scan.
///
/// A proved read's arguments are data: `grep -c npm f` names `npm` as a
/// search string, not a command, and must not lift the line to
/// `NetworkEgress`. Removing a segment needs the same proof
/// [`classify_bash`] uses, so nothing that can run a word as a command is
/// ever removed. `None` (substitution, redirection, a heredoc, a refused
/// loop shape) means "scan the whole command", exactly as before.
pub fn unproven_text(cmd: &str) -> Option<String> {
    if cmd.contains("<<") {
        return None;
    }
    // The scan form: an uppercase loop name the read proof refuses (R2f) is
    // still expanded here, so `for X in push; do git "$X"; done` reads as
    // `git push` to the deny-list.
    let segs = shell_flow::expand_for_scan(segments(tokenize(cmd)?))?;
    let rest: Vec<String> = segs
        .iter()
        .filter(|seg| !segment_is_readonly(seg))
        .map(|seg| {
            seg.iter()
                .map(|w| {
                    if w.quoted {
                        format!("'{}'", w.text)
                    } else {
                        w.text.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    Some(rest.join(" ; "))
}

/// `depth` counts `ssh` hops. One is the most a grant may describe, because
/// the operator named one host.
/// `in_subst` marks the body of a `$(…)`; see [`shell_flow::expand`].
fn classify_inner(
    cmd: &str,
    depth: u8,
    in_subst: bool,
    opaque: &RefCell<BTreeSet<String>>,
) -> Option<Scope> {
    if depth > 1 {
        return None;
    }
    let (line, docs) = strip_heredocs(cmd)?;
    // Each `$(…)` body must itself prove a LOCAL read (an ssh inside one is a
    // hop the operator never named); it is then replaced by an opaque marker.
    let line = subst::lift(&line, |body| {
        classify_inner(body, depth, true, opaque).is_some_and(|s| s.dest == Destination::Local)
    })?;
    // Loops, `if` blocks and literal bindings are rewritten into the plain
    // commands they run; see `shell_flow`.
    let (segs, names) = shell_flow::expand(segments(tokenize(&line)?), in_subst)?;
    if !names.is_empty() {
        // A far end's environment is not ours to clean (see `opaque_names`),
        // so an opaque binding is proved on this machine only.
        if depth > 0 {
            return None;
        }
        opaque.borrow_mut().extend(names);
    }
    if segs.is_empty() {
        return None;
    }
    let mut dest: Option<Destination> = None;

    for seg in &segs {
        let seg_dest = if seg[0].text == "ssh" {
            let (host, payload) = ssh_target_and_payload(seg, &docs)?;
            // The payload must itself be a read, at the far end. Recursing
            // through the same entry point is what makes a heredoc inside a
            // heredoc work without a second parser.
            let inner = classify_inner(&payload, depth + 1, false, opaque)?;
            if inner.dest != Destination::Local {
                return None; // a second hop; the human named one host
            }
            Destination::Remote(host)
        } else {
            if !segment_is_readonly(seg) {
                return None;
            }
            // A placeholder surviving on a non-ssh segment means a heredoc fed
            // some other command — content this pass did not classify.
            if seg.iter().any(|w| w.text.contains('\u{1}')) {
                return None;
            }
            Destination::Local
        };
        match (&dest, &seg_dest) {
            (None, _) => dest = Some(seg_dest),
            // Local setup around one remote hop keeps the remote scope.
            (Some(Destination::Local), Destination::Remote(_)) => dest = Some(seg_dest),
            (Some(Destination::Remote(_)), Destination::Local) => {}
            (Some(a), b) if a == b => {}
            // Two different hosts in one command: grantable under neither.
            _ => return None,
        }
    }
    dest.map(|dest| Scope { dest })
}

/// Pull the `[user@]host` and the remote payload out of one `ssh` segment.
///
/// The payload is whatever follows the target: either arguments (`ssh h tail
/// -n 5 f`), a single quoted script (`ssh h 'a && b'`), or a heredoc fed to a
/// stdin shell (`ssh h sh -s <<'EOF'`). The three produce the same thing — a
/// string to be classified by the same rules as any other command line.
fn ssh_target_and_payload(seg: &[Word], docs: &[Heredoc]) -> Option<(String, String)> {
    let mut i = 1usize;
    while i < seg.len() {
        let t = seg[i].text.as_str();
        if SSH_FLAGS_WITH_VALUE.contains(&t) {
            i += 2;
            continue;
        }
        if t.starts_with('-') {
            i += 1;
            continue;
        }
        break;
    }
    let target = seg.get(i)?.text.to_ascii_lowercase();
    // A bare `-` or an option value that slipped through is not a host.
    if target.is_empty() || target.starts_with('-') {
        return None;
    }
    let rest = &seg[i + 1..];

    // Any heredoc placeholder in the remaining words IS the payload: the
    // command words are then just the stdin shell that consumes it.
    for w in rest {
        if let Some(body) = heredoc_for(&w.text, docs) {
            return Some((target, body?));
        }
    }
    if rest.is_empty() {
        // `ssh host` with no command is an interactive login, not a read.
        return None;
    }
    Some((
        target,
        rest.iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" "),
    ))
}

/// Resolve a placeholder word to its body. The outer `Option` is "was this a
/// placeholder at all"; the inner one is "is the body usable" — an unquoted
/// tag whose body would be expanded locally is not.
fn heredoc_for(word: &str, docs: &[Heredoc]) -> Option<Option<String>> {
    if !word.contains('\u{1}') {
        return None;
    }
    for (i, d) in docs.iter().enumerate() {
        if word.contains(&heredoc_marker(i)) {
            if !d.tag_quoted && (d.body.contains('$') || d.body.contains('`')) {
                return Some(None);
            }
            return Some(Some(d.body.clone()));
        }
    }
    Some(None)
}

#[cfg(test)]
mod bash_gate;
#[cfg(test)]
mod builtin_shadow_tests;
#[cfg(test)]
mod printf_tests;
#[cfg(test)]
mod test_shape_tests;
#[cfg(test)]
mod tests;
