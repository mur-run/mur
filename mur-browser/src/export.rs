//! Task 3: turn a recorded [`Run`] into a Playwright `.spec.ts` file
//! (SPEC — `mur browser export`).
//!
//! Only `mode: test` runs have assertions worth replaying as a spec;
//! `mode: automation` runs are rejected rather than silently emitting a
//! spec with no expectations.

use crate::recorder::{Action, Mode, Run, Step};

/// Render `run` as a Playwright TypeScript test spec.
///
/// Errors if `run.mode` is [`Mode::Automation`] — automation runs carry no
/// assertions, so a generated spec would silently pass on nothing.
pub fn to_spec_ts(run: &Run) -> anyhow::Result<String> {
    anyhow::ensure!(
        run.mode == Mode::Test,
        "cannot export run {:?}: mode is automation, not test (no assertions to replay)",
        run.name
    );
    run.ensure_complete()?;

    let mut out = String::new();
    out.push_str("import { test, expect } from '@playwright/test';\n\n");
    out.push_str(&format!(
        "test('{}', async ({{ page }}) => {{\n",
        escape_ts_string(&run.name)
    ));
    for step in &run.steps {
        out.push_str(&format!("  // {}\n", escape_comment(&step.intent)));
        out.push_str(&render_step(step)?);
    }
    out.push_str("});\n");
    Ok(out)
}

/// `assert_text` check, split around the value expression: polls every frame
/// for a visible match, exactly as replay's `browser_verify_text_visible`.
const ASSERT_TEXT_OPEN: &str = "  await expect.poll(async () => {\n    \
    for (const frame of page.frames()) {\n      \
    if (await frame.getByText(";
const ASSERT_TEXT_CLOSE: &str = ").filter({ visible: true }).count() > 0) return true;\n    \
    }\n    return false;\n  \
    }, { message: 'text is visible in some frame' }).toBe(true);\n";

/// One step's Playwright statement(s), indented for the `test(...)` body.
fn render_step(step: &Step) -> anyhow::Result<String> {
    let value = step.value.as_deref().map(render_value_expr);
    let locator = step
        .action
        .needs_locator()
        .then(|| {
            step.locators.first().ok_or_else(|| {
                anyhow::anyhow!(
                    "step {} ({:?}) needs a locator but has none",
                    step.step,
                    step.action
                )
            })
        })
        .transpose()?
        .map(|l| locator_expr(l));

    let line = match step.action {
        Action::Goto => {
            let value = value
                .ok_or_else(|| anyhow::anyhow!("step {} (goto) has no url value", step.step))?;
            format!("  await page.goto({value});\n")
        }
        Action::Click => format!("  await {}.click();\n", locator.unwrap()),
        Action::Fill => {
            let value = value
                .ok_or_else(|| anyhow::anyhow!("step {} (fill) has no text value", step.step))?;
            let field = locator.unwrap();
            let enter = match step.submit {
                true => format!("  await {field}.press('Enter');\n"),
                false => String::new(),
            };
            format!("  await {field}.fill({value});\n{enter}")
        }
        Action::Select => {
            let value =
                value.ok_or_else(|| anyhow::anyhow!("step {} (select) has no value", step.step))?;
            format!("  await {}.selectOption({value});\n", locator.unwrap())
        }
        Action::Press => {
            let value = value
                .ok_or_else(|| anyhow::anyhow!("step {} (press) has no key value", step.step))?;
            // Recordings made before `press` dropped its locator still have one.
            match step.locators.first() {
                Some(l) => format!("  await {}.press({value});\n", locator_expr(l)),
                None => format!("  await page.keyboard.press({value});\n"),
            }
        }
        Action::Hover => format!("  await {}.hover();\n", locator.unwrap()),
        Action::AssertVisible => {
            format!("  await expect({}).toBeVisible();\n", locator.unwrap())
        }
        Action::AssertText => {
            let value = value.ok_or_else(|| {
                anyhow::anyhow!("step {} (assert_text) has no expected text", step.step)
            })?;
            // Deliberately the same check replay runs
            // (`browser_verify_text_visible`): in ANY frame, some element
            // matching the text is visible. Two consequences, both mirrored
            // here: visibility is filtered BEFORE picking a match (a hidden
            // first match must not fail the step when a later one shows),
            // and child frames count (`page.getByText` sees only the main
            // frame). It does NOT require a specific element's text to equal
            // `value` — `toHaveText(<locator>)` would reintroduce the locator
            // dependency. Any recorded locator is ignored, as replay ignores
            // it. `expect.poll` keeps Playwright's auto-retrying wait.
            format!("{ASSERT_TEXT_OPEN}{value}{ASSERT_TEXT_CLOSE}")
        }
        Action::AssertValue => {
            let value = value.ok_or_else(|| {
                anyhow::anyhow!("step {} (assert_value) has no expected value", step.step)
            })?;
            render_assert_value(step, &locator.unwrap(), &value)
        }
    };
    Ok(line)
}

