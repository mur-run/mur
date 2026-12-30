//! Operands of the `rm` / `rmdir` segments of a command, or `None`. The
//! allowlist in §4 rule 3 (rev 4): every `;` `&&` `||` `|`-separated segment is
//! either an unquoted `rm`/`rmdir` whose every word is a known flag or a
//! literal path, or an unquoted command from the closed [`INERT_HEADS`] set.
//! Every word of every segment is literal. Anything this cannot account for
//! (globs, variables, `~`, substitution, any other command) is `None`.
//!
//! Control flow is ignored on purpose: the operand set is the union across all
//! segments, assuming any segment may run. The separator kind does not change
//! the operand set; it matters only to [`well_formed`], which refuses a line
//! bash itself would reject (`;rm a`, `rm a &&`, `rm a ;; ls`) instead of
//! letting the empty runs [`segments`] drops pass as "nothing there".

use crate::hitl::dest::{SepKind, Token, Word, segments, tokenize};

const RM_HEADS: &[&str] = &["rm", "rmdir"];
/// Commands that may share a line with `rm` without leaving the allowlist.
///
/// INVARIANT: nothing here may write a file, execute another command, or
/// change shell state (cwd, variables, aliases, functions). That rules out
/// `cd`, `printf` (`printf -v PATH …`), `export`, `builtin`, `command`,
/// `exec`, `cat`, `tee`, `xargs`, `env`, `find`, and anything that can run a
/// program. A candidate must clear this invariant before it is added; the
/// list is closed, never a blocklist of known-bad heads.
const INERT_HEADS: &[&str] = &["echo", "true", "false", "pwd", "ls"];
/// Flags that change only *how* the operands are removed, never *which*.
const KNOWN_FLAGS: &[&str] = &[
    "-r",
    "-R",
    "-f",
    "-rf",
    "-fr",
    "-Rf",
    "-fR",
    "-d",
    "-v",
    "--recursive",
    "--force",
    "--dir",
    "--verbose",
];
/// A word carrying any of these is not a literal path.
const NOT_LITERAL: &[char] = &['*', '?', '[', ']', '{', '}', '~', '$', '`', '\\'];
/// The flag terminator: everything after it is an operand, even `-weird`.
const END_OF_FLAGS: &str = "--";

/// Why [`rm_operands`] gave up, for the shadow-skip `detail` (audit only;
/// nothing decides on it). Coarse on purpose: a word the parser rejected is
/// never echoed, only a command name or flag that passes [`safe_token`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseFailure {
    /// A heredoc or a newline: more than one line to account for.
    Multiline,
    /// The shared tokenizer refused: substitution, `&`, an open quote.
    Tokenize,
    /// Separators bash would reject: a leading one, two in a row, or a
    /// trailing `&&` `||` `|`.
    Syntax,
    /// A word with a glob, variable, `~`, brace or escape.
    NotLiteral,
    /// A quoted command name (`"rm"`), which can name a function or alias.
    QuotedHead,
    /// A leading `NAME=value` assignment.
    Assignment,
    /// A segment whose command is neither `rm`/`rmdir` nor inert.
    Head(String),
    /// An `rm` flag outside [`KNOWN_FLAGS`].
    RmFlag(String),
    /// An `rm` segment naming no path.
    NoOperand,
    /// Every segment was inert: nothing is removed.
    NoRm,
}

/// Longest command name or flag echoed into a detail.
const DETAIL_TOKEN_MAX: usize = 32;
/// Stands in for a token that is too long or carries other characters.
const DETAIL_OTHER: &str = "other";

impl ParseFailure {
    /// The stable detail code, e.g. `segment_head:cd`. A new code is not a
    /// breaking change: the note stores it as a plain string.
    pub fn code(&self) -> String {
        match self {
            Self::Multiline => "multiline".into(),
            Self::Tokenize => "tokenize".into(),
            Self::Syntax => "syntax".into(),
            Self::NotLiteral => "not_literal".into(),
            Self::QuotedHead => "quoted_head".into(),
            Self::Assignment => "assignment".into(),
            Self::Head(h) => match h.rsplit_once('/') {
                Some((_, base)) => format!("path_head:{}", safe_token(base)),
                None => format!("segment_head:{}", safe_token(h)),
            },
            Self::RmFlag(f) => format!("rm_flag:{}", safe_token(f)),
            Self::NoOperand => "no_operand".into(),
            Self::NoRm => "no_rm".into(),
        }
    }
}

