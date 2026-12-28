//! `mur agent hitl ...` — gate B's remembered approval decisions (#1806),
//! and the approvals a headless turn is waiting on right now (#2085).

use clap::Subcommand;

#[derive(Subcommand, Debug)]
pub enum AgentHitlAction {
    /// List the approval decisions the agent is currently replaying without
    /// asking (newest first): verdict, what was decided, age, expiry.
    List {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// List the calls the approval reviewer released. With `--shadow`, list
    /// what the shadow reviewer would have decided next to what you answered
    /// (newest first). Reads files only; the agent need not be running.
    Releases {
        /// Show shadow verdicts instead of real releases, with a coverage
        /// line: judged / gates recorded, and why the rest were not judged.
        /// Gates no TUI recorded (headless turns, older CLIs) are not counted.
        #[arg(long)]
        shadow: bool,
        /// With --shadow: list the gates the reviewer did not judge (skipped
        /// or not eligible) and their reason codes, instead of the verdicts
        #[arg(long, requires = "shadow")]
        skipped: bool,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Undo one call the approval reviewer released: puts back what it
    /// deleted, and switches the reviewer off for this agent. Works while the
    /// turn is still running; afterwards it names the turn undo. Refuses when
    /// something new was written at a deleted path since.
    Undo {
        /// Id shown with the release
        hitl_id: String,
        /// Replace what was written at those paths after the release
        #[arg(long)]
        force: bool,
    },
    // No subcommand here may be called `reviewer`: clap matches a subcommand
    // name before the AGENT positional, which hid every agent of that name
    // (#3043). An alias would bring the collision back.
    /// The approval reviewer: the mode in force and why it differs from the
    /// configured one, the model, what is sent to it, and any circuit-breaker
    /// trip. Reads files only; the agent need not be running.
    ReviewerStatus,
    /// Run the approval reviewer's offline eval against a model and, if it
    /// releases nothing, sign the record that lets `hitl.reviewer.mode: on`
    /// run with it. The record is per model, not per agent. Calls the model
    /// once per case. Needs your own terminal: an agent cannot sign.
    ReviewerEval {
        /// A `models.yaml` id or role
        model_id: String,
    },
    /// Reports on the approval reviewer's shadow run (spec §10). Reads files
    /// only; the agent need not be running.
    #[command(name = "shadow-report")]
    Reviewer {
        #[command(subcommand)]
        action: AgentHitlReviewerAction,
    },
    /// Forget remembered decisions so the agent asks again. Appends a signed
    /// revocation; nothing is deleted. Needs the agent running.
    Forget {
        /// Hash (or unique prefix) from `mur agent hitl list`
        #[arg(
            required_unless_present_any = ["all", "denies_only"],
            conflicts_with_all = ["all", "denies_only"]
        )]
        hash: Option<String>,
        /// Forget every remembered decision
        #[arg(long, conflicts_with = "denies_only")]
        all: bool,
        /// Forget only remembered denials; remembered allows keep replaying
        #[arg(long)]
        denies_only: bool,
    },
    /// List the tool calls waiting for a human right now — from a
    /// `mur agent send --wait-approval` turn. Needs the agent running.
    Pending {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Approve a waiting tool call so its turn continues. Prints the full
    /// call, secrets included, and asks first. The answer is remembered for
    /// that exact call, like an approval given in chat.
    Approve {
        /// Id (or unique prefix) from `mur agent hitl <agent> pending`
        id: String,
        /// Approve without asking, if the call is still the one with this
        /// hash. Without a terminal, `approve` prints the hash to pass
        #[arg(long, value_name = "HASH")]
        seen: Option<String>,
    },
    /// Deny a waiting tool call. Its turn ends with `hitl_denied`.
    Deny {
        /// Id (or unique prefix) from `mur agent hitl <agent> pending`
        id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum AgentHitlReviewerAction {
    /// Compare the shadow model with a path-only rule over the same eligible
    /// calls, and report how big those calls were.
    Baseline {
        /// Directory names the rule treats as disposable, comma-separated.
        /// Replaces the default list for this run.
        #[arg(long, value_delimiter = ',')]
        disposable: Option<Vec<String>>,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
}
