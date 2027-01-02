use anyhow::{Context, Result};
use mur_common::hitl::shown::inline;
use mur_common::knowledge::KnowledgeBase;
use mur_common::knowledge::*;
use std::io::{self, Write};

use crate::evolve;
use crate::retrieve::skill_candidates::LoadedSkill;
use crate::store::workflow_yaml::{WorkflowYamlStore, is_present};

mod manage;
mod schedule;
mod suggest;

#[allow(unused_imports)]
pub(crate) use manage::*;
#[allow(unused_imports)]
pub(crate) use schedule::*;
pub use suggest::*;

/// What [`confirm_fuzzy_run`] shows: the match that was found, then the question.
/// A workflow's name is text from its file, so it is escaped: it must not be able
/// to hide itself, or to draw a different name over the one that would run.
///
/// `file` is its file name. Any file can carry any `name:`, so when the two
/// differ both are shown.
fn fuzzy_prompt(
    query: &str,
    resolved: &str,
    file: Option<&str>,
    via: &str,
    score: Option<f32>,
) -> (String, String) {
    let query = inline(query);
    let mut target = format!("\"{}\"", inline(resolved));
    if let Some(file) = file.filter(|f| *f != resolved) {
        target += &format!(" ({}.yaml)", inline(file));
    }
    let score = score
        .map(|s| format!(", {:.0}% similar", s * 100.0))
        .unwrap_or_default();
    (
        format!("⚠ No workflow named \"{query}\". Closest match (via {via}{score}): {target}."),
        format!("Run {target}? [y/N] "),
    )
}

/// Confirm before executing a workflow resolved by fuzzy match (semantic / keyword
/// / skill) rather than an exact name. Prevents a typo or near-miss query from
/// silently launching the wrong — possibly destructive — workflow. Non-interactive
/// callers must pass `--yes`; otherwise the run is refused (returns false).
/// The match is printed either way, so a `--yes` run says what it chose.
fn confirm_fuzzy_run(
    query: &str,
    resolved: &str,
    file: Option<&str>,
    via: &str,
    score: Option<f32>,
    yes: bool,
) -> bool {
    let (found, question) = fuzzy_prompt(query, resolved, file, via, score);
    eprintln!("{found}");
    if yes {
        return true;
    }
    if !mur_common::presence::human_stdin() {
        eprintln!(
            "Refusing to auto-run a fuzzy-matched workflow non-interactively. \
             Re-run with the exact name, `--prompt` to inspect, or `--yes` to confirm."
        );
        return false;
    }
    eprint!("{question}");
    let _ = io::stderr().flush();
    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
    let ok = matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes");
    if !ok {
        eprintln!("Aborted.");
    }
    ok
}

/// Exact-name lookup for a workflow skill that can run unattended: `category:
/// Workflow` with a `content.procedure` to execute.
///
/// `workflow run` and `workflow schedule set` share this so a name that can be
/// scheduled is a name that will actually run. Deliberately exact-match only —
/// the fuzzy paths in `cmd_workflow_run` need a human to confirm, which a cron
/// or launchd fire has no way to obtain.
///
/// A skill of that name that cannot be read is an error: taken for a missing
/// one, a workflow file with the same `name:` would run in its place.
fn find_workflow_skill(mur_dir: &std::path::Path, name: &str) -> Result<Option<LoadedSkill>> {
    let skills = mur_dir.join("skills");
    let found = crate::retrieve::skill_candidates::load_skill_candidates(&skills, mur_dir)
        .with_context(|| format!("Failed to read skills in {}", skills.display()))?
        .into_iter()
        .find(|s| {
            s.manifest.name == name
                && s.manifest.category == mur_common::skill::types::Category::Workflow
                && s.manifest.content.procedure.is_some()
        });
    if found.is_none() {
        // The loader above skips a skill it cannot read. Its directory has its name.
        let path = skills.join(name).join("skill.yaml");
        if is_present(&path) {
            let yaml = std::fs::read_to_string(&path)
                .with_context(|| format!("Failed to read skill: {}", path.display()))?;
            mur_common::skill::parser::parse_canonical(&yaml)
                .with_context(|| format!("Failed to parse skill: {}", path.display()))?;
        }
    }
    Ok(found)
}