/// `assert_value` check for a field whose kind the recording does not tell,
/// split around the locator and the value: asks the page, as replay does.
const ASSERT_FIELD_OPEN: &str = "  await expect.poll(async () => {\n    const field = ";
const ASSERT_FIELD_READ: &str = ";\n    \
    const checkable = await field.evaluate((el) => el.matches(\n      \
    'input[type=checkbox], input[type=radio], [role=checkbox], [role=radio]'));\n    \
    return checkable ? String(await field.isChecked()) : await field.inputValue();\n  \
    }, { message: 'field has the recorded value' }).toBe(";
const ASSERT_FIELD_CLOSE: &str = ");\n";

/// A checkbox or radio is recorded as `true`/`false`, meaning its checked
/// state. `toHaveValue` would compare the `value` attribute (`on` by default).
fn render_assert_value(step: &Step, locator: &str, value: &str) -> String {
    let checked = match step.value.as_deref() {
        Some("true") => true,
        Some("false") => false,
        _ => return format!("  await expect({locator}).toHaveValue({value});\n"),
    };
    let role = step
        .locators
        .first()
        .and_then(|l| match crate::locator::Locator::parse(l) {
            Ok(crate::locator::Locator::Role { role, .. }) => Some(role),
            _ => None,
        });
    match role.as_deref() {
        Some("checkbox" | "radio") => {
            let not = if checked { "" } else { ".not" };
            format!("  await expect({locator}){not}.toBeChecked();\n")
        }
        Some(_) => format!("  await expect({locator}).toHaveValue({value});\n"),
        // A test id or selector does not say what it points at, and a text
        // field can hold the word "true" too.
        None => {
            format!("{ASSERT_FIELD_OPEN}{locator}{ASSERT_FIELD_READ}{value}{ASSERT_FIELD_CLOSE}")
        }
    }
}

/// A step's `value`, rendered as a TS expression: a secret placeholder
/// becomes `process.env.<SITE>_<KEY>`, everything else a quoted string
/// literal. Never emits the placeholder text or a plaintext secret.
fn render_value_expr(value: &str) -> String {
    match crate::broker::parse_placeholder(value) {
        Some((site, key)) => format!("process.env.{}_{}", env_ident(site), env_ident(key)),
        None => format!("'{}'", escape_ts_string(value)),
    }
}

