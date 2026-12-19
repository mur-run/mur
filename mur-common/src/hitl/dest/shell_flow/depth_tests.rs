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
        r#"true || { { n=1; }; }; echo "${a[n]}""#,
        r#"{ n=1; }; echo "${a[n]}""#,
        r#"if true; then { n=1; }; fi; echo "${a[n]}""#,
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
