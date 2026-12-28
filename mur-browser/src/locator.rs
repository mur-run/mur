//! Frozen contract for slice 3: the locator string grammar and snapshot resolution.
//!
//! A recorded `@ref` is diagnostic-only: it expires as soon as Playwright MCP
//! produces another accessibility snapshot.  Replay resolves a stable locator
//! against the current snapshot and returns its current ref.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Locator {
    Role {
        role: String,
        name: Option<String>,
    },
    TestId(String),
    Text(String),
    Label(String),
    Css(String),
    /// A locator expression Playwright built itself, without `page.`, e.g.
    /// `locator('div').filter({ hasText: 'Pear' }).getByRole('button')`.
    Playwright(String),
}

impl Locator {
    /// Parse `kind:body`. Unknown kinds are an error; a bare string with no
    /// `kind:` prefix is treated as `css:` for compatibility with
    /// `browser_generate_locator` output.
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        let s = s.trim();
        let (kind, body) = match s.split_once(':') {
            Some((k, b))
                if matches!(
                    k,
                    "role" | "testid" | "text" | "label" | "css" | "playwright"
                ) =>
            {
                (k, b)
            }
            Some((k, _)) => anyhow::bail!("unknown locator kind {k:?} in {s:?}"),
            None => ("css", s),
        };
        anyhow::ensure!(!body.is_empty(), "empty locator body in {s:?}");
        Ok(match kind {
            "role" => {
                let (role, name) = match body.split_once('[') {
                    Some((r, rest)) => {
                        let rest = rest.trim_end_matches(']');
                        let name = rest
                            .strip_prefix("name=")
                            .map(|n| n.trim_matches('"').to_string());
                        (r.to_string(), name)
                    }
                    None => (body.to_string(), None),
                };
                Locator::Role { role, name }
            }
            "testid" => Locator::TestId(body.to_string()),
            "text" => Locator::Text(body.to_string()),
            "label" => Locator::Label(body.to_string()),
            "playwright" => Locator::Playwright(body.to_string()),
            _ => Locator::Css(body.to_string()),
        })
    }

    /// Canonical string form (what gets written to `actions.yaml`).
    pub fn to_string_canonical(&self) -> String {
        match self {
            Locator::Role {
                role,
                name: Some(n),
            } => format!("role:{role}[name=\"{n}\"]"),
            Locator::Role { role, name: None } => format!("role:{role}"),
            Locator::TestId(s) => format!("testid:{s}"),
            Locator::Text(s) => format!("text:{s}"),
            Locator::Label(s) => format!("label:{s}"),
            Locator::Css(s) => format!("css:{s}"),
            Locator::Playwright(s) => format!("playwright:{s}"),
        }
    }
}

/// An accessibility-snapshot node needed by deterministic replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotNode {
    pub reference: String,
    pub role: String,
    pub name: String,
    pub text: String,
    pub test_id: Option<String>,
    pub label: Option<String>,
}

/// Parse Playwright MCP's text accessibility snapshot into addressable nodes.
///
/// The MCP emits lines such as `- button "Sign in" [ref=e12]`; indentation is
/// intentionally ignored because locator resolution is about node attributes,
/// not tree ancestry.  `testid` is not normally exposed by the snapshot, but
/// is supported when the downstream supplies `[data-testid=foo]`.
pub fn parse_snapshot(snapshot: &str) -> Vec<SnapshotNode> {
    snapshot.lines().filter_map(parse_snapshot_line).collect()
}

fn parse_snapshot_line(line: &str) -> Option<SnapshotNode> {
    let reference = extract_bracket_value(line, "ref=")?;
    let before_ref = line.split("[ref=").next()?.trim();
    let before_ref = before_ref.trim_start_matches('-').trim();
    let mut words = before_ref.split_whitespace();
    let role = words.next()?.trim_matches(':').to_string();
    if role.is_empty() {
        return None;
    }

    let name = extract_quoted(before_ref).unwrap_or_default();
    let text = if name.is_empty() {
        // Bracketed tokens (`[active]`, `[checked]`, `[level=2]`) are state
        // markers, not content. An unnamed node carries its visible text
        // inline after the attribute brackets: `- generic [ref=e1]: hello`.
        inline_content(line).unwrap_or_else(|| {
            words
                .filter(|w| !(w.starts_with('[') && w.ends_with(']')))
                .collect::<Vec<_>>()
                .join(" ")
        })
    } else {
        name.clone()
    };
    Some(SnapshotNode {
        reference,
        role,
        name,
        text,
        test_id: extract_bracket_value(line, "data-testid="),
        label: extract_bracket_value(line, "label="),
    })
}