/// Uppercase, non-alphanumeric-to-`_` transform for a `process.env.NAME`
/// segment (site or key half of a `{{secret:<site>/<key>}}` placeholder).
fn env_ident(part: &str) -> String {
    part.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Convert a recorded locator string into a Playwright `page.getBy*`/
/// `page.locator` call.
fn locator_expr(locator: &str) -> String {
    match crate::locator::Locator::parse(locator) {
        Ok(crate::locator::Locator::Role {
            role,
            name: Some(n),
        }) => format!(
            "page.getByRole('{}', {{ name: '{}' }})",
            escape_ts_string(&role),
            escape_ts_string(&n)
        ),
        Ok(crate::locator::Locator::Role { role, name: None }) => {
            format!("page.getByRole('{}')", escape_ts_string(&role))
        }
        Ok(crate::locator::Locator::TestId(id)) => {
            format!("page.getByTestId('{}')", escape_ts_string(&id))
        }
        Ok(crate::locator::Locator::Text(text)) => {
            format!("page.getByText('{}')", escape_ts_string(&text))
        }
        Ok(crate::locator::Locator::Label(label)) => {
            format!("page.getByLabel('{}')", escape_ts_string(&label))
        }
        Ok(crate::locator::Locator::Css(css)) => {
            format!("page.locator('{}')", escape_ts_string(&css))
        }
        Ok(crate::locator::Locator::Playwright(expr)) => format!("page.{expr}"),
        // A locator that fails to parse still needs to appear in the spec
        // rather than aborting the whole export; fall back to `.locator()`
        // with the raw string escaped.
        Err(_) => format!("page.locator('{}')", escape_ts_string(locator)),
    }
}

/// Escape `'` and `\` for a single-quoted TS string literal.
fn escape_ts_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

/// Escape a `// comment` body: strip newlines so intent text can never break
/// out of the line comment.
fn escape_comment(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::from_yaml;

    fn run_with_steps(mode: Mode, steps: Vec<Step>) -> Run {
        Run {
            name: "checkout-flow".to_string(),
            mode,
            profile: None,
            recorded_at: chrono::Utc::now(),
            description: None,
            tags: vec![],
            replayed_at: None,
            replay_count: 0,
            steps,
            missing: Vec::new(),
        }
    }

    fn step(step_no: u32, action: Action) -> Step {
        Step {
            step: step_no,
            intent: "do a thing".to_string(),
            intent_auto: false,
            action,
            value: None,
            locators: Vec::new(),
            healed: false,
            last_hit: 0,
            submit: false,
            ref_at_record: None,
        }
    }

    #[test]
    fn emits_spec_header_and_goto_and_fill() {
        let mut goto = step(1, Action::Goto);
        goto.value = Some("https://example.com/login".into());
        let mut fill = step(2, Action::Fill);
        fill.value = Some("hello@example.com".into());
        fill.locators = vec!["role:textbox[name=\"Email\"]".into()];
        let mut assert = step(3, Action::AssertVisible);
        assert.locators = vec!["testid:welcome-banner".into()];

        let run = run_with_steps(Mode::Test, vec![goto, fill, assert]);
        let spec = to_spec_ts(&run).expect("test-mode run exports");

        assert!(spec.contains("import { test, expect } from '@playwright/test';"));
        assert!(spec.contains("test('checkout-flow', async ({ page }) => {"));
        assert!(spec.contains("await page.goto('https://example.com/login');"));
        assert!(spec.contains(
            "await page.getByRole('textbox', { name: 'Email' }).fill('hello@example.com');"
        ));
        assert!(spec.contains("await expect(page.getByTestId('welcome-banner')).toBeVisible();"));
    }

    #[test]
    fn secret_placeholder_becomes_env_var_never_leaks_raw_value() {
        let mut fill = step(1, Action::Fill);
        fill.value = Some("{{secret:acme/PASSWORD}}".into());
        fill.locators = vec!["role:textbox[name=\"Password\"]".into()];

        let run = run_with_steps(Mode::Test, vec![fill]);
        let spec = to_spec_ts(&run).expect("test-mode run exports");

        assert!(spec.contains("process.env.ACME_PASSWORD"));
        assert!(!spec.contains("{{secret:"));
        assert!(!spec.contains("acme/PASSWORD}}"));
    }

    #[test]
    fn a_submitted_fill_presses_enter_on_the_same_field() {
        let mut fill = step(1, Action::Fill);
        fill.value = Some("pears".into());
        fill.locators = vec!["role:textbox[name=\"Search\"]".into()];
        fill.submit = true;
        let spec = to_spec_ts(&run_with_steps(Mode::Test, vec![fill])).unwrap();
        let after = spec.split(".fill('pears');\n").nth(1).unwrap();
        assert!(
            after.trim_start().starts_with("await page.getByRole"),
            "{spec}"
        );
        assert!(after.contains(".press('Enter');"), "{spec}");
    }

    #[test]
    fn a_run_with_a_missing_step_is_not_exported() {
        let mut run = run_with_steps(Mode::Test, vec![]);
        run.missing.push(crate::recorder::MissingStep {
            after_step: 0,
            action: Action::Click.tool_name().into(),
            reason: "no locator".into(),
        });
        let err = to_spec_ts(&run).unwrap_err().to_string();
        assert!(err.contains("no locator"), "{err}");
    }

    /// It is already code: quoted, it would name an element that does not exist.
    #[test]
    fn playwright_locator_is_exported_as_the_code_it_is() {
        let expr = "locator('div').filter({ hasText: 'Pear' }).getByRole('button')";
        let mut click = step(1, Action::Click);
        click.locators = vec![format!("playwright:{expr}")];

        let run = run_with_steps(Mode::Test, vec![click]);
        let spec = to_spec_ts(&run).expect("test-mode run exports");

        assert!(
            spec.contains(&format!("  await page.{expr}.click();\n")),
            "{spec}"
        );
    }

    #[test]
    fn secret_placeholder_with_lowercase_site_and_key_roundtrips_env_var() {
        let mut fill = step(1, Action::Fill);
        fill.value = Some("{{secret:my-site/api_key}}".into());
        fill.locators = vec!["role:textbox[name=\"Key\"]".into()];

        let run = run_with_steps(Mode::Test, vec![fill]);
        let spec = to_spec_ts(&run).expect("test-mode run exports");

        assert!(spec.contains("process.env.MY_SITE_API_KEY"));
        assert!(!spec.contains("{{secret:"));
    }

    #[test]
    fn assert_text_without_locator_exports_page_text_check() {
        let mut assert = step(1, Action::AssertText);
        assert.value = Some("Welcome".into());

        let run = run_with_steps(Mode::Test, vec![assert]);
        let spec = to_spec_ts(&run).expect("assert_text needs no locator");

        // Mirrors replay: every frame, visibility filtered before matching.
        assert!(
            spec.contains("for (const frame of page.frames())"),
            "{spec}"
        );
        assert!(
            spec.contains("frame.getByText('Welcome').filter({ visible: true }).count() > 0"),
            "{spec}"
        );
        assert!(spec.contains(").toBe(true);"), "{spec}");
        assert!(
            !spec.contains(".first()"),
            "a hidden first match must not decide: {spec}"
        );
    }

    fn assert_value_spec(locator: &str, value: &str) -> String {
        let mut assert = step(1, Action::AssertValue);
        assert.value = Some(value.into());
        assert.locators = vec![locator.into()];
        to_spec_ts(&run_with_steps(Mode::Test, vec![assert])).expect("test-mode run exports")
    }

    #[test]
    fn assert_value_on_a_checkbox_or_radio_checks_its_state() {
        for role in ["checkbox", "radio"] {
            let locator = format!("role:{role}[name=\"Agree\"]");
            let field = format!("expect(page.getByRole('{role}', {{ name: 'Agree' }}))");

            let on = assert_value_spec(&locator, "true");
            assert!(on.contains(&format!("{field}.toBeChecked();")), "{on}");
            let off = assert_value_spec(&locator, "false");
            assert!(
                off.contains(&format!("{field}.not.toBeChecked();")),
                "{off}"
            );
        }
    }

    #[test]
    fn assert_value_on_a_text_field_holding_true_stays_a_value_check() {
        let spec = assert_value_spec("role:textbox[name=\"Flag\"]", "true");
        assert!(spec.contains(".toHaveValue('true');"), "{spec}");
        assert!(!spec.contains("toBeChecked"), "{spec}");
    }

    #[test]
    fn assert_value_by_selector_asks_the_page_what_the_field_is() {
        for locator in ["css:#agree", "testid:agree"] {
            let spec = assert_value_spec(locator, "true");
            assert!(spec.contains("field.isChecked()"), "{spec}");
            assert!(spec.contains("field.inputValue()"), "{spec}");
            assert!(spec.contains(".toBe('true');"), "{spec}");
            assert!(!spec.contains("toHaveValue"), "{spec}");
        }
        // Any other value cannot be a checked state.
        let spec = assert_value_spec("testid:quantity", "2");
        assert!(spec.contains(".toHaveValue('2');"), "{spec}");
    }

    #[test]
    fn automation_mode_is_rejected() {
        let run = run_with_steps(Mode::Automation, vec![step(1, Action::Goto)]);
        let err = to_spec_ts(&run).expect_err("automation runs have no assertions to export");
        assert!(err.to_string().contains("automation"));
    }

    #[test]
    fn fixture_roundtrip_exports_all_nine_actions() {
        let yaml = include_str!("../tests/fixtures/run-roundtrip.yaml");
        let run = from_yaml(yaml).expect("fixture parses");
        let spec = to_spec_ts(&run).expect("fixture is mode: test");

        assert!(spec.contains("await page.goto("));
        assert!(spec.contains(".click();"));
        assert!(spec.contains(".fill("));
        assert!(spec.contains(".selectOption("));
        assert!(spec.contains(".press("));
        assert!(spec.contains(".hover();"));
        assert!(spec.contains("toBeVisible();"));
        assert!(spec.contains("frame.getByText('訂單確認').filter({ visible: true })"));
        assert!(spec.contains("toHaveValue("));
    }

    #[test]
    fn escapes_single_quotes_and_backslashes_in_values() {
        let mut fill = step(1, Action::Fill);
        fill.value = Some(r"O'Brien\path".into());
        fill.locators = vec!["role:textbox[name=\"Name\"]".into()];

        let run = run_with_steps(Mode::Test, vec![fill]);
        let spec = to_spec_ts(&run).expect("test-mode run exports");

        assert!(spec.contains(r"O\'Brien\\path"));
    }
}
