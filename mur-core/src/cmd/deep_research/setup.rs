//! `mur deep-research setup` — interactive first-time wizard.
//!
//! Pure Q&A over injected streams (`run_wizard`) + an orchestration wrapper
//! (`cmd_setup`) that reconciles the EXISTING provision/fleet state so a
//! re-run is idempotent: existing worker profiles are updated in place,
//! missing ones are created, surplus ones (count shrunk) are stopped and
//! dropped from the fleet's members (never deleted), and the fleet itself
//! is created only if missing — otherwise its members/budget are updated in
//! place, preserving channel history. Egress consent requires the literal
//! word "yes" — never defaulted or implied.

use std::io::{BufRead, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};

use super::provision::{DEFAULT_WORKER_COUNT, DEFAULT_WORKER_MODEL, DEFAULT_WORKER_PREFIX};
use super::status::{DEFAULT_FLEET_NAME, collect_status};

/// Default per-run budget ceiling (USD) persisted to the fleet's
/// `loop.budget_usd`; the run loop's existing budget guard enforces it.
/// Three measured three-worker runs on `claude-sonnet-5` cost $21.52, $32.12
/// and $40.09. $10 was never a ceiling anyone could hit — it was a number the
/// guard could not enforce, because the forward estimate underread an iteration
/// by ~300x (see `EST_TOKENS_PER_MEMBER_ITERATION`). With that estimate
/// corrected, a $10 ceiling refuses to start at all: honest, but useless.
///
/// $40 admits one real iteration and leaves the guard the headroom it needs to
/// stop before a second — after a ~$32 iteration the projection for the next
/// one exceeds the ceiling and the loop halts.
///
/// This is real money per run. It is deliberately not lower: a default that
/// silently refuses every run is worse than one that states the true cost.
pub const DEFAULT_RUN_BUDGET_USD: f64 = 40.0;

pub struct WizardAnswers {
    pub model: String,
    pub count: usize,
    pub budget_usd: f64,
    pub egress: bool,
    /// Grant the workers' gateway permission to spawn the render browser.
    /// Separate consent from egress: egress is "may it reach the web", this is
    /// "may it start a browser to do so".
    pub browser: bool,
}

fn read_line(input: &mut dyn BufRead) -> Result<String> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        bail!("wizard aborted: end of input");
    }
    Ok(line.trim().to_string())
}

pub fn run_wizard(
    input: &mut dyn BufRead,
    output: &mut dyn Write,
    model_choices: &[String],
) -> Result<WizardAnswers> {
    // Q1: model
    let default_model = if model_choices.iter().any(|m| m == DEFAULT_WORKER_MODEL) {
        DEFAULT_WORKER_MODEL.to_string()
    } else {
        model_choices
            .first()
            .cloned()
            .unwrap_or_else(|| DEFAULT_WORKER_MODEL.to_string())
    };
    writeln!(output, "Worker model (registry aliases):")?;
    for (i, m) in model_choices.iter().enumerate() {
        writeln!(output, "  {}. {m}", i + 1)?;
    }
    write!(output, "Pick a number or name [{default_model}]: ")?;
    output.flush()?;
    let ans = read_line(input)?;
    let model = if ans.is_empty() {
        default_model
    } else if let Ok(n) = ans.parse::<usize>() {
        model_choices
            .get(n.checked_sub(1).context("model number must be >= 1")?)
            .with_context(|| format!("no model #{n}"))?
            .clone()
    } else if model_choices.is_empty() || model_choices.iter().any(|m| m == &ans) {
        // Empty registry (fresh machine, nothing added yet) is an
        // intentional escape hatch — allow any typed name in that case.
        ans
    } else {
        bail!(
            "unknown model '{ans}' — not in the registry (run `mur model add` first, \
             or pick one of the listed choices)"
        );
    };

    // Q2: worker count
    write!(output, "Number of workers [{DEFAULT_WORKER_COUNT}]: ")?;
    output.flush()?;
    let ans = read_line(input)?;
    let count = if ans.is_empty() {
        DEFAULT_WORKER_COUNT
    } else {
        ans.parse::<usize>()
            .context("worker count must be a positive integer")?
    };
    if count == 0 {
        bail!("worker count must be at least 1");
    }

    // Q3: per-run budget
    write!(output, "Per-run budget in USD [{DEFAULT_RUN_BUDGET_USD}]: ")?;
    output.flush()?;
    let ans = read_line(input)?;
    let budget_usd = if ans.is_empty() {
        DEFAULT_RUN_BUDGET_USD
    } else {
        ans.parse::<f64>()
            .context("budget must be a number (USD)")?
    };
    if !budget_usd.is_finite() || budget_usd <= 0.0 {
        bail!("budget must be > 0");
    }

    // Q4: egress consent — literal "yes" only.
    writeln!(
        output,
        "\nEgress: workers reach the web ONLY through the audited research-gateway.\n\
         Granting egress lets that gateway reach ANY host except your deny list,\n\
         with every request audited. Without it, deep research cannot fetch pages."
    )?;
    write!(
        output,
        "Type 'yes' to grant audited egress (anything else = skip): "
    )?;
    output.flush()?;
    let egress = read_line(input)? == "yes";

    // Q5: render-browser consent — literal "yes" only, like egress above.
    // Asked separately because it grants something egress does not: the right
    // to EXECUTE a browser inside the sandbox. Without it, pages that only
    // render client-side (many government dataset portals) come back as an
    // empty JS shell — a real quality ceiling, but not a reason to grant
    // execution silently.
    let render_browser = super::browser::render_browser_name(&mur_common::deps::current_platform());
    writeln!(
        output,
        "\nRender browser: some pages return only a JS shell to a plain fetch.\n\
         Rendering them means the gateway EXECUTES `{render_browser}` inside the\n\
         worker's sandbox, and the Chromium from `mur browser setup`, if installed,\n\
         for pages the first one cannot read. Skipping this leaves plain fetch working; those pages\n\
         are simply reported as unrenderable."
    )?;
    write!(
        output,
        "Type 'yes' to allow spawning the render browser (anything else = skip): "
    )?;
    output.flush()?;
    let browser = read_line(input)? == "yes";

    Ok(WizardAnswers {
        model,
        count,
        budget_usd,
        egress,
        browser,
    })
}