/// Execute a workflow skill's DAG procedure.
async fn run_workflow_skill(
    mur_dir: &std::path::Path,
    skill: &LoadedSkill,
    yes: bool,
    channel: Option<String>,
    channel_new: bool,
) -> Result<()> {
    let Some(procedure) = &skill.manifest.content.procedure else {
        eprintln!(
            "Skill `{}` is category:Workflow but has no `content.procedure`",
            skill.manifest.name
        );
        return Ok(());
    };
    // Resolve channel_id: --channel-new creates a fresh channel,
    // --channel uses an existing one.
    let channel_id = if channel_new {
        let svc = mur_channel::ChannelService::open(mur_dir)?;
        let ch = svc.create_for_workflow(
            &skill.manifest.name,
            mur_channel::service::ChannelOwner::Legacy,
        )?;
        eprintln!("# channel: {}", ch.id);
        Some(ch.id)
    } else {
        channel
    };
    // #1607: gate `delegate_to` members before the first step (channel runs
    // only — without a channel those steps never dial anyone).
    let procedure = crate::executor::delegation::workflow::prepare_procedure(
        mur_dir,
        procedure,
        channel_id.as_deref(),
        &std::env::current_dir()?,
        crate::hitl::gate::GatePolicy {
            yes,
            unanswered: crate::executor::dag::default_unanswered(),
            auto_approve_tiers: vec![],
        },
    )
    .await?;
    let opts = crate::executor::dag::DagExecOptions {
        yes,
        device_id: "cli".to_string(),
        trigger: "manual",
        channel_id,
        run_id: format!("run-{}", uuid::Uuid::now_v7()),
        run_kind: Some(crate::run_status::RunKind::Workflow),
        run_label: skill.manifest.name.clone(),
        ..Default::default()
    };
    let output =
        crate::executor::dag::execute_dag(mur_dir, &skill.manifest.name, &procedure, &opts).await?;
    if output.exit_code != 0 {
        std::process::exit(output.exit_code);
    }
    // Not a success: `mur workflow run x && deploy` must not go on (#3313).
    anyhow::ensure!(
        output.status != mur_common::pipeline::PipelineStatus::Stopped,
        "workflow `{}` was stopped before it finished",
        skill.manifest.name
    );
    Ok(())
}

