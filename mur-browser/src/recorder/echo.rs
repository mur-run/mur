//! Read the element locator out of the code `@playwright/mcp` echoes.
//!
//! Every action that worked answers with the statement it ran:
//!
//! ````text
//! ### Ran Playwright code
//! ```js
//! await page.getByRole('button', { name: 'Go' }).click();
//! ```
//! ````
//!
//! The part between `page.` and the final call is the locator Playwright
//! itself built for the element it acted on. It is accepted back as a tool
//! `target`, so it replays even when no snapshot locator is unique.

const HEADER: &str = "### Ran Playwright code";
const FENCE: &str = "```js\n";
const STATEMENT: &str = "await page.";
/// How an element locator starts. `page.goto(…)` and `page.keyboard.press(…)`
/// are echoed the same way but address no element.
const LOCATOR_STARTS: [&str; 2] = ["locator(", "getBy"];

/// The locator expression of the first echoed statement, without `page.`.
pub(super) fn target_expr(reply: &str) -> Option<&str> {
    let code = reply.split_once(HEADER)?.1.split_once(FENCE)?.1;
    let statement = code.strip_prefix(STATEMENT)?;
    let expr = &statement[..last_call(statement)?];
    LOCATOR_STARTS
        .iter()
        .any(|start| expr.starts_with(start))
        .then_some(expr)
}

/// Byte index of the `.` before the statement's final call. Dots inside
/// strings and arguments do not count: typed text is echoed verbatim and may
/// look like code. `None` when the statement never ends.
fn last_call(statement: &str) -> Option<usize> {
    let (mut quote, mut escaped, mut depth, mut dot) = (None, false, 0usize, None);
    for (i, c) in statement.char_indices() {
        if let Some(q) = quote {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                _ if c == q => quote = None,
                _ => {}
            }
            continue;
        }
        match c {
            '\'' | '"' | '`' => quote = Some(c),
            '(' | '{' | '[' => depth += 1,
            ')' | '}' | ']' => depth = depth.checked_sub(1)?,
            '.' if depth == 0 => dot = Some(i),
            ';' if depth == 0 => return dot,
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(code: &str) -> String {
        format!("{HEADER}\n{FENCE}{code}\n```\n### Page\n- Page URL: http://x.test/")
    }

    #[test]
    fn reads_the_locator_of_an_ambiguous_button() {
        let r = reply(
            "await page.locator('div').filter({ hasText: 'Pear Buy' }).getByRole('button').click();",
        );
        assert_eq!(
            target_expr(&r),
            Some("locator('div').filter({ hasText: 'Pear Buy' }).getByRole('button')")
        );
    }

    #[test]
    fn reads_through_an_iframe() {
        let r = reply(
            "await page.locator('iframe').contentFrame().getByRole('button', { name: 'In' }).click();",
        );
        assert_eq!(
            target_expr(&r),
            Some("locator('iframe').contentFrame().getByRole('button', { name: 'In' })")
        );
    }

    /// The typed text must never become part of the locator.
    #[test]
    fn typed_text_that_looks_like_code_stays_out() {
        let r = reply(r"await page.locator('#pw').fill('a\'); x.fill(\'b');");
        assert_eq!(target_expr(&r), Some("locator('#pw')"));
    }

    #[test]
    fn only_the_first_statement_counts() {
        let r =
            reply("await page.locator('#q').fill('a');\nawait page.locator('#z').press('Enter');");
        assert_eq!(target_expr(&r), Some("locator('#q')"));
    }

    #[test]
    fn statements_without_an_element_have_no_locator() {
        for code in [
            "await page.goto('http://x.test/a.b');",
            "await page.keyboard.press('Enter');",
            "await page.locator('#cut').fill('never ends",
        ] {
            assert_eq!(target_expr(&reply(code)), None, "{code}");
        }
        assert_eq!(target_expr("ok"), None);
    }
}
