//! Pipeline executor — runs `PipelineExpr` trees.
//!
//! Phase 3: Full parallel execution with output merging and fail-fast.
//! `{{input}}` template variables are substituted with piped input.
//! Pipe passes output_text forward. Sequential gates on exit_code.
//! Parallel spawns all branches concurrently via tokio::spawn.

use std::borrow::Cow;
use std::io::IsTerminal;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Instant;

use anyhow::Result;
use futures::Future;
use mur_common::hitl::shown::{escape, inline};
use mur_common::pipeline::{PipelineExpr, PipelineOutput, PipelineStatus, inject_input};
use tokio_util::sync::CancellationToken;

/// Type alias for the result vector from `tokio::spawn` join_all in parallel execution.
type ParallelJoinResults =
    Vec<std::result::Result<(String, Result<PipelineOutput>, f64), tokio::task::JoinError>>;

use crate::store::workflow_yaml::WorkflowYamlStore;

/// What a person is asked before a step that needs approval runs. The command
/// is whole, on its own indented lines, and escaped: a `\r` or an ANSI erase in
/// either text could otherwise hide the command that is about to run.
fn approval_prompt(order: u32, description: &str, cmd: &str) -> String {
    format!(
        "  Step {order} needs approval: {}\n  It runs:\n    {}\n  Run it? [y/N] ",
        inline(description),
        indented(cmd)
    )
}

/// The line that opens a run. It comes before every approval prompt, so a name
/// left raw could restyle or hide the prompts below it.
fn running_line(name: &str) -> String {
    format!("▶ Running workflow: {}", inline(name))
}

/// What a step without a command shows. Later lines are indented, so its text
/// cannot pass for the approval prompt of the step after it.
fn prompt_step_line(order: u32, description: &str) -> String {
    format!("  Step {order}: {}", indented(description))
}

/// `s` escaped, with its later lines indented under the first.
pub(super) fn indented(s: &str) -> String {
    escape(s).replace('\n', "\n    ")
}