/// Run a workflow — output as executable prompt for AI consumption.
/// Accepts exact name, semantic query, or pipeline expression (w1 | w2 && w3, w4).
/// Names in a pipeline expression must be exact.
pub(crate) async fn cmd_workflow_run(
    query: &str,
    fail_fast: bool,
    prompt: bool,
    yes: bool,
    channel: Option<String>,
    channel_new: bool,
) -> Result<()> {
    use crate::store::embedding::{EmbeddingConfig, embed};
    use crate::store::vector::LanceDbStore as VectorStore;
    use mur_common::pipeline::{has_pipeline_syntax, parse_pipeline_expr};

    // Detect pipeline syntax and delegate to PipelineExecutor
    if has_pipeline_syntax(query) {
        let expr = parse_pipeline_expr(query)
            .map_err(|e| anyhow::anyhow!("pipeline parse error: {}", e))?;
        let store = WorkflowYamlStore::default_store()?;
        let executor = crate::executor::pipeline::PipelineExecutor::new(store)
            .with_fail_fast(fail_fast)
            .with_yes(yes);
        let output = executor.execute(&expr, None).await?;
        if output.exit_code != 0 {
            eprintln!(
                "Pipeline finished with exit code {} ({})",
                output.exit_code, output.workflow_id
            );
        }
        return Ok(());
    }

    let store = WorkflowYamlStore::default_store()?;

    // Exact workflow-skill match, BEFORE the fuzzy searches below. A scheduled
    // run has no TTY, so if semantic search claimed this name first the fuzzy
    // confirm would refuse it and the fire would be a silent no-op. A workflow
    // file of the same name still comes first.
    let mur_dir = crate::paths::mur_root(None);
    if !store.exists(query)
        && let Some(skill) = find_workflow_skill(&mur_dir, query)?
    {
        if prompt {
            eprintln!("# {} — {}", skill.manifest.name, skill.manifest.description);
        } else {
            run_workflow_skill(&mur_dir, &skill, yes, channel, channel_new).await?;
        }
        return Ok(());
    }

    // An exact name never falls through to the searches below: not when it is
    // only the `name:` inside a file, and not when its file does not load.
    if let Some((_, w)) = store.resolve(query)? {
        if prompt {
            print_workflow_prompt(&w);
        } else {
            let executor = crate::executor::pipeline::PipelineExecutor::new(store)
                .with_fail_fast(fail_fast)
                .with_yes(yes);
            let output = executor.run_workflow(&w, None).await?;
            if output.exit_code != 0 {
                std::process::exit(output.exit_code);
            }
        }
        return Ok(());
    }

    // Semantic search
    let index_path = crate::paths::mur_root(None).join("index");

    // The workflow itself, not its name: what is confirmed is what runs.
    let mut best = None;
    // Track HOW we resolved a non-exact match, so we can confirm before executing.
    let mut match_via = "match";
    let mut match_score: Option<f32> = None;

    if index_path.exists() {
        let cfg = crate::store::config::load_config()?;
        let config = EmbeddingConfig::from_config(&cfg);
        if let Ok(query_embedding) = embed(query, &config).await {
            let vector_store =
                VectorStore::open(&index_path, cfg.embedding.dimensions as i32).await?;
            let results = vector_store
                .search(&query_embedding, 1, Some("workflow"))
                .await
                .map_err(|e| {
                    crate::store::vector::unreadable::hinted(
                        e,
                        crate::store::vector::unreadable::hint::PATTERNS,
                    )
                })?;
            if let Some(r) = results.first()
                && r.similarity > 0.6
            {
                // The index holds the `name:` inside the file, not the file name.
                best = store.named(&r.name)?;
                if best.is_some() {
                    match_via = "semantic search";
                    match_score = Some(r.similarity);
                } else {
                    eprintln!(
                        "⚠ The search index is out of date: its closest match, \"{}\", no longer loads. \
                         Matching by keyword instead. Run `mur reindex` to update it.",
                        inline(&r.name)
                    );
                }
            }
        }
    }

    // Fallback: keyword search
    if best.is_none() {
        let all = store.list_files()?;
        let q = query.to_lowercase();
        if let Some(w) = all.into_iter().find(|(_, w)| {
            let text = format!("{} {} {}", w.name, w.description, w.tools.join(" ")).to_lowercase();
            text.contains(&q)
        }) {
            best = Some(w);
            match_via = "keyword match";
        }
    }

    match best {
        Some((file, w)) => {
            if prompt {
                print_workflow_prompt(&w);
            } else if !confirm_fuzzy_run(query, &w.name, Some(&file), match_via, match_score, yes) {
                return Ok(());
            } else {
                let executor = crate::executor::pipeline::PipelineExecutor::new(store)
                    .with_fail_fast(fail_fast)
                    .with_yes(yes);
                let output = executor.run_workflow(&w, None).await?;
                if output.exit_code != 0 {
                    std::process::exit(output.exit_code);
                }
            }
        }
        None => {
            // Fuzzy fallback: a category:Workflow skill whose name overlaps the
            // query. Exact matches already returned above.
            let candidates = crate::retrieve::skill_candidates::load_skill_candidates(
                &mur_dir.join("skills"),
                &mur_dir,
            )
            .unwrap_or_default();
            if let Some(matched) = candidates.iter().find(|s| {
                s.manifest.category == mur_common::skill::types::Category::Workflow
                    && (s.manifest.name.contains(query) || query.contains(&s.manifest.name))
            }) {
                if prompt {
                    eprintln!(
                        "# {} — {}",
                        matched.manifest.name, matched.manifest.description
                    );
                    return Ok(());
                }
                if !confirm_fuzzy_run(
                    query,
                    &matched.manifest.name,
                    None,
                    "skill match",
                    None,
                    yes,
                ) {
                    return Ok(());
                }
                run_workflow_skill(&mur_dir, matched, yes, channel, channel_new).await?;
                return Ok(());
            }

            // No skill match either.
            eprintln!("No matching workflow found for: {}", query);
            eprintln!("Available workflows:");
            let all = store.list_all()?;
            for w in &all {
                eprintln!("  {} — {}", w.name, w.description);
            }
        }
    }

    Ok(())
}

/// Print a workflow as an executable prompt for AI.
fn print_workflow_prompt(w: &mur_common::workflow::Workflow) {
    println!("# Workflow: {}\n", w.name);
    println!("{}\n", w.description);

    if !w.variables.is_empty() {
        println!("## Variables\n");
        for v in &w.variables {
            let req = if v.required { "required" } else { "optional" };
            let default = v.default.as_deref().unwrap_or("-");
            println!(
                "- `{}` ({}, {}): {} — default: `{}`",
                v.name,
                v.var_type,
                req,
                v.description.as_deref().unwrap_or(""),
                default
            );
        }
        println!();
    }

    if !w.tools.is_empty() {
        println!("## Tools\n");
        for t in &w.tools {
            println!("- {}", t);
        }
        println!();
    }

    if !w.steps.is_empty() {
        println!("## Steps\n");
        println!("Execute these steps in order:\n");
        for step in &w.steps {
            if let Some(cmd) = &step.command {
                println!("{}. {} (`{}`)", step.order, step.description, cmd);
            } else {
                println!("{}. {}", step.order, step.description);
            }
        }
        println!();
    }

    if !w.trigger.is_empty() {
        println!("## Trigger\n");
        println!("{}\n", w.trigger);
    }
}

#[cfg(test)]
mod tests;
