//! Running one step's own work — a command, or an intent printed for a
//! human — with no channel bookkeeping. Split out of `step.rs`.

use super::*;
use crate::executor::pipeline::indented;
use mur_common::hitl::shown::inline;

/// The command `step` runs, with its variables and piped input filled in.
/// The approval prompt shows this same text, so what a person approves is what
/// runs.
pub(super) fn resolved_command(step: &ProcedureStep, opts: &DagExecOptions<'_>) -> Option<String> {
    // Variable substitution: {{var_name}} → value
    let mut cmd = step.command.clone()?;
    for (name, value) in &opts.variables {
        cmd = cmd.replace(&format!("{{{{{name}}}}}"), value);
    }
    // Piped input: {{input}}
    let input_text = opts
        .input
        .as_ref()
        .and_then(|o| o.output_text.as_deref())
        .filter(|t| !t.is_empty());
    Some(inject_input(&cmd, input_text))
}

/// Core step execution: run `command` (see [`resolved_command`]) and return
/// the result.
pub(super) async fn execute_step_inner(
    step: &ProcedureStep,
    command: Option<String>,
    opts: &DagExecOptions<'_>,
    step_index: usize,
) -> StepResult {
    let start = std::time::Instant::now();

    // ── Command-mode ──
    if let Some(cmd_string) = command {
        // Dedent and normalize for display.
        let display_cmd = cmd_string.trim();
        eprintln!(
            "  Step {}: {} (`{}`)",
            step.id.as_deref().unwrap_or(&step_index.to_string()),
            inline(&step.description),
            inline(display_cmd)
        );

        // Build command with optional timeout.
        let cmd_result = {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c")
                .arg(&cmd_string)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            match step.timeout_secs {
                Some(secs) => match tokio_timeout(Duration::from_secs(secs), cmd.output()).await {
                    Ok(Ok(out)) => Some(out),
                    Ok(Err(e)) => {
                        eprintln!(
                            "  Step {} exec error: {}",
                            step.id.as_deref().unwrap_or(&step_index.to_string()),
                            e
                        );
                        return StepResult {
                            exit_code: 1,
                            output_text: format!("exec error: {e}"),
                            duration_ms: start.elapsed().as_millis() as u64,
                            failed_step: Some(step.description.clone()),
                            success: false,
                            blocked: false,
                            stopped: false,
                            cancel_refused: false,
                            usage: TokenUsage::default(),
                        };
                    }
                    Err(_) => {
                        eprintln!(
                            "  Step {} timed out after {secs}s",
                            step.id.as_deref().unwrap_or(&step_index.to_string())
                        );
                        return StepResult {
                            exit_code: -1,
                            output_text: "timeout".to_string(),
                            duration_ms: start.elapsed().as_millis() as u64,
                            failed_step: Some(step.description.clone()),
                            success: false,
                            blocked: false,
                            stopped: false,
                            cancel_refused: false,
                            usage: TokenUsage::default(),
                        };
                    }
                },
                None => match cmd.output().await {
                    Ok(out) => Some(out),
                    Err(e) => {
                        eprintln!(
                            "  Step {} exec error: {}",
                            step.id.as_deref().unwrap_or(&step_index.to_string()),
                            e
                        );
                        return StepResult {
                            exit_code: 1,
                            output_text: format!("exec error: {e}"),
                            duration_ms: start.elapsed().as_millis() as u64,
                            failed_step: Some(step.description.clone()),
                            success: false,
                            blocked: false,
                            stopped: false,
                            cancel_refused: false,
                            usage: TokenUsage::default(),
                        };
                    }
                },
            }
        };

        let output = cmd_result.unwrap();

        let stderr_str = String::from_utf8_lossy(&output.stderr).to_string();
        let stdout_str = String::from_utf8_lossy(&output.stdout).to_string();
        if !stderr_str.is_empty() {
            eprint!("{}", stderr_str);
        }
        if !stdout_str.is_empty() {
            print!("{}", stdout_str);
        }

        let exit_code = output.status.code().unwrap_or(1);

        // Handle on_failure if exit_code != 0 (caller decides Abort/Skip/Retry).
        StepResult {
            exit_code,
            output_text: stdout_str,
            duration_ms: start.elapsed().as_millis() as u64,
            failed_step: if exit_code != 0 {
                Some(step.description.clone())
            } else {
                None
            },
            success: exit_code == 0,
            blocked: false,
            stopped: false,
            cancel_refused: false,
            usage: TokenUsage::default(),
        }
    } else {
        // ── Intent-mode (no command) ──
        // A delegate step lands here only without a channel; say so on the
        // line itself so the output does not read as if the member ran.
        let not_delegated = if is_undelegated(step, opts) {
            format!(
                " [not delegated to {}: no channel]",
                step.delegate_to.as_deref().unwrap_or_default()
            )
        } else {
            String::new()
        };
        eprintln!(
            "  Step {}: {} {}{not_delegated}",
            step.id.as_deref().unwrap_or(&step_index.to_string()),
            indented(&step.description),
            step.tool
                .as_deref()
                .map(|t| format!("(tool: {})", inline(t)))
                .unwrap_or_default()
        );
        StepResult {
            exit_code: 0,
            output_text: step.description.clone(),
            duration_ms: start.elapsed().as_millis() as u64,
            failed_step: None,
            success: true,
            blocked: false,
            stopped: false,
            cancel_refused: false,
            usage: TokenUsage::default(),
        }
    }
}