/// What a step's output looks like on a terminal where an approval prompt may
/// follow. Control characters are escaped, because one left raw (conceal, an
/// unfinished OSC string, a scroll region) would still apply to that prompt.
/// It ends its line, so the prompt starts on a line of its own.
fn terminal_output(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let mut out = String::with_capacity(text.len() + 1);
    for c in text.chars() {
        if c.is_control() && c != '\n' && c != '\t' {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// `text` as it is printed to a stream. Only a terminal that may still show an
/// approval prompt gets it escaped: a file or a pipe gets the exact output, and
/// so does a run that asks nothing there (`may_ask` is false).
fn shown_output(text: &str, may_ask: bool, to_terminal: bool) -> Cow<'_, str> {
    if to_terminal && may_ask {
        Cow::Owned(terminal_output(text))
    } else {
        Cow::Borrowed(text)
    }
}

pub(super) fn print_stdout(text: &str, may_ask: bool) {
    let to_terminal = std::io::stdout().is_terminal();
    print!("{}", shown_output(text, may_ask, to_terminal));
}

pub(super) fn print_stderr(text: &str, may_ask: bool) {
    let to_terminal = std::io::stderr().is_terminal();
    eprint!("{}", shown_output(text, may_ask, to_terminal));
}

/// Executes pipeline expressions against the workflow store.
#[derive(Clone)]
pub struct PipelineExecutor {
    store: WorkflowYamlStore,
    /// When true, cancel remaining parallel branches on first failure.
    fail_fast: bool,
    /// When true, auto-approve steps marked `needs_approval` (the `--yes` flag).
    yes: bool,
    /// Cancellation token for cooperative cancellation in fail-fast mode.
    cancel: CancellationToken,
}

impl PipelineExecutor {
    pub fn new(store: WorkflowYamlStore) -> Self {
        Self {
            store,
            fail_fast: false,
            yes: false,
            cancel: CancellationToken::new(),
        }
    }

    /// Auto-approve `needs_approval` steps (the `--yes` flag).
    pub fn with_yes(mut self, yes: bool) -> Self {
        self.yes = yes;
        self
    }

    pub fn with_fail_fast(mut self, fail_fast: bool) -> Self {
        self.fail_fast = fail_fast;
        self
    }

    /// Execute a pipeline expression tree, optionally with piped input.
    /// Uses Box::pin to handle async recursion.
    /// Checks the cancellation token before each step (for fail-fast support).
    pub fn execute(
        &self,
        expr: &PipelineExpr,
        input: Option<PipelineOutput>,
    ) -> Pin<Box<dyn Future<Output = Result<PipelineOutput>> + Send + '_>> {
        let expr = expr.clone();
        Box::pin(async move {
            // Check cancellation before starting
            if self.cancel.is_cancelled() {
                return Ok(PipelineOutput {
                    workflow_id: "cancelled".into(),
                    status: PipelineStatus::Skipped,
                    output_text: Some("cancelled by fail-fast".into()),
                    output_data: None,
                    exit_code: 1,
                    duration_ms: 0,
                    tokens_used: 0,
                });
            }

            match expr {
                PipelineExpr::Single(id) => self.run_single(&id, input).await,

                PipelineExpr::Pipe(left, right) => {
                    let left_output = self.execute(&left, input).await?;
                    if left_output.status != PipelineStatus::Success {
                        return Ok(left_output);
                    }
                    self.execute(&right, Some(left_output)).await
                }

                PipelineExpr::Sequential(left, right) => {
                    let left_output = self.execute(&left, input).await?;
                    if left_output.exit_code != 0 {
                        return Ok(left_output);
                    }
                    self.execute(&right, None).await
                }

                PipelineExpr::Parallel(exprs) => self.run_parallel(&exprs).await,
            }
        })
    }

    /// Run `work`, or give `None` once fail-fast has cancelled this run. Work
    /// that has not begun by then does not begin.
    async fn unless_cancelled<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => None,
            done = work => Some(done),
        }
    }

    /// Run a single workflow by name/ID.
    ///
    /// - Substitutes `{{input}}` in step descriptions and commands with piped input.
    /// - Executes shell commands and captures stdout as output.
    /// - For prompt-only steps (no command), the description becomes output.
    /// - The last step's output becomes the workflow's `PipelineOutput.output_text`.
    async fn run_single(&self, id: &str, input: Option<PipelineOutput>) -> Result<PipelineOutput> {
        let start = Instant::now();

        // Look up workflow (exact match, then keyword fallback)
        let workflow = match self.store.get(id) {
            Ok(w) => w,
            Err(_) => {
                let all = self.store.list_all()?;
                let q = id.to_lowercase();
                match all.into_iter().find(|w| {
                    let text = format!("{} {} {}", w.name, w.description, w.tools.join(" "))
                        .to_lowercase();
                    text.contains(&q)
                }) {
                    Some(w) => w,
                    None => {
                        let duration_ms = start.elapsed().as_millis() as u64;
                        eprintln!("Pipeline: workflow not found: {}", id);
                        return Ok(PipelineOutput {
                            workflow_id: id.to_string(),
                            status: PipelineStatus::Failed,
                            output_text: Some(format!("workflow not found: {}", id)),
                            output_data: None,
                            exit_code: 1,
                            duration_ms,
                            tokens_used: 0,
                        });
                    }
                }
            }
        };

        // Extract input text for {{input}} substitution
        let input_text = input.as_ref().and_then(|p| p.output_text.as_deref());

        eprintln!("{}", running_line(&workflow.name));

        // If no steps, output the description (with {{input}} substituted)
        if workflow.steps.is_empty() {
            let desc = inject_input(&workflow.description, input_text);
            print_stdout(&format!("{desc}\n"), !self.yes);
            let duration_ms = start.elapsed().as_millis() as u64;
            return Ok(PipelineOutput {
                workflow_id: workflow.name.clone(),
                status: PipelineStatus::Success,
                output_text: Some(desc),
                output_data: None,
                exit_code: 0,
                duration_ms,
                tokens_used: 0,
            });
        }

        // Execute steps in order, capturing output from each
        let mut last_output = String::new();
        let mut last_exit_code = 0i32;

        for step in &workflow.steps {
            let description = inject_input(&step.description, input_text);

            if let Some(ref cmd_template) = step.command {
                // Shell step: substitute {{input}} and execute
                let cmd = inject_input(cmd_template, input_text);

                // Honor `needs_approval`: gate side-effecting steps unless `--yes`.
                // (Previously the pipeline executor ran every step unconditionally,
                // ignoring needs_approval — so `--yes` was a no-op on this path.)
                if step.needs_approval && !self.yes {
                    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                        let prompt = approval_prompt(step.order, &description, &cmd);
                        let answer = super::ask::ask_on_terminal(prompt);
                        let Some(approved) = self.unless_cancelled(answer).await else {
                            return Ok(cancelled_step(&workflow.name, step.order, start));
                        };
                        if !approved {
                            eprintln!("  Step {} skipped (not approved)", step.order);
                            continue;
                        }
                    } else {
                        eprintln!(
                            "  Step {}: needs_approval — skipped (use `--yes` to auto-approve)",
                            step.order
                        );
                        continue;
                    }
                }

                eprintln!(
                    "  Step {}: {} (`{}`)",
                    step.order,
                    inline(&description),
                    inline(&cmd)
                );

                let mut command = tokio::process::Command::new("sh");
                command
                    .arg("-c")
                    .arg(&cmd)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                // `output()` starts the command when called, not when polled,
                // so call it inside the race.
                let run = async move { command.output().await };
                let Some(cmd_result) = self.unless_cancelled(run).await else {
                    return Ok(cancelled_step(&workflow.name, step.order, start));
                };

                match cmd_result {
                    Ok(output) => {
                        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                        let stderr = String::from_utf8_lossy(&output.stderr);

                        print_stdout(&stdout, !self.yes);
                        print_stderr(&stderr, !self.yes);

                        last_exit_code = output.status.code().unwrap_or(1);
                        last_output = stdout;

                        if last_exit_code != 0 {
                            match step.on_failure {
                                mur_common::workflow::FailureAction::Abort => {
                                    eprintln!(
                                        "  Step {} failed (exit {}), aborting workflow",
                                        step.order, last_exit_code
                                    );
                                    break;
                                }
                                mur_common::workflow::FailureAction::Skip => {
                                    eprintln!(
                                        "  Step {} failed (exit {}), skipping",
                                        step.order, last_exit_code
                                    );
                                    last_exit_code = 0; // Reset for next step
                                    continue;
                                }
                                mur_common::workflow::FailureAction::Retry => {
                                    // Simple single retry
                                    eprintln!("  Step {} failed, retrying once...", step.order);
                                    if let Ok(retry) = tokio::process::Command::new("sh")
                                        .arg("-c")
                                        .arg(&cmd)
                                        .stdout(Stdio::piped())
                                        .stderr(Stdio::piped())
                                        .output()
                                        .await
                                    {
                                        last_exit_code = retry.status.code().unwrap_or(1);
                                        last_output =
                                            String::from_utf8_lossy(&retry.stdout).to_string();
                                        print_stdout(&last_output, !self.yes);
                                        if last_exit_code != 0 {
                                            eprintln!(
                                                "  Step {} retry failed (exit {}), aborting",
                                                step.order, last_exit_code
                                            );
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("  Step {} exec error: {}", step.order, e);
                        last_exit_code = 1;
                        last_output = format!("exec error: {}", e);
                        break;
                    }
                }
            } else {
                // Prompt-only step (no command): description is the output
                eprintln!("{}", prompt_step_line(step.order, &description));
                last_output = description;
            }
        }

        // Trim trailing whitespace from captured output
        let output_text = last_output.trim_end().to_string();

        // Try to parse as JSON for structured data
        let output_data = serde_json::from_str::<serde_json::Value>(&output_text).ok();

        let status = if last_exit_code == 0 {
            PipelineStatus::Success
        } else {
            PipelineStatus::Failed
        };

        let duration_ms = start.elapsed().as_millis() as u64;
        Ok(PipelineOutput {
            workflow_id: workflow.name.clone(),
            status,
            output_text: Some(output_text),
            output_data,
            exit_code: last_exit_code,
            duration_ms,
            tokens_used: 0,
        })
    }

    /// Run branches in parallel via tokio::spawn, collect and merge results.
    ///
    /// Output merging:
    /// - `output_text`: join branch outputs with `---` separator
    /// - `exit_code`: 0 only if ALL branches succeed, else first non-zero
    /// - `duration_ms`: max of all branches (wall-clock time)
    /// - `output_data`: merged into a JSON array if multiple branches produce data
    ///
    /// When `fail_fast` is true, cancels remaining branches on first failure.
    async fn run_parallel(&self, exprs: &[PipelineExpr]) -> Result<PipelineOutput> {
        let start = Instant::now();

        // Each branch gets its own child executor sharing the same cancel token
        let mut handles = Vec::with_capacity(exprs.len());
        for expr in exprs {
            let mut branch_executor = self.clone();
            // Share the parent cancel token so fail-fast propagates
            branch_executor.cancel = self.cancel.clone();
            let expr = expr.clone();
            let branch_label = expr_label(&expr);

            eprintln!("⏳ [parallel] Starting: {}", branch_label);

            handles.push(tokio::spawn(async move {
                let branch_start = Instant::now();
                let result = branch_executor.execute(&expr, None).await;
                let elapsed = branch_start.elapsed().as_secs_f64();
                (branch_label, result, elapsed)
            }));
        }

        if self.fail_fast {
            // Fail-fast: process results as they complete
            self.run_parallel_fail_fast(handles, start).await
        } else {
            // Wait for all
            let results = futures::future::join_all(handles).await;
            self.merge_parallel_results(results, start)
        }
    }

    /// Fail-fast parallel: cancel remaining on first failure.
    async fn run_parallel_fail_fast(
        &self,
        handles: Vec<tokio::task::JoinHandle<(String, Result<PipelineOutput>, f64)>>,
        start: Instant,
    ) -> Result<PipelineOutput> {
        use futures::StreamExt;
        use futures::stream::FuturesUnordered;

        let mut futs: FuturesUnordered<_> = handles.into_iter().collect();
        let mut outputs: Vec<(String, PipelineOutput)> = Vec::new();
        let mut first_error: Option<PipelineOutput> = None;

        while let Some(join_result) = futs.next().await {
            match join_result {
                Ok((label, Ok(output), elapsed)) => {
                    if output.exit_code != 0 {
                        eprintln!("❌ [parallel] Failed: {} ({:.1}s)", label, elapsed);
                        if first_error.is_none() {
                            first_error = Some(output.clone());
                            // Cancel remaining branches
                            self.cancel.cancel();
                            eprintln!("⚡ [parallel] Fail-fast: cancelling remaining branches");
                        }
                        outputs.push((label, output));
                    } else {
                        eprintln!("✅ [parallel] Done: {} ({:.1}s)", label, elapsed);
                        outputs.push((label, output));
                    }
                }
                Ok((label, Err(e), elapsed)) => {
                    eprintln!("❌ [parallel] Failed: {} ({:.1}s) — {}", label, elapsed, e);
                    let err_output = PipelineOutput {
                        workflow_id: label.clone(),
                        status: PipelineStatus::Failed,
                        output_text: Some(format!("Error: {}", e)),
                        output_data: None,
                        exit_code: 1,
                        duration_ms: (elapsed * 1000.0) as u64,
                        tokens_used: 0,
                    };
                    if first_error.is_none() {
                        first_error = Some(err_output.clone());
                        self.cancel.cancel();
                        eprintln!("⚡ [parallel] Fail-fast: cancelling remaining branches");
                    }
                    outputs.push((label, err_output));
                }
                Err(e) => {
                    let err_output = PipelineOutput {
                        workflow_id: "join-error".into(),
                        status: PipelineStatus::Failed,
                        output_text: Some(format!("Task join error: {}", e)),
                        output_data: None,
                        exit_code: 1,
                        duration_ms: 0,
                        tokens_used: 0,
                    };
                    if first_error.is_none() {
                        first_error = Some(err_output.clone());
                        self.cancel.cancel();
                    }
                    outputs.push(("join-error".into(), err_output));
                }
            }
        }

        // Merge collected outputs
        self.build_merged_output(outputs, start)
    }

    /// Merge results from join_all (non-fail-fast path).
    fn merge_parallel_results(
        &self,
        results: ParallelJoinResults,
        start: Instant,
    ) -> Result<PipelineOutput> {
        let mut outputs: Vec<(String, PipelineOutput)> = Vec::new();

        for result in results {
            match result {
                Ok((label, Ok(output), elapsed)) => {
                    if output.exit_code != 0 {
                        eprintln!("❌ [parallel] Failed: {} ({:.1}s)", label, elapsed);
                    } else {
                        eprintln!("✅ [parallel] Done: {} ({:.1}s)", label, elapsed);
                    }
                    outputs.push((label, output));
                }
                Ok((label, Err(e), elapsed)) => {
                    eprintln!("❌ [parallel] Failed: {} ({:.1}s) — {}", label, elapsed, e);
                    outputs.push((
                        label.clone(),
                        PipelineOutput {
                            workflow_id: label,
                            status: PipelineStatus::Failed,
                            output_text: Some(format!("Error: {}", e)),
                            output_data: None,
                            exit_code: 1,
                            duration_ms: (elapsed * 1000.0) as u64,
                            tokens_used: 0,
                        },
                    ));
                }
                Err(e) => {
                    outputs.push((
                        "join-error".into(),
                        PipelineOutput {
                            workflow_id: "join-error".into(),
                            status: PipelineStatus::Failed,
                            output_text: Some(format!("Task join error: {}", e)),
                            output_data: None,
                            exit_code: 1,
                            duration_ms: 0,
                            tokens_used: 0,
                        },
                    ));
                }
            }
        }

        self.build_merged_output(outputs, start)
    }

    /// Build a single merged PipelineOutput from collected branch outputs.
    fn build_merged_output(
        &self,
        outputs: Vec<(String, PipelineOutput)>,
        start: Instant,
    ) -> Result<PipelineOutput> {
        let mut texts: Vec<String> = Vec::new();
        let mut data_entries: Vec<serde_json::Value> = Vec::new();
        let mut workflow_ids: Vec<String> = Vec::new();
        let mut first_nonzero_exit: Option<i32> = None;
        let mut max_duration: u64 = 0;

        for (_label, output) in &outputs {
            workflow_ids.push(output.workflow_id.clone());
            if output.exit_code != 0 && first_nonzero_exit.is_none() {
                first_nonzero_exit = Some(output.exit_code);
            }
            if output.duration_ms > max_duration {
                max_duration = output.duration_ms;
            }
            if let Some(text) = &output.output_text
                && !text.is_empty()
            {
                texts.push(text.clone());
            }
            if let Some(data) = &output.output_data {
                data_entries.push(data.clone());
            }
        }

        let exit_code = first_nonzero_exit.unwrap_or(0);
        let status = if exit_code == 0 {
            PipelineStatus::Success
        } else {
            PipelineStatus::Failed
        };

        let output_text = if texts.is_empty() {
            None
        } else {
            Some(texts.join("\n---\n"))
        };

        let output_data = match data_entries.len() {
            0 => None,
            1 => Some(data_entries.into_iter().next().unwrap()),
            _ => Some(serde_json::Value::Array(data_entries)),
        };

        // Use wall-clock time from start for total duration
        let duration_ms = start.elapsed().as_millis() as u64;

        Ok(PipelineOutput {
            workflow_id: workflow_ids.join(","),
            status,
            output_text,
            output_data,
            exit_code,
            duration_ms,
            tokens_used: 0,
        })
    }
}

/// The result of a workflow that fail-fast stopped at step `order`.
fn cancelled_step(workflow: &str, order: u32, start: Instant) -> PipelineOutput {
    eprintln!("  Step {order} cancelled by fail-fast");
    PipelineOutput {
        workflow_id: workflow.to_string(),
        status: PipelineStatus::Skipped,
        output_text: Some("cancelled by fail-fast".into()),
        output_data: None,
        exit_code: 1,
        duration_ms: start.elapsed().as_millis() as u64,
        tokens_used: 0,
    }
}

/// Extract a human-readable label from a pipeline expression (for progress messages).
fn expr_label(expr: &PipelineExpr) -> String {
    match expr {
        PipelineExpr::Single(id) => id.clone(),
        PipelineExpr::Pipe(left, right) => {
            format!("{} | {}", expr_label(left), expr_label(right))
        }
        PipelineExpr::Sequential(left, right) => {
            format!("{} && {}", expr_label(left), expr_label(right))
        }
        PipelineExpr::Parallel(exprs) => {
            let labels: Vec<String> = exprs.iter().map(expr_label).collect();
            labels.join(", ")
        }
    }
}

#[cfg(test)]
mod tests;
