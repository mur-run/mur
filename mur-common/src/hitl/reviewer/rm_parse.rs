//! Operands of a single `rm` / `rmdir`, or `None`. The allowlist in §4 rule 3:
//! every word is a known flag or a literal path. Anything this cannot account
//! for (globs, variables, `~`, substitution, a second command) is `None`.

use crate::hitl::dest::{Token, segments, tokenize};

const RM_HEADS: &[&str] = &["rm", "rmdir"];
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

pub(super) fn rm_operands(cmd: &str) -> Option<Vec<String>> {
    if cmd.contains("<<") || cmd.contains('\n') {
        return None;
    }
    let toks = tokenize(cmd)?;
    if toks.iter().any(|t| matches!(t, Token::Sep)) {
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

#[cfg(test)]
mod tests {
    use super::rm_operands;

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
            "rm a; ls",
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
}
