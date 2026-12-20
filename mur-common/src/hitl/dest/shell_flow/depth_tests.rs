//! `{ …; }` and `case … esac` count as block depth in [`super::expand`] (#2974).
//!
//! A binding inside a brace group on the right of `||` may never run, so it
//! must not be taken as surely bound. These pin the depth tracking at the
//! `expand` seam itself: today a segment opening with `{` is refused later
//! by the head check, and `tokenize` refuses the `)` every `case` clause
//! needs, so the full classifier cannot show the difference.

use super::super::tokenize;
use super::expand;

/// `expand` accepts the line: every arithmetic read in it is proved.
fn proved(line: &str) -> bool {
    expand(tokenize(line).expect("tokenizes"), false).is_some()
}

#[test]
fn a_binding_inside_a_group_or_case_is_not_certain() {
    let let_through: Vec<&str> = [
        r#"true || { echo x; n=1; }; echo "${a[n]}""#,
        // M1: `n=1` sits after `echo x;`, not in the `{` segment, so these
        // exercise the depth tracking rather than the head-word check.
        r#"true || { { echo x; n=1; }; }; echo "${a[n]}""#,
        r#"while false; do { echo x; n=1; }; done; echo "${a[n]}""#,
        r#"if true; then { echo x; n=1; }; fi; echo "${a[n]}""#,
        // Not a shape `tokenize` lets through today (no `)`), but the depth
        // must not rely on that.
        r#"case x in; n=1; esac; echo "${a[n]}""#,
    ]
    .into_iter()
    .filter(|l| proved(l))
    .collect();
    assert!(
        let_through.is_empty(),
        "taken as surely bound: {let_through:#?}"
    );
}

#[test]
fn a_binding_outside_the_group_is_still_certain() {
    let refused: Vec<&str> = [
        r#"n=1; { echo x; }; echo "${a[n]}""#,
        r#"true || { echo x; }; n=1; echo "${a[n]}""#,
        r#"case x in; echo x; esac; n=1; echo "${a[n]}""#,
        r#"n=1; echo "${a[n]}""#,
    ]
    .into_iter()
    .filter(|l| !proved(l))
    .collect();
    assert!(
        refused.is_empty(),
        "refused after the group closed: {refused:#?}"
    );
}

/// Review findings I1/I2 on #2975: a segment that opens two groups at once
/// (`{ {`) must count both, and closing them must not eat an enclosing `if`.
#[test]
fn nested_groups_opened_in_one_segment_keep_their_depth() {
    let let_through: Vec<&str> = [
        // I1: `{ {` counted as one level.
        r#"true || { { echo x; }; n=1; }; echo "${a[n]}""#,
        // I2: the second `}` eats the `if` depth.
        r#"if false; then { { echo x; }; }; n=1; fi; echo "${a[n]}""#,
    ]
    .into_iter()
    .filter(|l| proved(l))
    .collect();
    assert!(
        let_through.is_empty(),
        "taken as surely bound: {let_through:#?}"
    );
}

/// Review finding I3 on #2975: a closer must only close its own opener. An
/// `esac` with no `case` open must not cancel a `{` (and vice versa).
#[test]
fn a_mismatched_closer_does_not_cancel_another_block() {
    let let_through: Vec<&str> = [
        // `esac` mid-group (not the `{` segment) reaches the unmatched path.
        r#"true || { echo x; esac; n=1; }; echo "${a[n]}""#,
        r#"if false; then echo x; }; n=1; fi; echo "${a[n]}""#,
    ]
    .into_iter()
    .filter(|l| proved(l))
    .collect();
    assert!(
        let_through.is_empty(),
        "taken as surely bound: {let_through:#?}"
    );
}

/// Review finding M2 on #2975: a quoted `{` / `}` or a `}` passed as an
/// argument is a word, not a group delimiter.
#[test]
fn quoted_or_argument_braces_are_not_delimiters() {
    let let_through: Vec<&str> = [
        // A quoted `'}'` must not close the real group around `n=1`.
        r#"true || { echo '}'; n=1; }; echo "${a[n]}""#,
        r#"true || { echo x }; n=1; }; echo "${a[n]}""#,
        // A quoted brace at a segment head is a command word, not an opener
        // or closer, so the real group still holds `n=1`.
        r#"true || { echo x; '}' y; n=1; }; echo "${a[n]}""#,
        r#"true || { echo x; "}"; n=1; }; echo "${a[n]}""#,
    ]
    .into_iter()
    .filter(|l| proved(l))
    .collect();
    assert!(
        let_through.is_empty(),
        "taken as surely bound: {let_through:#?}"
    );
    let refused: Vec<&str> = [
        // A quoted `'{'` opens nothing, so `n=1` after it is still certain.
        r#"echo '{'; n=1; echo "${a[n]}""#,
        r#"echo "{"; n=1; echo "${a[n]}""#,
        // Quoted braces at a segment head open and close nothing.
        r#"'{' x; n=1; echo "${a[n]}""#,
        r#""}" x; n=1; echo "${a[n]}""#,
        // Positive control: a balanced group whose body passes `}` as an
        // argument closes once, at its real `}`.
        r#"true || { echo x }; }; n=1; echo "${a[n]}""#,
    ]
    .into_iter()
    .filter(|l| !proved(l))
    .collect();
    assert!(refused.is_empty(), "refused: {refused:#?}");
}

/// Review finding I4 on #2975: a keyword opened inside a group (`{ if`) must
/// not make the line fail, or the tier deny-list scan loses every segment
/// already expanded before it.
#[test]
fn a_keyword_opened_inside_a_group_keeps_the_scan() {
    let line = r#"for X in push; do git "$X"; done; { if true; then echo ok; fi; }"#;
    let segs = super::expand_for_scan(tokenize(line).expect("tokenizes"));
    assert!(segs.is_some(), "scan dropped the whole line: {line}");
    for opener in [
        "if true; then",
        "while false; do",
        "until true; do",
        "for i in 1; do",
    ] {
        let closer = if opener.starts_with("if") {
            "fi"
        } else {
            "done"
        };
        let line = format!("{{ {opener} echo ok; {closer}; }}");
        assert!(
            super::expand_for_scan(tokenize(&line).expect("tokenizes")).is_some(),
            "scan refused a balanced block: {line}"
        );
    }
}
