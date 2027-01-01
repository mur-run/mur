//! Why the agentic loop ended a turn before the model did.

/// Why the agentic loop stopped short of a natural end-turn. Carried out of the
/// loop into the task's `usage` JSON so callers can tell a clean completion from
/// a budget-truncated one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoopStop {
    /// `ITERATION_CEILING` — a runaway, not a budget.
    IterationCeiling,
    LoopDetected,
    Deadline,
    Stuck,
    /// The model kept calling a tool that was withdrawn this turn. Every such
    /// call is refused without running anything, so further iterations cannot
    /// make progress — and the doom-loop detector will not catch it quickly,
    /// because it fingerprints (tool, ARGS, result) and a model that varies
    /// its arguments produces a fresh fingerprint each time. That is how a
    /// withdrawn `bash` still burned 54 iterations on 2026-09-13.
    ToolWithdrawn,
    /// Response after response was cut off at the output limit.
    OutputLimit,
    /// The same, but because the context window was full.
    ContextFull,
}

impl LoopStop {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            LoopStop::IterationCeiling => "iteration_ceiling",
            LoopStop::LoopDetected => "loop_detected",
            LoopStop::Deadline => "deadline",
            LoopStop::Stuck => "stuck",
            LoopStop::ToolWithdrawn => "tool_withdrawn",
            LoopStop::OutputLimit => "output_limit",
            LoopStop::ContextFull => "context_full",
        }
    }
}

/// An early, graceful termination of the agentic loop: which budget tripped and
/// how many iterations had completed. `None` (no `LoopExit`) means the model
/// ended the turn naturally.
#[derive(Debug, Clone, Copy)]
pub(super) struct LoopExit {
    pub(super) reason: LoopStop,
    pub(super) iterations: u32,
}