pub fn cmd_setup(mur_home: &Path) -> Result<()> {
    if !mur_common::presence::human_stdin() {
        bail!(
            "`setup` is interactive; in scripts use \
             `mur deep-research provision --model <m> --count <n> [--grant-egress --yes]`"
        );
    }
    let registry = mur_common::model::ModelRegistry::load_from(
        &mur_common::model::ModelRegistry::default_path()?,
    )?;
    let choices: Vec<String> = registry.models.keys().cloned().collect();

    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut output = std::io::stdout();
    let a = run_wizard(&mut input, &mut output, &choices)?;

    // `provision_one`/`grant_egress`/`load_profile_for_edit` all re-derive
    // their home directory from `MUR_HOME` (see provision.rs's `#
    // Concurrency` note) — set it once for this whole reconcile.
    unsafe {
        std::env::set_var("MUR_HOME", mur_home);
    }

    let status = collect_status(mur_home, DEFAULT_FLEET_NAME);
    let existing: std::collections::HashSet<String> =
        status.workers.iter().map(|w| w.name.clone()).collect();

    let target_names: Vec<String> = (1..=a.count)
        .map(|i| format!("{DEFAULT_WORKER_PREFIX}_{i}"))
        .collect();

    if target_names.iter().all(|n| existing.contains(n)) {
        println!("workers already provisioned — bringing their settings up to date");
    }
    let mut restart_needed: Vec<String> = Vec::new();
    for name in &target_names {
        if existing.contains(name) {
            let done = super::provision::reconcile(mur_home, name, &a.model, None)?;
            if !done.kept.is_empty() {
                println!(
                    "⚠ {name}: kept your stricter settings ({}) — research may not work on this worker",
                    done.kept.join(", ")
                );
            }
            if done.changes.is_empty() {
                println!("{name}: up to date");
                continue;
            }
            // The runtime reads most of its profile once at startup, and we
            // never auto-restart: it could kill an in-flight conversation.
            let restart = done.needs_restart && super::status::is_agent_running(mur_home, name);
            println!(
                "{name}: updated ({}){}",
                done.changes.join(", "),
                if restart { " — restart needed" } else { "" }
            );
            if restart {
                restart_needed.push(name.clone());
            }
        } else {
            super::provision::provision_one(mur_home, name, &a.model, None)?;
            println!("provisioned {name}");
        }
    }
    if !restart_needed.is_empty() {
        println!(
            "⚠ restart to apply the new settings to {}:\n  mur agent stop {}  # then start them again",
            restart_needed.join(", "),
            restart_needed.join(" ")
        );
    }

    // Workers above the new count (count shrunk on a re-run): stop them,
    // never delete the profile — removal stays a manual `mur agent remove`.
    for w in &status.workers {
        if !target_names.contains(&w.name) {
            match crate::cmd::agent::lifecycle::cmd_stop(&w.name) {
                Ok(()) => println!("stopped {} (no longer in the worker count)", w.name),
                Err(e) => {
                    // Already stopped, or some other benign state — never
                    // fail setup over a worker that isn't running.
                    println!("{} left as-is ({e})", w.name);
                }
            }
        }
    }

    // Fleet: create only if missing; otherwise update members/budget in
    // place — the channel and its history are preserved, never recreated.
    let fleet_path = crate::cmd::fleet::store::fleet_path(mur_home, DEFAULT_FLEET_NAME);
    if !fleet_path.exists() {
        crate::cmd::fleet::create::cmd_fleet_create(
            mur_home,
            DEFAULT_FLEET_NAME,
            target_names.clone(),
            None, // router defaults to the concierge
            Some("deep research".into()),
            None,
        )?;
    }

    crate::cmd::fleet::store::update_fleet(mur_home, DEFAULT_FLEET_NAME, |fleet| {
        fleet.members = target_names.clone();
        let mut loop_cfg = fleet
            .loop_cfg
            .take()
            .unwrap_or(mur_common::fleet::FleetLoop {
                trigger: "manual".to_string(),
                max_iterations: 0,
                budget_usd: 0.0,
                deadline: String::new(),
                done_when: String::new(),
                min_synthesis_chars: None,
                max_unsourced_reports: None,
            });
        loop_cfg.budget_usd = a.budget_usd;
        default_done_when(&mut loop_cfg);
        fleet.loop_cfg = Some(loop_cfg);
        // With browser consent, declare Lightpanda so `mur fleet doctor` /
        // `install-deps deep-research` know about it. Re-running setup adds it to
        // fleets created before this existed; declining never adds it.
        if a.browser {
            super::browser::declare_lightpanda(fleet, &mur_common::deps::current_platform());
        }
        Ok(())
    })?;

    // Render browser: same consent discipline as egress — literal "yes" only,
    // applied to every target worker, never revoked here.
    if a.browser {
        // Check before granting: a `yes` on a machine with no browser used to
        // end in "Setup complete" with no rendered fetch at all. This offers
        // the install (commands shown, literal `yes` to run) and smoke-tests
        // what it finds; the grant below then covers whatever is present.
        // Reuse the wizard's `input`: `Stdin`'s lock is not reentrant, and
        // `input` still holds it — locking stdin again here deadlocked.
        super::browser::ensure_render_browser(
            mur_home,
            &super::browser::install_plan(&mur_common::deps::current_platform()),
            &mut input,
            &mut std::io::stdout(),
            &mut super::browser::system_runner,
            &mut super::browser::system_fetcher,
            &mut super::browser::system_render_exec,
        )?;
        for name in &target_names {
            super::provision::grant_render_browser(mur_home, name)?;
        }
    }

    // Egress: only when the wizard answer is the literal "yes", and only
    // for workers that don't already have it — never revoke.
    if a.egress {
        for w in &status.workers {
            if target_names.contains(&w.name) && !w.egress_granted {
                super::provision::grant_egress(mur_home, &w.name, &[], true)?;
            }
        }
        // Newly-provisioned workers in this run also need the grant (they
        // weren't in `status.workers` since they didn't exist yet).
        for name in &target_names {
            if !existing.contains(name) {
                super::provision::grant_egress(mur_home, name, &[], true)?;
            }
        }
    }

    // Seed the fleet_run authorization so the concierge can trigger THIS
    // fleet from inside murmur (the setup wizard is the user's explicit
    // consent moment — same starter block `mur init` seeds on fresh
    // installs). Appends only if no fleet_run key exists; user-authored
    // settings are never touched. Requires a concierge restart to apply.
    if crate::cmd::init::append_fleet_run_if_absent(&mur_home.join("config.yaml"))? {
        println!(
            "✓ Authorized the concierge to run deep-research from murmur \
             (config.yaml fleet_run) — restart the `mur` agent to apply"
        );
    }

    println!("\nSetup complete. Run: mur deep-research \"<your question>\"");
    Ok(())
}