/// Inline text after the attribute brackets, e.g. `hello` in
/// `- generic [ref=e1] [cursor=pointer]: hello`. A bare trailing `:` marks a
/// container with children, not content.
///
/// The value is a YAML scalar: Playwright double-quotes and escapes any text
/// that would otherwise be YAML-sensitive (`- paragraph [ref=e4]: "a: b [x]"`),
/// so quoted scalars are decoded back to the visible text; plain scalars are
/// taken verbatim.
fn inline_content(line: &str) -> Option<String> {
    let after_ref = line.split_once("[ref=")?.1;
    let content = after_ref.split_once("]: ")?.1.trim();
    (!content.is_empty()).then(|| decode_yaml_scalar(content))
}

/// Decode a YAML flow scalar. A double-quoted or single-quoted scalar is
/// unquoted and unescaped; anything else (a plain scalar, or a quoted one
/// that does not decode cleanly) is returned unchanged so text is never lost.
fn decode_yaml_scalar(raw: &str) -> String {
    let decoded = if let Some(inner) = strip_quotes(raw, '"') {
        decode_double_quoted(inner)
    } else if let Some(inner) = strip_quotes(raw, '\'') {
        decode_single_quoted(inner)
    } else {
        None
    };
    decoded.unwrap_or_else(|| raw.to_string())
}

fn strip_quotes(raw: &str, quote: char) -> Option<&str> {
    raw.strip_prefix(quote)?.strip_suffix(quote)
}

/// Single-quoted YAML: the only escape is `''` for a literal `'`.
fn decode_single_quoted(inner: &str) -> Option<String> {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            // A lone quote would have terminated the scalar early.
            chars.next_if_eq(&'\'')?;
        }
        out.push(c);
    }
    Some(out)
}

/// Double-quoted YAML escapes (YAML 1.2 §5.7). Returns `None` on an
/// unterminated or unknown escape, or an unescaped `"` inside the body.
fn decode_double_quoted(inner: &str) -> Option<String> {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return None,
            '\\' => {
                let decoded = match chars.next()? {
                    '0' => '\0',
                    'a' => '\x07',
                    'b' => '\x08',
                    't' | '\t' => '\t',
                    'n' => '\n',
                    'v' => '\x0b',
                    'f' => '\x0c',
                    'r' => '\r',
                    'e' => '\x1b',
                    ' ' => ' ',
                    '"' => '"',
                    '/' => '/',
                    '\\' => '\\',
                    'N' => '\u{85}',
                    '_' => '\u{a0}',
                    'L' => '\u{2028}',
                    'P' => '\u{2029}',
                    'x' => hex_char(&mut chars, 2)?,
                    'u' => hex_char(&mut chars, 4)?,
                    'U' => hex_char(&mut chars, 8)?,
                    _ => return None,
                };
                out.push(decoded);
            }
            other => out.push(other),
        }
    }
    Some(out)
}

fn hex_char(chars: &mut std::str::Chars<'_>, digits: usize) -> Option<char> {
    let hex: String = chars.by_ref().take(digits).collect();
    if hex.len() != digits {
        return None;
    }
    char::from_u32(u32::from_str_radix(&hex, 16).ok()?)
}

fn extract_bracket_value(line: &str, key: &str) -> Option<String> {
    let rest = line.split_once(key)?.1;
    let value = rest.split(']').next()?.trim();
    Some(value.trim_matches('"').to_string())
}