/// `t` if it is a short run of `[A-Za-z0-9._+-]`, else [`DETAIL_OTHER`]. A
/// command name is not a secret, but a long or odd token may be a path or a
/// value, and the detail must stay a bounded vocabulary.
fn safe_token(t: &str) -> &str {
    let ok = !t.is_empty()
        && t.len() <= DETAIL_TOKEN_MAX
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'));
    if ok { t } else { DETAIL_OTHER }
}

pub(super) fn rm_operands(cmd: &str) -> Result<Vec<String>, ParseFailure> {
    use ParseFailure as F;
    if cmd.contains("<<") || cmd.contains('\n') {
        return Err(F::Multiline);
    }
    let toks: Vec<Token> = tokenize(cmd).ok_or(F::Tokenize)?;
    if !well_formed(&toks) {
        return Err(F::Syntax);
    }
    let mut paths = Vec::new();
    for words in segments(toks) {
        // `${X:=y}` in an `echo` assigns; a literal-only line cannot.
        if words
            .iter()
            .any(|w| w.text.is_empty() || w.text.contains(NOT_LITERAL))
        {
            return Err(F::NotLiteral);
        }
        let Some((head, rest)) = words.split_first() else {
            continue; // `segments` never yields an empty one
        };
        if head.quoted {
            return Err(F::QuotedHead);
        }
        let name = head.text.as_str();
        if RM_HEADS.contains(&name) {
            paths.extend(rm_args(rest)?);
        } else if name.contains('=') {
            return Err(F::Assignment);
        } else if !INERT_HEADS.contains(&name) {
            return Err(F::Head(name.to_string()));
        }
    }
    if paths.is_empty() {
        return Err(F::NoRm);
    }
    Ok(paths)
}

/// Whether every separator has a command on its left, and a trailing one is
/// `;`. Fail-closed: bash also accepts a few lines this refuses (a lone
/// `2>/dev/null` between separators), never the other way round.
fn well_formed(toks: &[Token]) -> bool {
    let mut word_since_sep = false;
    let mut last_sep = None;
    for t in toks {
        match t {
            Token::Word(_) => word_since_sep = true,
            Token::Sep(kind) => {
                if !word_since_sep {
                    return false;
                }
                word_since_sep = false;
                last_sep = Some(*kind);
            }
        }
    }
    word_since_sep || !last_sep.is_some_and(SepKind::is_binary)
}