/// Give a loop with no completion rule the research one; keep any other.
fn default_done_when(loop_cfg: &mut mur_common::fleet::FleetLoop) {
    use crate::cmd::fleet::done_policy::{MARKER_PREFIX, RESEARCH_MARKER};
    if loop_cfg.done_when.trim().is_empty() {
        loop_cfg.done_when = format!("{MARKER_PREFIX}{RESEARCH_MARKER}");
    }
}

/// [`default_done_when`] for the in-memory copy a run works from: a
/// deep-research fleet set up before the default existed has no rule on disk,
/// and a run never writes `fleet.yaml`. Any other fleet is left alone.
pub(crate) fn default_run_done_when(fleet: &mut mur_common::fleet::Fleet) {
    if fleet.name == DEFAULT_FLEET_NAME
        && let Some(loop_cfg) = fleet.loop_cfg.as_mut()
    {
        default_done_when(loop_cfg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn setup_gives_a_fleet_without_a_completion_rule_the_research_marker() {
        let mut l: mur_common::fleet::FleetLoop = serde_yaml::from_str("done_when: ' '").unwrap();
        default_done_when(&mut l);
        assert_eq!(
            crate::cmd::fleet::done_policy::done_marker(&l.done_when),
            Some("RESEARCH_COMPLETE")
        );
        // One the user chose is theirs.
        l.done_when = "marker:MINE".into();
        default_done_when(&mut l);
        assert_eq!(l.done_when, "marker:MINE");
    }

    fn answers(script: &str, choices: &[&str]) -> anyhow::Result<WizardAnswers> {
        let choices: Vec<String> = choices.iter().map(|s| s.to_string()).collect();
        let mut input = Cursor::new(script.as_bytes().to_vec());
        let mut out = Vec::new();
        run_wizard(&mut input, &mut out, &choices)
    }

    #[test]
    fn defaults_accepted_with_empty_lines_and_explicit_yes() {
        // model=default, count=default, budget=default, egress "yes", browser "yes"
        let a = answers("\n\n\nyes\nyes\n", &["claude_haiku", "claude_opus"]).unwrap();
        assert_eq!(a.model, "claude_haiku");
        assert_eq!(a.count, super::super::provision::DEFAULT_WORKER_COUNT);
        assert_eq!(a.budget_usd, DEFAULT_RUN_BUDGET_USD);
        assert!(a.egress);
        assert!(a.browser);
    }

    #[test]
    fn egress_requires_literal_yes() {
        let a = answers("\n\n\ny\nno\n", &["claude_haiku"]).unwrap();
        assert!(!a.egress, "'y' must NOT count as egress consent");
    }

    /// The browser grant is EXEC permission inside the sandbox, so it obeys the
    /// same literal-"yes" rule egress does — and is a separate answer, so one
    /// consent can never buy both.
    #[test]
    fn browser_requires_its_own_literal_yes() {
        let a = answers("\n\n\nyes\ny\n", &["claude_haiku"]).unwrap();
        assert!(a.egress, "egress said yes");
        assert!(!a.browser, "'y' must NOT count as browser consent");

        let b = answers("\n\n\nno\nyes\n", &["claude_haiku"]).unwrap();
        assert!(!b.egress, "egress declined");
        assert!(b.browser, "browser consent is independent of egress");
    }

    /// The consent prompt must name the browser that will actually run, not a
    /// hard-coded one.
    #[test]
    fn browser_prompt_names_the_planned_engine() {
        let choices = vec!["claude_haiku".to_string()];
        let mut input = Cursor::new(b"\n\n\nno\nno\n".to_vec());
        let mut out = Vec::new();
        run_wizard(&mut input, &mut out, &choices).unwrap();
        let out = String::from_utf8(out).unwrap();
        let expected =
            super::super::browser::render_browser_name(&mur_common::deps::current_platform());
        assert!(
            out.contains(&format!("EXECUTES `{expected}`")),
            "prompt should name {expected}: {out}"
        );
    }

    #[test]
    fn model_picked_by_number() {
        let a = answers("2\n\n\nno\nno\n", &["claude_haiku", "claude_opus"]).unwrap();
        assert_eq!(a.model, "claude_opus");
    }

    #[test]
    fn bad_budget_rejected() {
        assert!(answers("\n\nnot-a-number\nyes\n", &["claude_haiku"]).is_err());
    }

    #[test]
    fn unknown_typed_model_rejected() {
        let err = match answers("nonexistent_model\n\n\nno\n", &["claude_haiku"]) {
            Ok(_) => panic!("expected an error for an unknown model name"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("nonexistent_model"));
    }

    #[test]
    fn a_run_defaults_only_the_research_fleets_empty_rule() {
        let load = |name: &str| -> mur_common::fleet::Fleet {
            serde_yaml::from_str(&format!("name: {name}\nchannel_id: c\nloop: {{}}\n")).unwrap()
        };
        let mut research = load(DEFAULT_FLEET_NAME);
        default_run_done_when(&mut research);
        assert_eq!(
            research.loop_cfg.unwrap().done_when,
            "marker:RESEARCH_COMPLETE"
        );
        let mut other = load("dev");
        default_run_done_when(&mut other);
        assert_eq!(other.loop_cfg.unwrap().done_when, "");
    }

    /// `Stdin::lock` is not reentrant: `cmd_setup` takes it once for the
    /// wizard, and a second `stdin.lock()` further down (the render-browser
    /// install prompt) hung setup forever right after the browser `yes`.
    /// A real lock can't be exercised in a unit test without hanging it, so
    /// guard the source: exactly one `.lock()` on stdin in `cmd_setup`.
    #[test]
    fn cmd_setup_locks_stdin_exactly_once() {
        let src = include_str!("setup.rs");
        let body = src
            .split("pub fn cmd_setup(")
            .nth(1)
            .and_then(|rest| rest.split("\n#[cfg(test)]").next())
            .expect("cmd_setup body");
        let locks = body.matches("stdin.lock()").count();
        assert_eq!(locks, 1, "cmd_setup must lock stdin once and reuse `input`");
    }
}