fn extract_quoted(s: &str) -> Option<String> {
    let start = s.find('"')? + 1;
    let rest = &s[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// Resolve a stable locator to the current Playwright ref. CSS cannot be
/// resolved from an accessibility snapshot, so replay must hand it to
/// `browser_generate_locator` instead of guessing.
pub fn resolve(locator: &Locator, snapshot: &[SnapshotNode]) -> Option<String> {
    let node = snapshot.iter().find(|node| matches(locator, node))?;
    Some(node.reference.clone())
}

/// How many snapshot nodes `locator` would match. `resolve` acts on the first
/// of them, so anything above 1 means replay may hit the wrong element.
pub fn match_count(locator: &Locator, snapshot: &[SnapshotNode]) -> usize {
    snapshot
        .iter()
        .filter(|node| matches(locator, node))
        .count()
}

fn matches(locator: &Locator, node: &SnapshotNode) -> bool {
    match locator {
        Locator::Role { role, name } => {
            node.role.eq_ignore_ascii_case(role)
                && name.as_ref().is_none_or(|name| node.name == *name)
        }
        Locator::TestId(id) => node.test_id.as_deref() == Some(id),
        Locator::Text(text) => node.text.contains(text) || node.name.contains(text),
        Locator::Label(label) => node.label.as_deref() == Some(label) || node.name == *label,
        Locator::Css(_) | Locator::Playwright(_) => false,
    }
}

/// Roles whose inline snapshot text is the field's current value.
fn holds_typed_text(role: &str) -> bool {
    matches!(role, "textbox" | "searchbox" | "combobox" | "spinbutton")
}

/// Produce stable replay candidates for a ref from the latest a11y snapshot.
/// Order is deliberate: semantic role first, then an explicit test id, label,
/// and visible text. A bare `role:generic` (no name) ranks last: it is still
/// emitted so the step stays recordable and heal keeps its role anchor. A ref
/// is never emitted because it is ephemeral.
pub fn candidates_for_ref(reference: &str, snapshot: &[SnapshotNode]) -> Vec<String> {
    let reference = reference.trim_start_matches('@');
    let Some(node) = snapshot
        .iter()
        .find(|node| node.reference.trim_start_matches('@') == reference)
    else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    if !node.role.is_empty() {
        let locator = if node.name.is_empty() {
            Locator::Role {
                role: node.role.clone(),
                name: None,
            }
        } else {
            Locator::Role {
                role: node.role.clone(),
                name: Some(node.name.clone()),
            }
        };
        candidates.push(locator.to_string_canonical());
    }
    if let Some(id) = &node.test_id {
        candidates.push(Locator::TestId(id.clone()).to_string_canonical());
    }
    if let Some(label) = &node.label {
        candidates.push(Locator::Label(label.clone()).to_string_canonical());
    }
    // An input's inline text is what was typed into it: not a stable name, and
    // possibly a password.
    let is_typed_text = node.name.is_empty() && holds_typed_text(&node.role);
    if !node.text.is_empty() && !is_typed_text {
        candidates.push(Locator::Text(node.text.clone()).to_string_canonical());
    }
    candidates.sort();
    candidates.dedup();
    // Restore the designed priority after deduplication rather than relying on
    // the lexical sort used above.
    candidates.sort_by_key(|candidate| match Locator::parse(candidate) {
        // A bare `generic` is an unnamed div/span: unique only on near-empty
        // pages and ambiguous on almost every real one, so it is a fallback.
        Ok(Locator::Role { role, name: None }) if role.eq_ignore_ascii_case("generic") => 4,
        Ok(Locator::Role { .. }) => 0,
        Ok(Locator::TestId(_)) => 1,
        Ok(Locator::Label(_)) => 2,
        Ok(Locator::Text(_)) => 3,
        _ => 5,
    });
    // `resolve` takes the first match, so a candidate that also matches another
    // node would silently act on the wrong element at replay. Keep only
    // candidates that pin exactly this node in the snapshot they came from.
    candidates.retain(|candidate| {
        Locator::parse(candidate).is_ok_and(|locator| match_count(&locator, snapshot) == 1)
    });
    candidates
}

/// SPEC §3.2 pruning rule: reject positions (`nth-child`, `.nth(1)`, …), CSS
/// `>` chains deeper than 3, and generated CSS class names (`css-`, `sc-`,
/// `_`, or `[a-z]{1,2}\d{3,}`). The other kinds are always stable.
pub fn is_stable(s: &str) -> bool {
    let Ok(l) = Locator::parse(s) else {
        return false;
    };
    let css = match l {
        Locator::Css(css) => css,
        Locator::Playwright(expr) => return !expr_picks_by_position(&expr),
        _ => return true,
    };
    if selector_picks_by_position(&css) {
        return false;
    }
    if css.matches('>').count() > 3 {
        return false;
    }
    // every `.class` token
    for tok in css.split(|c: char| c.is_whitespace() || c == '>' || c == '[' || c == '#') {
        for cls in tok.split('.').skip(1) {
            let cls =
                cls.trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_');
            if cls.starts_with("css-") || cls.starts_with("sc-") || cls.starts_with('_') {
                return false;
            }
            if looks_generated(cls) {
                return false;
            }
        }
    }
    true
}

/// Parts of a CSS, XPath or `>>` selector that pick an element by its place.
const POSITION_SELECTORS: [&str; 7] = [
    ":nth-",
    ":first-child",
    ":last-child",
    ":first-of-type",
    ":last-of-type",
    "last()",
    "position()",
];

/// Playwright locator calls that pick an element by its place.
const POSITION_CALLS: [&str; 3] = [".nth(", ".first(", ".last("];

/// Whether `selector` picks by position, including an XPath index (`li[3]`)
/// and Playwright's `>> nth=2` (but not an attribute such as `data-month=`).
fn selector_picks_by_position(selector: &str) -> bool {
    POSITION_SELECTORS.iter().any(|p| selector.contains(p))
        || selector
            .split(">>")
            .any(|part| part.trim_start().starts_with("nth="))
        || selector
            .split('[')
            .skip(1)
            .any(|rest| rest.trim_start().starts_with(|c: char| c.is_ascii_digit()))
}

/// Whether a Playwright locator expression picks by position. Only its code
/// and the selectors given to `locator(…)` count: any other string is text
/// from the page and may say anything.
fn expr_picks_by_position(expr: &str) -> bool {
    let (mut code, mut chars) = (String::new(), expr.chars());
    while let Some(quote) = chars.next() {
        if !matches!(quote, '\'' | '"' | '`') {
            code.push(quote);
            continue;
        }
        let mut text = String::new();
        while let Some(c) = chars.next() {
            match c {
                '\\' => text.extend(chars.next()),
                _ if c == quote => break,
                _ => text.push(c),
            }
        }
        if code.ends_with("locator(") && selector_picks_by_position(&text) {
            return true;
        }
    }
    POSITION_CALLS.iter().any(|call| code.contains(call))
}

/// `[a-z]{1,2}\d{3,}` e.g. `a1234`, `xy987`.
fn looks_generated(cls: &str) -> bool {
    let letters: String = cls.chars().take_while(|c| c.is_ascii_lowercase()).collect();
    if letters.is_empty() || letters.len() > 2 {
        return false;
    }
    let rest = &cls[letters.len()..];
    rest.len() >= 3 && rest.chars().all(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SNAPSHOT: &str = r#"
- banner:
  - link "MUR" [ref=e1]
  - button "Sign in" [ref=e2]
- main:
  - searchbox "Search docs" [ref=e3] [label="Search docs"]
  - button "Submit" [ref=e4] [data-testid=submit-button]
"#;

    #[test]
    fn parses_each_kind() {
        assert_eq!(
            Locator::parse("role:button[name=\"登入\"]").unwrap(),
            Locator::Role {
                role: "button".into(),
                name: Some("登入".into())
            }
        );
        assert_eq!(
            Locator::parse("role:searchbox").unwrap(),
            Locator::Role {
                role: "searchbox".into(),
                name: None
            }
        );
        assert_eq!(
            Locator::parse("testid:x").unwrap(),
            Locator::TestId("x".into())
        );
        assert_eq!(
            Locator::parse("text:搜尋").unwrap(),
            Locator::Text("搜尋".into())
        );
        assert_eq!(
            Locator::parse("label:密碼").unwrap(),
            Locator::Label("密碼".into())
        );
        assert_eq!(Locator::parse("css:#a").unwrap(), Locator::Css("#a".into()));
        assert_eq!(
            Locator::parse("#a > b").unwrap(),
            Locator::Css("#a > b".into())
        );
        assert!(Locator::parse("role:").is_err());
    }

    #[test]
    fn canonical_round_trip() {
        for s in [
            "role:button[name=\"登入\"]",
            "role:link",
            "testid:q",
            "text:t",
            "label:l",
            "css:#x",
            "playwright:locator('a:b').getByRole('button')",
        ] {
            assert_eq!(Locator::parse(s).unwrap().to_string_canonical(), s);
        }
    }

    #[test]
    fn stability_rules() {
        assert!(is_stable("role:button[name=\"x\"]"));
        assert!(is_stable("testid:anything.with-123"));
        assert!(is_stable("css:#login"));
        assert!(is_stable("css:form.login > button.primary"));
        assert!(!is_stable("css:ul > li:nth-child(3) > a"));
        assert!(!is_stable("css:div > div > div > div > a"));
        assert!(!is_stable("css:.css-1x2y3z"));
        assert!(!is_stable("css:.sc-bdVaJa"));
        assert!(!is_stable("css:._hidden"));
        assert!(!is_stable("css:.a1234"));
        assert!(
            is_stable("css:.abc1234"),
            "3 letters is not the generated pattern"
        );
        assert!(!is_stable("bogus:"));
    }

    /// A position names another element as soon as the list changes, and
    /// replay would act on it without a warning.
    #[test]
    fn a_position_is_never_stable() {
        for s in [
            "css:li:first-child",
            "playwright:getByRole('button', { name: 'Buy' }).nth(1)",
            "playwright:getByRole('listitem').first()",
            "playwright:locator('li').last().getByRole('button')",
            "playwright:locator('li:nth-child(3)')",
            "playwright:locator('#f').contentFrame().locator(\"li:last-of-type\")",
            "playwright:locator('li >> nth=2')",
            "playwright:locator('xpath=//li[3]/button')",
            "playwright:locator('xpath=//li[last()]')",
        ] {
            assert!(!is_stable(s), "{s}");
        }
        for s in [
            "playwright:locator('#go')",
            "playwright:locator('div').filter({ hasText: 'Pear Buy' }).getByRole('button')",
            // Page text that only looks like a position.
            "playwright:getByRole('link', { name: 'li:nth-child(3)' })",
            "playwright:getByText('use .first() or .nth(1)')",
            "playwright:getByText('it\\'s .last()')",
            "playwright:locator('[data-month=\"3\"]')",
        ] {
            assert!(is_stable(s), "{s}");
        }
    }

    #[test]
    fn resolves_role_testid_text_and_label_against_snapshot() {
        let nodes = parse_snapshot(SNAPSHOT);
        assert_eq!(
            resolve(
                &Locator::parse("role:button[name=\"Sign in\"]").unwrap(),
                &nodes
            ),
            Some("e2".into())
        );
        assert_eq!(
            resolve(&Locator::parse("testid:submit-button").unwrap(), &nodes),
            Some("e4".into())
        );
        assert_eq!(
            resolve(&Locator::parse("text:Search").unwrap(), &nodes),
            Some("e3".into())
        );
        assert_eq!(
            resolve(&Locator::parse("label:Search docs").unwrap(), &nodes),
            Some("e3".into())
        );
        assert_eq!(
            resolve(&Locator::parse("css:#submit").unwrap(), &nodes),
            None
        );
    }

    #[test]
    fn derives_ordered_candidates_from_current_ref() {
        let nodes = parse_snapshot(SNAPSHOT);
        assert_eq!(
            candidates_for_ref("@e4", &nodes),
            vec![
                "role:button[name=\"Submit\"]",
                "testid:submit-button",
                "text:Submit",
            ]
        );
        assert!(candidates_for_ref("@missing", &nodes).is_empty());
    }

    #[test]
    fn drops_bare_role_that_matches_several_nodes() {
        let nodes = parse_snapshot(
            r#"
- generic [ref=e1] [data-testid=card]
- generic [ref=e2]
"#,
        );
        assert_eq!(candidates_for_ref("@e1", &nodes), vec!["testid:card"]);
    }

    #[test]
    fn keeps_bare_role_that_is_unique_on_the_page() {
        let nodes = parse_snapshot(
            r#"
- main [ref=e1]:
  - button "Go" [ref=e2]
"#,
        );
        assert_eq!(candidates_for_ref("@e1", &nodes), vec!["role:main"]);
    }

    #[test]
    fn typed_text_is_never_a_locator() {
        let nodes =
            parse_snapshot("- textbox [ref=e1]: hunter2\n- textbox \"Email\" [ref=e2]: a@b.c");
        assert!(candidates_for_ref("e1", &nodes).is_empty());
        assert!(candidates_for_ref("e2", &nodes).contains(&"text:Email".to_string()));
    }

    #[test]
    fn keeps_lone_generic_when_it_is_the_only_node() {
        let nodes = parse_snapshot("- generic [ref=e1]\n");
        assert_eq!(candidates_for_ref("@e1", &nodes), vec!["role:generic"]);
    }

    // A named generic is a real anchor: it keeps rank 0 ahead of its text.
    #[test]
    fn named_generic_keeps_role_rank() {
        let nodes = parse_snapshot(
            r#"
- generic "Card" [ref=e1]
- generic [ref=e2]
"#,
        );
        assert_eq!(
            candidates_for_ref("@e1", &nodes),
            vec!["role:generic[name=\"Card\"]", "text:Card"]
        );
    }

    // A bare generic is only a fallback: it ranks after testid, label and text.
    #[test]
    fn bare_generic_ranks_after_testid_label_and_text() {
        let nodes =
            parse_snapshot("- generic [ref=e1] [data-testid=card] [label=\"Card\"]: hello\n");
        assert_eq!(
            candidates_for_ref("@e1", &nodes),
            vec!["testid:card", "label:Card", "text:hello", "role:generic"]
        );
    }

    #[test]
    fn drops_text_that_also_matches_a_longer_label() {
        let nodes = parse_snapshot(
            r#"
- button "Save" [ref=e1]
- button "Save draft" [ref=e2]
"#,
        );
        assert_eq!(
            candidates_for_ref("@e1", &nodes),
            vec!["role:button[name=\"Save\"]"]
        );
    }

    // Regression: an unnamed node's state markers (`[active]`, `[checked]`,
    // `[level=2]`) were collected as its text, yielding `text:[active]`, while
    // the real inline content after `]: ` was dropped.
    #[test]
    fn unnamed_node_text_skips_state_markers_and_reads_inline_content() {
        let nodes = parse_snapshot(
            "- generic [active] [ref=e1]: hello\n\
             - checkbox [checked] [disabled] [ref=e2]\n\
             - heading \"Title\" [level=2] [ref=e3]\n\
             - paragraph [ref=e4]: a: b [x]",
        );
        let text: Vec<&str> = nodes.iter().map(|n| n.text.as_str()).collect();
        assert_eq!(text, vec!["hello", "", "Title", "a: b [x]"]);
        assert_eq!(nodes[0].role, "generic");
        assert_eq!(
            candidates_for_ref("e1", &nodes),
            vec!["text:hello", "role:generic"]
        );
        assert_eq!(candidates_for_ref("e2", &nodes), vec!["role:checkbox"]);
    }

    // Regression (PR #2021 review): Playwright YAML-quotes inline text that
    // contains YAML-sensitive characters, so the quotes and escapes are
    // serialization, not visible text.
    #[test]
    fn quoted_inline_content_is_yaml_decoded() {
        let nodes = parse_snapshot(
            r#"- paragraph [ref=e1]: "a: b [x]"
- paragraph [ref=e2]: "[draft] notes"
- paragraph [ref=e3]: "say \"hi\" to C:\\tmp"
- paragraph [ref=e4]: 'it''s'
- paragraph [ref=e5]: "caf\u00e9\ttab"
- paragraph [ref=e6]: plain "inner" text
- paragraph [ref=e7]: "bad \q escape""#,
        );
        let text: Vec<&str> = nodes.iter().map(|n| n.text.as_str()).collect();
        assert_eq!(
            text,
            vec![
                "a: b [x]",
                "[draft] notes",
                r#"say "hi" to C:\tmp"#,
                "it's",
                "café\ttab",
                r#"plain "inner" text"#,
                r#""bad \q escape""#,
            ]
        );
        assert_eq!(
            resolve(&Locator::parse("text:a: b [x]").unwrap(), &nodes),
            Some("e1".into())
        );
        assert!(
            candidates_for_ref("e1", &nodes).contains(&"text:a: b [x]".to_string()),
            "candidate must carry the visible text, not the YAML quotes"
        );
    }
}