/// The operands of one `rm` segment.
fn rm_args(rest: &[Word]) -> Result<Vec<String>, ParseFailure> {
    let mut paths = Vec::new();
    let mut end_of_flags = false;
    for w in rest {
        let t = w.text.as_str();
        if !end_of_flags && t == END_OF_FLAGS {
            end_of_flags = true;
        } else if !end_of_flags && t.starts_with('-') {
            if !KNOWN_FLAGS.contains(&t) {
                return Err(ParseFailure::RmFlag(t.to_string()));
            }
        } else {
            paths.push(t.to_string());
        }
    }
    if paths.is_empty() {
        return Err(ParseFailure::NoOperand);
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::{ParseFailure, rm_operands as parse};

    fn rm_operands(c: &str) -> Option<Vec<String>> {
        parse(c).ok()
    }

    #[test]
    fn literal_operands_only() {
        assert_eq!(
            rm_operands("rm -rf build/out"),
            Some(vec!["build/out".into()])
        );
        assert_eq!(rm_operands("rm -- -weird"), Some(vec!["-weird".into()]));
        assert_eq!(rm_operands("rmdir a b"), Some(vec!["a".into(), "b".into()]));
    }

    #[test]
    fn anything_unaccounted_for_is_none() {
        for bad in [
            "rm",
            "rm -rf",
            "rm *.o",
            "rm -rf ~/x",
            "rm $X",
            "rm -i a",
            "cd a && rm b",
            "rm a | cat",
            "xargs rm a",
            "find . -delete",
            "rm $(ls)",
            "\"rm\" a",
            "rm a\nrm b",
        ] {
            assert_eq!(rm_operands(bad), None, "{bad}");
        }
    }

    #[test]
    fn chained_segments_union_their_operands() {
        let v = |xs: &[&str]| Some(xs.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(rm_operands("rm /a/x && echo done"), v(&["/a/x"]));
        assert_eq!(rm_operands("rm a; rmdir d"), v(&["a", "d"]));
        assert_eq!(rm_operands("rm a && ls"), v(&["a"]));
        assert_eq!(rm_operands("rm a; ls"), v(&["a"]));
        assert_eq!(rm_operands("ls | rm a || true"), v(&["a"]));
        assert_eq!(rm_operands("rm a 2>/dev/null && pwd"), v(&["a"]));
    }

    #[test]
    fn a_chain_leaves_the_allowlist_on_any_unaccounted_segment() {
        for bad in [
            "echo done",
            "ls && true",
            "cd / && rm a",
            "builtin cd / && rm a",
            "command rm a",
            "PATH=/x rm a",
            "printf -v PATH /x && rm a",
            "export PATH=/x; rm a",
            "echo ${X:=y} && rm a",
            "echo $HOME && rm a",
            "rm a & ls",
            "rm a |& cat",
            "rm a && git reset --hard",
            "rm a && ls > f",
            "rm a || exec sh",
            "rm a && \"echo\" b",
            "rm a && rm",
            "rm a && rm -i b",
            "rm a && sh -c x",
        ] {
            assert_eq!(rm_operands(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_failure_names_what_stopped_the_parse() {
        let code = |c: &str| parse(c).unwrap_err().code();
        assert_eq!(code("cd / && rm a"), "segment_head:cd");
        assert_eq!(code("rm a && git reset --hard"), "segment_head:git");
        assert_eq!(code("/bin/rm a"), "path_head:rm");
        assert_eq!(code("PATH=/x rm a"), "assignment");
        assert_eq!(code("rm -i a"), "rm_flag:-i");
        assert_eq!(code("rm -rf"), "no_operand");
        assert_eq!(code("echo done"), "no_rm");
        assert_eq!(code("rm $X"), "not_literal");
        assert_eq!(code("\"rm\" a"), "quoted_head");
        assert_eq!(code("rm $(ls)"), "tokenize");
        assert_eq!(code("rm a & ls"), "tokenize");
        assert_eq!(code("rm a\nrm b"), "multiline");
    }

    /// origin/main's `rm_operands` (before this change), verbatim: the
    /// oracle for "eligibility is unchanged; only the detail is new".
    fn main_rm_operands(cmd: &str) -> Option<Vec<String>> {
        use super::{END_OF_FLAGS, KNOWN_FLAGS, NOT_LITERAL, RM_HEADS};
        use crate::hitl::dest::{Token, segments, tokenize};
        if cmd.contains("<<") || cmd.contains('\n') {
            return None;
        }
        let toks = tokenize(cmd)?;
        if toks.iter().any(|t| matches!(t, Token::Sep(_))) {
            return None;
        }
        let mut segs = segments(toks);
        if segs.len() != 1 {
            return None;
        }
        let words = segs.pop()?;
        let (head, rest) = words.split_first()?;
        if head.quoted || !RM_HEADS.contains(&head.text.as_str()) {
            return None;
        }
        let mut paths = Vec::new();
        let mut end_of_flags = false;
        for w in rest {
            let t = w.text.as_str();
            if !end_of_flags && t == END_OF_FLAGS {
                end_of_flags = true;
            } else if !end_of_flags && t.starts_with('-') {
                if !KNOWN_FLAGS.contains(&t) {
                    return None;
                }
            } else if t.is_empty() || t.contains(NOT_LITERAL) {
                return None;
            } else {
                paths.push(t.to_string());
            }
        }
        (!paths.is_empty()).then_some(paths)
    }

    /// Cases main's parser saw; every one main accepted must still pass
    /// with the same operands. Rev 4 only ever widens.
    const PARITY: &[&str] = &[
        "rm a",
        "rm -rf build/out",
        "rm -- -weird",
        "rmdir a b",
        "rm a;",
        "rm a ;",
        ";rm a",
        "rm a &&",
        "rm a ||",
        "rm a |",
        "rm a ;; ls",
        "rm a; ; ls",
        "rm a && && ls",
        "rm a; ls;",
        "rm a && true",
        "&& rm a",
        "",
        "   ",
        ";",
        "rm",
        "rm --",
        "rm -rf",
        "rm -i a",
        "rm a; ls",
        "rm a; rmdir d",
        "rm a && echo done",
        "ls foo && rm -rf foo",
        "cd / && rm a",
        "/bin/rm a",
        "PATH=/x rm a",
        "\"rm\" a",
        "rm $X",
        "rm *.o",
        "rm $(ls)",
        "rm a & ls",
        "rm a\nrm b",
        "rm '' a",
        "rm 'a b'",
    ];

    /// The lines in [`PARITY`] that rev 4 lets through and main refused. A
    /// sample, not a proof of the whole widening: [`generated_chains`] covers
    /// separator placement exhaustively over a small vocabulary.
    const WIDENED: &[&str] = &[
        "rm a;",
        "rm a ;",
        "rm a; ls;",
        "rm a && true",
        "rm a; ls",
        "rm a; rmdir d",
        "rm a && echo done",
        "ls foo && rm -rf foo",
    ];

    #[test]
    fn rev4_only_widens_main() {
        for c in PARITY {
            let (old, new) = (main_rm_operands(c), rm_operands(c));
            if old.is_some() {
                assert_eq!(new, old, "{c:?}: main accepted it");
            } else {
                assert_eq!(new.is_some(), WIDENED.contains(c), "{c:?}: {new:?}");
            }
        }
    }

    #[test]
    fn a_line_bash_would_refuse_is_refused() {
        for c in [
            ";rm a",
            "&& rm a",
            "| rm a",
            "rm a &&",
            "rm a ||",
            "rm a |",
            "rm a ;; ls",
            "rm a; ; ls",
            "rm a && && ls",
            "rm a | ; ls",
        ] {
            assert_eq!(parse(c).unwrap_err().code(), "syntax", "{c:?}");
        }
        // A trailing `;` is well-formed bash and stays accepted.
        assert_eq!(rm_operands("rm a; ls;"), Some(vec!["a".into()]));
    }

    /// One simple command in [`generated_chains`]: its text, whether its head
    /// is in the allowlist, and the operands it removes.
    const VOCAB: &[(&str, bool, &[&str])] = &[
        ("rm a", true, &["a"]),
        ("rm -rf b", true, &["b"]),
        ("ls", true, &[]),
        ("echo x", true, &[]),
        ("cd /", false, &[]),
    ];
    /// Stands for a missing command between separators (`;;`, `&& &&`).
    const GAP: usize = VOCAB.len();
    const SEPS: &[&str] = &[";", " ; ", " && ", "||", " | "];
    const LEADS: &[&str] = &["", ";", "&& "];
    const TRAILS: &[&str] = &["", ";", " &&", "|"];

    /// Every line of up to three commands (or gaps) over [`VOCAB`] and
    /// [`SEPS`], with each lead and trail. The expected verdict is built from
    /// the structure, not from the parser: accepted iff there is no lead, no
    /// gap, the trail is empty or `;`, every command is allowed, and one
    /// removes something. Returns each line with that expectation.
    fn generated_chains() -> Vec<(String, Option<Vec<String>>)> {
        let mut out = Vec::new();
        // A gap last is just a trail (`rm a ; ` = `rm a;`); [`TRAILS`] has those.
        let bodies = (1..=MAX_CHAIN)
            .flat_map(|n| choices(n, GAP + 1))
            .filter(|b| b.last() != Some(&GAP));
        for body in bodies {
            for seps in choices(body.len() - 1, SEPS.len()) {
                for (li, lead) in LEADS.iter().enumerate() {
                    for (ti, trail) in TRAILS.iter().enumerate() {
                        let mut line = lead.to_string();
                        for (k, &s) in body.iter().enumerate() {
                            if k > 0 {
                                line.push_str(SEPS[seps[k - 1]]);
                            }
                            if s != GAP {
                                line.push_str(VOCAB[s].0);
                            }
                        }
                        line.push_str(trail);
                        let shape_ok = li == 0 && ti <= 1 && !body.contains(&GAP);
                        let allowed = body.iter().all(|&s| s == GAP || VOCAB[s].1);
                        let ops: Vec<String> = body
                            .iter()
                            .filter(|&&s| s != GAP)
                            .flat_map(|&s| VOCAB[s].2.iter().map(|p| p.to_string()))
                            .collect();
                        let want = (shape_ok && allowed && !ops.is_empty()).then_some(ops);
                        out.push((line, want));
                    }
                }
            }
        }
        out
    }

    const MAX_CHAIN: usize = 3;

    /// Every length-`n` sequence over `0..k`.
    fn choices(n: usize, k: usize) -> Vec<Vec<usize>> {
        (0..n).fold(vec![vec![]], |acc, _| {
            acc.iter()
                .flat_map(|p| (0..k).map(move |s| [p.as_slice(), &[s]].concat()))
                .collect()
        })
    }

    #[test]
    fn generated_chains_match_their_structure() {
        let cases = generated_chains();
        assert!(cases.len() > 10_000, "generator shrank: {}", cases.len());
        for (line, want) in &cases {
            assert_eq!(&rm_operands(line), want, "{line:?}");
            if let Some(old) = main_rm_operands(line) {
                assert_eq!(rm_operands(line), Some(old), "{line:?}: main accepted it");
            }
        }
    }

    /// The safety claim itself, checked against the real shell where one
    /// exists: nothing rev 4 accepts is a line bash refuses to parse.
    #[test]
    fn every_accepted_line_parses_in_bash() {
        use std::process::Command;
        // A usable bash must actually run, not merely spawn: on Windows the
        // `bash` found first can be the WSL launcher, which exits at once.
        //
        // Where no usable bash is found this test returns early, and nextest
        // still reports it as PASS, not SKIP. In practice the windows-latest
        // CI job takes this path (it finishes in ~0.1s, too fast to even
        // generate the chains), so `bash -n` is verified on Linux and macOS
        // only. That is deliberate: whether bash accepts a line is a property
        // of bash, not of the OS. The structural test above runs everywhere.
        let usable = Command::new("bash")
            .args(["-c", "echo ok"])
            .output()
            .is_ok_and(|o| o.status.success() && o.stdout.starts_with(b"ok"));
        if !usable {
            return; // no usable bash here; the structural test still holds
        }
        let mut accepted: Vec<String> = generated_chains()
            .into_iter()
            .map(|(line, _)| line)
            .filter(|line| rm_operands(line).is_some())
            .collect();
        accepted.extend(
            PARITY
                .iter()
                .filter(|c| rm_operands(c).is_some())
                .map(|c| c.to_string()),
        );
        assert!(!accepted.is_empty());
        // One `bash -n` over every line, each in its own `{ …\n}` group so a
        // trailing `&&` cannot borrow the next line: it hits the `}` instead.
        let script: String = accepted.iter().map(|l| format!("{{ {l}\n}}\n")).collect();
        let out = bash_check(&script);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // And the wrapper does catch what it must: a rejected shape fails.
        assert!(!bash_check("{ rm a &&\n}\n").status.success());
    }

    /// `bash -n` over a script fed on stdin, not `-c`: the generated script
    /// outgrows Windows' ~32K command-line limit (os error 206).
    fn bash_check(script: &str) -> std::process::Output {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new("bash")
            .arg("-n")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A write error (bash quit early) is not the verdict: the exit status
        // and stderr below are, and the caller's assert prints them.
        let _ = child.stdin.take().unwrap().write_all(script.as_bytes());
        child.wait_with_output().unwrap()
    }

    #[test]
    fn nothing_to_remove_is_refused() {
        for c in ["", "   ", ";", "ls", "echo done && true"] {
            assert!(parse(c).is_err(), "{c:?}");
        }
    }

    #[test]
    fn a_detail_never_echoes_an_odd_or_long_token() {
        let long = "x".repeat(super::DETAIL_TOKEN_MAX + 1);
        assert_eq!(ParseFailure::Head(long).code(), "segment_head:other");
        assert_eq!(
            ParseFailure::Head("a:b".into()).code(),
            "segment_head:other"
        );
        assert_eq!(
            ParseFailure::RmFlag("--x=/home/me".into()).code(),
            "rm_flag:other"
        );
        assert_eq!(ParseFailure::Head("/a/b/".into()).code(), "path_head:other");
    }
}
