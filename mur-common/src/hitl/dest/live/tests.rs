use super::UNKNOWN;
use crate::hitl::dest::{Token, Word, tokenize};

fn word(written: &str) -> Word {
    match tokenize(written).as_deref() {
        Some([Token::Word(w)]) => w.clone(),
        other => panic!("{written}: not one word: {other:?}"),
    }
}

#[test]
fn text_bash_leaves_alone_is_exact() {
    for w in [
        "a",
        "'$x'",
        "'a*'",
        "\"^foo$\"",
        "foo$",
        "~/x",
        "\"a b\"",
        "'-X'D",
        "[",
        "{",
    ] {
        let w = word(w);
        assert!(w.is_exact(), "{}", w.raw);
        assert_eq!(w.judged().as_ref(), Some(&w.text));
    }
}

#[test]
fn only_the_part_before_an_expansion_is_known() {
    for (w, known) in [
        ("\"repos/$R\"", "repos/"),
        ("src/*.rs", "src/"),
        ("'a'\"$x\"", "a"),
        ("\"a${x:-y}\"", "a"),
        ("\"$HOME/x\"", "/"),
        ("\"${TMPDIR}\"", "/"),
    ] {
        assert_eq!(word(w).judged(), Some(format!("{known}{UNKNOWN}")), "{w}");
        assert!(!word(w).is_exact(), "{w}");
    }
}

#[test]
fn a_word_that_may_become_a_flag_is_not_judged() {
    for w in [
        "\"$x\"",
        "$x",
        "a$x",
        "$x''",
        "\"\"$x",
        "\"-$x\"",
        "-i\"$x\"",
        "*",
        "*.rs",
        "''*",
        "[ab]c",
        "{-a,b}",
        "\"$@\"",
        "\"${x}\"",
        "\"a\"$x",
        "$HOME",
        "\"${HOME:+-x}\"",
        "\"$HOMES\"",
    ] {
        assert_eq!(word(w).judged(), None, "{w}");
    }
}
