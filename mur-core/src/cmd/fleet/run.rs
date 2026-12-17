//! `mur fleet run` — one iteration: fan the goal out to each member over the
//! shared channel via the existing DAG executor (delegation), then print replies.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use mur_common::channel::{ChannelActor, EventKind};
use mur_common::fleet::{Job, JobStatus};
use mur_common::parallel::{ParallelConfig, ParallelMode};
use mur_common::skill::manifest::{Procedure, ProcedureStep};

use crate::parallel::partition::{
    planner::{plan_partition, validate_coverage},
    prompt::region_prompt,
};
use crate::parallel::semantic::{SupportedLanguage, extract_units};
use crate::parallel::track::{TrackSet, worktree};

use super::{cancel::end_planning_turn, oneshot_budget::OneShotBudget};
pub use crate::executor::delegation::cwd::RunCwd;
use crate::executor::delegation::cwd::{discover_repo_root, routing_note};

/// Map a fleet run's **channel outcome** to a terminal [`JobStatus`] (#10).
///
/// Reads the last `StateChange` event emitted by THIS run (`seq > since`) and
/// maps its `to` state — this is the authoritative source of a job's terminal
/// status, replacing the old behaviour of trusting the yaml's declared
/// `status:`. Returns `None` when the run recorded no terminal StateChange
/// (e.g. an empty DAG, a run with no channel routing, or a crash before the
/// executor's `emit_final`), in which case the caller falls back to the raw
/// `exec_result`.
///
/// Mapping (channel `ChannelState` → `JobStatus`):
/// - `completed` → `Done`
/// - `failed`    → `Failed`
/// - `canceled` / `rejected` → `Canceled`
///
/// Non-terminal states (`working`, `submitted`, `input-required`, `stale`) are
/// ignored: they are never a run's *final* word, so we keep scanning and, if
/// nothing terminal is found, return `None`.
fn job_status_from_channel(
    events: &[mur_common::channel::ChannelEvent],
    since: u64,
) -> Option<JobStatus> {
    events
        .iter()
        .filter(|e| e.seq > since && e.kind == EventKind::StateChange)
        .filter_map(|e| e.payload.get("to").and_then(|v| v.as_str()))
        .rev()
        .find_map(|to| match to {
            "completed" => Some(JobStatus::Done),
            "failed" => Some(JobStatus::Failed),
            "canceled" | "rejected" => Some(JobStatus::Canceled),
            _ => None,
        })
}

/// `(member, text)` for each agent-authored reply newer than `since`.
/// Consults (`Ask` / `AskReply`) are members talking to each other, not
/// replies to the user, so they are left out.
fn member_replies(events: &[mur_common::channel::ChannelEvent], since: u64) -> Vec<(&str, &str)> {
    events
        .iter()
        .filter(|e| e.seq > since && !e.kind.is_consult())
        .filter_map(|e| match &e.actor {
            ChannelActor::Agent { id } => e
                .payload
                .get("text")
                .and_then(|v| v.as_str())
                .filter(|t| !t.is_empty())
                .map(|t| (id.as_str(), t)),
            _ => None,
        })
        .collect()
}

/// Phase 1 "plan": one parallel delegate-step per member (or per track if parallel config present),
/// each handed the goal (with approach injection for tracks).
/// (Phase 2 replaces this with a router-produced DAG.)
pub fn build_fleet_procedure(
    goal: &str,
    members: &[String],
    parallel: Option<&ParallelConfig>,
) -> Result<Procedure> {
    // Partition mode: read the target file and build per-region steps.
    if let Some(cfg) = parallel
        && cfg.mode == ParallelMode::Partition
        && let Some(part) = &cfg.partition
    {
        let source = std::fs::read(&part.target_file)
            .with_context(|| format!("read partition target {}", part.target_file))?;
        return build_partition_procedure(goal, &part.target_file, &source, members, &cfg.tracks);
    }

    let steps = if let Some(cfg) = parallel {
        if members.is_empty() {
            bail!("parallel fleet requires at least one member");
        }
        // Parallel tracks: one step per track with approach injection into goal
        cfg.tracks
            .iter()
            .enumerate()
            .map(|(i, track_cfg)| {
                let injected_goal = format!("{goal}\n\nApproach: {}", track_cfg.approach);
                let member = members
                    .get(i % members.len())
                    .cloned()
                    .expect("members guard ensures non-empty");
                ProcedureStep {
                    description: format!("{}: {injected_goal}", track_cfg.name),
                    intent: Some(injected_goal),
                    delegate_to: Some(member),
                    id: Some(track_cfg.name.clone()),
                    ..Default::default()
                }
            })
            .collect()
    } else {
        // Regular fleet: one step per member with same goal
        members
            .iter()
            .map(|m| ProcedureStep {
                description: format!("{m}: {goal}"),
                intent: Some(goal.to_string()),
                delegate_to: Some(m.clone()),
                id: Some(m.clone()),
                ..Default::default()
            })
            .collect()
    };
    Ok(Procedure {
        variables: vec![],
        steps,
    })
}

/// Build a partition-mode procedure: one step per track, each constrained to its region.
pub fn build_partition_procedure(
    goal: &str,
    target_file: &str,
    source: &[u8],
    members: &[String],
    tracks: &[mur_common::parallel::TrackConfig],
) -> Result<Procedure> {
    if members.is_empty() {
        bail!("partition fleet requires at least one member");
    }
    let units = extract_units(source, SupportedLanguage::Rust)?;
    if units.is_empty() {
        bail!("no semantic units found in {target_file}");
    }
    let track_names: Vec<String> = tracks.iter().map(|t| t.name.clone()).collect();
    let plan = plan_partition(&units, &track_names)?;
    validate_coverage(&plan, &units)?;

    let steps = plan
        .assignments
        .iter()
        .enumerate()
        .map(|(i, assignment)| {
            let constraint = region_prompt(target_file, &units, assignment);
            let injected = format!("{goal}\n\n{constraint}");
            let member = members
                .get(i % members.len())
                .cloned()
                .expect("members guard ensures non-empty");
            ProcedureStep {
                description: format!("{}: {target_file} region", assignment.track_name),
                intent: Some(injected),
                delegate_to: Some(member),
                id: Some(assignment.track_name.clone()),
                ..Default::default()
            }
        })
        .collect();
    Ok(Procedure {
        variables: vec![],
        steps,
    })
}

/// Pure goal resolver: explicit arg > oldest queued job > standing goal.
/// Marks the chosen job Running (if a job was selected) before returning.
/// Returns (resolved_goal, active_job_or_none).
pub fn resolve_run_goal(
    mur_home: &Path,
    name: &str,
    job_arg: Option<String>,
    standing_goal: &str,
) -> Result<(String, Option<Job>)> {
    use super::job_lock::{Pick, claim};
    // Claimed under the queue lock `mur fleet cancel` also takes (#2883).
    let active: Option<Job> = if let Some(text) = job_arg {
        // Explicit arg: enqueue and persist (one-shot, marked Done on finish).
        let job = super::jobs::enqueue_job(mur_home, name, &text, "cli")?;
        let Some(claimed) = claim(mur_home, name, Pick::Id(&job.id))? else {
            bail!("job {} was canceled before this run could claim it", job.id);
        };
        Some(claimed)
    } else {
        claim(mur_home, name, Pick::NextQueued)?
    };
    let goal = active
        .as_ref()
        .map(|j| j.text.clone())
        .unwrap_or_else(|| standing_goal.to_string());
    Ok((goal, active))
}

/// Tier 1 worktree execution is gated (experimental, default OFF). When set,
/// a fleet that has a `parallel:` block fans each track into its own git
/// worktree instead of broadcasting to members in the shared checkout.
pub const EXEC_FLAG_ENV: &str = "MUR_PARALLEL_EXEC";

/// What a launcher sets [`EXEC_FLAG_ENV`] to when the run it starts must not
/// take the worktree path. An explicit value, not an absent variable: `mur`
/// loads `~/.mur/.env` at startup, and that fills in only what is not set.
pub const EXEC_FLAG_OFF: &str = "0";

// `pub` only so the binary's tests (`main.rs`) can reach it; not API.
#[doc(hidden)]
pub fn parallel_exec_enabled(force: bool) -> bool {
    force || std::env::var(EXEC_FLAG_ENV).as_deref() == Ok("1")
}

/// Does a one-shot run of `fleet` fan its tracks into git worktrees? The run
/// asks this to pick its path, and the daemon asks it to refuse that run for
/// a sandboxed requester (`mur-daemon/src/fleet_dispatch.rs`): one rule, so
/// the refusal cannot drift from what the run does.
pub fn takes_worktree_path(fleet: &mur_common::fleet::Fleet, force: bool) -> bool {
    parallel_exec_enabled(force) && fleet.parallel.is_some()
}

/// Concurrency cap for the fan-out — closes the unbounded-spawn gap documented
/// on `DagExecOptions::max_concurrency` (N worktree agents must not cascade past
/// API rate limits). At most `cores-2`, never below 1, never above the step count.
/// Default bound on simultaneous DELEGATE steps.
///
/// `fanout_cap` bounds CPU, which is the right resource for worktree tracks
/// (each one compiles). A delegated step compiles nothing: it is another
/// agent's turn against the same local model gateway and the same upstream
/// quota, so a CPU-shaped cap does not bound what actually saturates. Left
/// uncapped, a six-member fleet dialed at once and every step died — two on
/// local connect refusals, four hung until the step gave up, upstream 429s
/// throughout, and not one recorded reason (fleet develop-rust, 2026-09-09).
const DEFAULT_DELEGATE_FANOUT: usize = 3;

/// Env override for `DEFAULT_DELEGATE_FANOUT`. A bigger local gateway or a
/// higher upstream tier can afford more; `0` and garbage fall back to the
/// default rather than to "unbounded", because unbounded is the bug.
const FANOUT_ENV: &str = "MUR_FLEET_FANOUT";

fn delegate_fanout(n_steps: usize) -> usize {
    let want = std::env::var(FANOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_DELEGATE_FANOUT);
    want.min(n_steps.max(1)).max(1)
}

fn fanout_cap(n_steps: usize) -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    n_steps.min(cores.saturating_sub(2).max(1)).max(1)
}

/// Prompt-route each track's delegate step to work + commit INSIDE its own
/// worktree, via the bash tool's existing per-call `cwd` parameter (Tier 1:
/// no runtime change, best-effort isolation). Steps match tracks by `id`.
fn inject_worktree_routing(procedure: &mut Procedure, tracks: &TrackSet) {
    for step in &mut procedure.steps {
        let Some(id) = step.id.clone() else { continue };
        let Some(track) = tracks.tracks.iter().find(|t| t.config.name == id) else {
            continue;
        };
        let wt = track.worktree_path.display();
        let routing = format!(
            "\n\nIMPORTANT — you are in an ISOLATED worktree; stay inside it:\n\
             - Working directory is `{wt}`. Pass cwd=`{wt}` on EVERY bash/shell call.\n\
             - Edit only files under `{wt}` (absolute paths). Never touch files outside it.\n\
             - When finished, commit so your result can be merged:\n\
             \x20   cd {wt} && git add -A && git commit -m \"{id}: done\""
        );
        match &mut step.intent {
            Some(intent) => intent.push_str(&routing),
            None => step.intent = Some(routing),
        }
    }
}

/// State captured when a gated parallel run creates its worktrees — used after
/// execution for the collision guard and to print reconcile steps.
struct ParallelRun {
    tracks: TrackSet,
    repo_root: PathBuf,
    main_dirty_before: std::collections::HashSet<String>,
}

/// `git status --porcelain` lines for `repo`'s MAIN worktree. Linked worktrees
/// under `.worktrees/` are separate working trees and are NOT reported here, so
/// a diff of this set across the run isolates strays into the main checkout.
fn git_porcelain(repo: &Path) -> std::collections::HashSet<String> {
    std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(|l| l.to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Run the write-grant gate for every fleet member against the routed target
/// of `work_dir`. Approvals park on the fleet's own channel and follow the
/// fleet's declared `hitl:` policy, exactly as the DAG's own gates do; `--yes`
/// is never reachable from here. `Some(message)` means do not dispatch.
pub(crate) async fn gate_members(
    mur_home: &Path,
    fleet: &mur_common::fleet::Fleet,
    work_dir: &Path,
    inferred: bool,
) -> Result<Option<String>> {
    use crate::executor::delegation::grant::{
        GrantContext, block_message, ensure_write_grants, targets_for,
    };
    let gate_run_id = format!("grant-{}", uuid::Uuid::now_v7());
    let ctx = GrantContext {
        mur_home,
        channel_id: &fleet.channel_id,
        run_id: &gate_run_id,
        policy: crate::hitl::gate::GatePolicy {
            yes: false,
            unanswered: fleet
                .hitl
                .as_ref()
                .and_then(|h| h.mode)
                .unwrap_or_else(crate::executor::dag::default_unanswered),
            auto_approve_tiers: fleet
                .hitl
                .as_ref()
                .map(|h| h.auto_approve_tiers.clone())
                .unwrap_or_default(),
        },
        job_count: fleet.members.len(),
    };
    let target = crate::executor::delegation::cwd::routing_target(work_dir);
    let targets = targets_for(fleet.members.iter().map(String::as_str), &target, inferred);
    let results = ensure_write_grants(&ctx, &targets).await?;
    Ok(block_message(&results, &fleet.channel_id))
}

pub async fn cmd_fleet_run(
    mur_home: &Path,
    name: &str,
    job_arg: Option<String>,
    force_worktree: bool,
    run_id: Option<String>,
    cwd: RunCwd,
) -> Result<()> {
    let fleet = super::step_refs_warn::load_fleet_for_run(mur_home, name)?;
    let work_dir = cwd.resolve()?;
    if fleet.members.is_empty() {
        bail!("fleet '{name}' has no members");
    }

    // Best-effort program-deps preflight — informational only, never blocks
    // the run. A load/aggregate error is swallowed.
    let _ = (|| -> Result<()> {
        let deps = crate::cmd::deps::aggregate_fleet(mur_home, name)?;
        let report = crate::cmd::deps::doctor::build_report(&deps, mur_home);
        if crate::cmd::deps::doctor::missing_count(&report) > 0 {
            eprintln!(
                "warning: fleet '{name}' has missing program dependencies — run `mur fleet doctor {name}` for details or `mur fleet install-deps {name}` to install them."
            );
        }
        Ok(())
    })();

    if super::control::is_stopped(mur_home, name) {
        bail!(
            "fleet '{name}' is stopped (kill-switch). Run `mur fleet start {name}` to re-enable."
        );
    }
    // Before the job is queued: a run that cannot sign must leave no trace.
    super::sign_preflight::require_signing(mur_home, &fleet)?;
    // One live run per fleet, as `--loop` takes it (#2531). Held to the end of
    // this function; the kernel drops it if the process dies.
    let _run_lock = super::loop_run::run_lock::acquire_one_shot(mur_home, name)?;
    // With the lock held, as `--loop` checks it: a run started over a paused
    // one would strand it, since `stop` and `pause` read this lock as "live".
    super::loop_run::resume::refuse_fresh_run_over_pause(mur_home, name)?;
    let (goal, mut active_job) = resolve_run_goal(mur_home, name, job_arg, &fleet.goal)?;
    if goal.is_empty() {
        bail!(
            "fleet '{name}' has no goal and no queued job; pass one: mur fleet run {name} \"<job>\""
        );
    }
    let svc = mur_channel::ChannelService::open(mur_home)?;
    // Write-grant gate (#1607) BEFORE any worktree is created or the goal is
    // sent: every member must be able to write where it is routed. Worktree
    // tracks live under the repo root's `.worktrees/`, which the runtime's
    // worktree rule already covers, so the routed root is the one to check.
    if let Some(msg) = gate_members(mur_home, &fleet, &work_dir, cwd.inferred).await? {
        if let Some(job) = active_job.as_mut() {
            job.status = JobStatus::Failed;
            job.finished_at = Some(chrono::Utc::now().to_rfc3339());
            job.error = Some(msg.clone());
            super::jobs::save_job_or_warn(mur_home, name, job);
        }
        bail!("fleet '{name}': {msg}");
    }
    let events = svc.load_events(&fleet.channel_id)?;
    // Cursor BEFORE this run so the reply tail prints only THIS run's events.
    let since = events.last().map(|e| e.seq).unwrap_or(0);
    // Plan with the resolved goal (overrides fleet.goal for this run).
    let planning_fleet = mur_common::fleet::Fleet {
        goal: goal.clone(),
        ..fleet.clone()
    };
    // Tier 1 parallel execution (gated, experimental): create one git worktree
    // per track and route each delegate into it. Otherwise: router plan, else
    // broadcast-to-all. The router does not model worktrees, so the parallel
    // path deliberately bypasses it.
    let exec_parallel = takes_worktree_path(&fleet, force_worktree);
    if force_worktree && !exec_parallel {
        eprintln!(
            "warning: --worktree has no effect -- fleet '{name}' has no parallel: config block, so Tier 1 worktree isolation cannot activate; falling back to normal delegation"
        );
    }
    // A one-shot run is unattended too: its members inherit the fleet's
    // resolved deadline (spec §3.4). Resolved before planning so a halted
    // planning turn's spend read-back is bounded by it as well (#2858).
    let bounds = super::loop_run::fleet_bounds(mur_home, &fleet, None, None)?;
    // The router's planning turn is billable work of this run, but it runs
    // before the DAG and so never reaches the step observer (#2083).
    let mut router_usage = crate::executor::dag::TokenUsage::default();
    let (proc, parallel_run) = if exec_parallel {
        let cfg = fleet.parallel.as_ref().expect("guarded by exec_parallel");
        let repo_root = discover_repo_root(&work_dir)?;
        let fleet_dir = super::store::state_dir(mur_home, name);
        // Clean slate: tear down any leftover worktrees from a prior run of THIS fleet.
        if let Ok(prev) = TrackSet::load(&fleet_dir) {
            worktree::destroy_tracks(&prev, &repo_root);
        }
        let main_dirty_before = git_porcelain(&repo_root);
        let ts = worktree::create_tracks(cfg, &repo_root).context("create per-track worktrees")?;
        ts.save(&fleet_dir)?;
        let mut p = build_fleet_procedure(&goal, &fleet.members, Some(cfg))?;
        inject_worktree_routing(&mut p, &ts);
        println!(
            "[parallel] {} worktree(s) under {}/.worktrees — routing one agent each",
            ts.tracks.len(),
            repo_root.display()
        );
        (
            p,
            Some(ParallelRun {
                tracks: ts,
                repo_root,
                main_dirty_before,
            }),
        )
    } else {
        // Regular (non-worktree) delegation: the member agent otherwise gets ONLY the
        // bare goal and has no idea which repo/dir to work in. Best-effort: discover the
        // repo root and append a routing note. Not being in a git repo is not fatal here.
        let mut routed_goal = goal.clone();
        routed_goal.push_str(&routing_note(&work_dir, cwd.inferred));
        let routed_fleet = mur_common::fleet::Fleet {
            goal: routed_goal.clone(),
            ..planning_fleet.clone()
        };
        // A hand-written `procedure:` wins and never falls back; otherwise the
        // router plans which members do what, falling back to broadcast-to-all.
        let p = match super::plan::static_procedure(&routed_fleet, &routed_goal)? {
            Some(p) => p,
            None => {
                let job_id = active_job.as_ref().map(|j| j.id.as_str());
                let (stop, latch) = super::control::planning_signal(mur_home, name, job_id);
                let turn = super::plan::plan_via_router_metered(
                    mur_home,
                    &routed_fleet,
                    &routed_goal,
                    &events,
                    Some(&stop),
                    Some(std::time::Instant::now() + bounds.deadline),
                );
                router_usage = turn.usage;
                // #2502: a stop during planning ends the run here; it must
                // not fall back to broadcasting the goal to every member.
                if let Some(halt) = turn.halt {
                    let (job, usage) = (active_job, &router_usage);
                    return end_planning_turn(mur_home, name, &fleet, halt, &latch, job, usage);
                }
                turn.plan.unwrap_or_else(|| {
                    build_fleet_procedure(&routed_goal, &fleet.members, fleet.parallel.as_ref())
                        .expect("members validated by caller guard")
                })
            }
        };
        (p, None)
    };
    let run_id = match run_id {
        Some(id) => {
            if !crate::run_status::valid_run_id(&id) {
                bail!(
                    "invalid --run-id `{id}`: letters, digits, `-` and `_` only, at most 96 chars"
                );
            }
            id
        }
        None => format!("run-{}", uuid::Uuid::now_v7()),
    };
    // Best-effort monitor registration: never aborts the run (clause 2).
    if let Some(msg) = super::run_monitor::register_fleet_run_monitor(mur_home, name, &run_id) {
        eprintln!("{msg}");
    }
    // #2083: `cost_usd` binds a one-shot run too, on actual billable spend.
    // Armed whenever a positive cap is set, even on all-free primaries: a
    // fallback can still route a turn to a metered model. Job spend: #2864.
    let budget = OneShotBudget::for_fleet(mur_home, &fleet, bounds.cost_usd);
    let meter = OneShotBudget::job_meter(mur_home, &fleet, budget.as_ref());
    // Bill the planning turn before any member step can start: if the router
    // alone reached the cap, the stop signal is already tripped and the DAG
    // halts at its first step boundary, ending `Stopped` like any other cap.
    meter.record_router(&router_usage);

    // ── Pre-dispatch triage ────────────────────────────────────────────────
    // Ask whether this goal fits the budget it is about to be handed, BEFORE
    // a concurrency slot, a deadline and real dollars are committed. Off
    // unless `triage.enabled`; in shadow mode (the default when enabled) it
    // records its prediction and the dispatch proceeds regardless, which is
    // what makes the prediction scoreable at all — see `triage_gate`.
    //
    // `run_id` is the pairing key: the outcome recorded after the run below
    // MUST use the same string, or the verdict shows up as unpaired.
    let triage_cfg = mur_common::config::Config::load_or_default(&mur_home.join("config.yaml"))
        .triage
        .clone();
    let triage_started = std::time::Instant::now();
    if triage_cfg.enabled {
        let g = crate::executor::triage_gate::gate(
            mur_home,
            &run_id,
            &goal,
            &bounds.resolved,
            triage_cfg.enforces(),
        )
        .await;
        if let Some(line) = g.console_line() {
            println!("{line}");
        }
        if g.blocks() {
            // Nothing has been spent: no worktree work is undone by stopping
            // here, and the job (if any) stays queued for a human to resize
            // rather than being marked failed for a run that never happened.
            bail!(
                "fleet '{name}': triage held this task back before dispatch.\n\
                 Split it, or re-run with `triage.enforce: false` in ~/.mur/config.yaml\n\
                 to dispatch anyway and record whether triage was right."
            );
        }
    }

    // Running-job cancel (§6): the cap is wrapped, not replaced.
    let (halt, cancel_latch) = super::cancel::one_shot_halt(
        mur_home,
        name,
        &run_id,
        active_job.as_ref().map(|j| j.id.as_str()),
        budget.as_ref(),
    );
    let opts = crate::executor::dag::DagExecOptions {
        deadline_at: Some(std::time::Instant::now() + bounds.deadline),
        needs: fleet.needs.clone(),
        // The repo the routing note names, so each delegate opens a turn track
        // there. Not on the Tier-1 path: it routes every delegate into its
        // own worktree already, and a track off the main repo would fight it.
        cwd: (!exec_parallel).then(|| crate::executor::delegation::cwd::routing_target(&work_dir)),
        // Fail-closed default: do NOT blanket-approve. Fleet delegation steps carry
        // no risk tier today (member runtimes gate their own tools), but a future
        // router-emitted DAG with risk steps must fail-closed, never auto-approve
        // unattended. See the best-practice audit (OWASP Agentic ASI06).
        yes: false,
        // Fleet-declared approval policy (`hitl.mode` in fleet.yaml); `None`
        // keeps the TTY-derived default. It can only tighten: there is no
        // value here that approves anything.
        hitl_unanswered: fleet.hitl.as_ref().and_then(|h| h.mode),
        hitl_auto_approve_tiers: fleet
            .hitl
            .as_ref()
            .map(|h| h.auto_approve_tiers.clone())
            .unwrap_or_default(),
        channel_id: Some(fleet.channel_id.clone()),
        run_id: run_id.clone(),
        run_kind: Some(crate::run_status::RunKind::Fleet),
        run_label: format!("fleet {}", fleet.name),
        // #2036: `mur fleet stop` halts this run at the next step boundary
        // and cancels in-flight member turns — not only before it starts.
        stop: Some(super::control::stop_signal(mur_home, name)),
        // #2083: so does reaching `cost_usd`, and `mur fleet cancel` for this
        // run's job. Both halt through `halt`, not `stop`, so halted steps
        // say what stopped them (#2130).
        halt: Some(halt),
        on_step: Some(meter.observer()),
        // Cap fan-out so N agents don't cascade past API rate limits.
        max_concurrency: Some(if exec_parallel {
            fanout_cap(proc.steps.len())
        } else {
            delegate_fanout(proc.steps.len())
        }),
        ..Default::default()
    };
    // skill_name here is a readable run-history label; channel routing still uses opts.channel_id.
    let exec_result =
        crate::executor::dag::execute_dag(mur_home, &format!("fleet:{}", fleet.name), &proc, &opts)
            .await;
    // Stamp job terminal before surfacing any error.
    //
    // #10 truth fix: the job's terminal status MUST reflect the RUN's actual
    // outcome, not the yaml's declared `status:`. The authoritative source is
    // the channel's last `StateChange` event emitted by THIS run (seq > since):
    // the DAG executor transitions the channel to Completed/Failed at the end.
    // A DAG can return `Ok` while the channel ended `failed` (a member step
    // failed but was tolerated) — that is exactly the decoupling that lied to
    // the user ("done" while the channel said working→failed). We read the
    // channel state-change back and let it decide; `exec_result` only supplies
    // the error text and is the fallback when no StateChange was recorded.
    // Stop outranks Cancel: a kill-switch engaged too keeps its own text.
    let cancelled = cancel_latch.is_set() && !super::control::is_stopped(mur_home, name);
    if let Some(job) = active_job.as_mut() {
        job.run_id = Some(run_id.clone());
        job.finished_at = Some(chrono::Utc::now().to_rfc3339());
        job.record_spend(meter.spent_usd());

        // Authoritative: last StateChange `to` from this run's events.
        let channel_terminal = svc
            .load_events(&fleet.channel_id)
            .ok()
            .and_then(|evs| job_status_from_channel(&evs, since));

        match (&channel_terminal, &exec_result) {
            // Channel spoke: it is the source of truth for the terminal state.
            (Some(JobStatus::Done), _) => {
                job.status = JobStatus::Done;
                job.result = exec_result
                    .as_ref()
                    .ok()
                    .and_then(|o| o.output_text.clone())
                    .filter(|t| !t.is_empty());
            }
            (Some(JobStatus::Failed), _) => {
                job.status = JobStatus::Failed;
                // Prefer the concrete exec error; else say the channel failed.
                job.error = Some(match &exec_result {
                    Err(e) => format!("{e:#}"),
                    Ok(_) => "run ended in channel state `failed`".to_string(),
                });
            }
            (Some(JobStatus::Canceled), _) => {
                job.status = JobStatus::Canceled;
                job.error = Some(match &exec_result {
                    Ok(o) if o.status == mur_common::pipeline::PipelineStatus::Stopped => {
                        super::cancel::stop_text(budget.as_deref(), cancelled)
                    }
                    _ => "run was canceled/rejected".to_string(),
                });
            }
            // Channel said nothing terminal (empty DAG, no channel routing, or a
            // hard crash before emit): fall back to the exec_result.
            //
            // A blocked run lands here BY DESIGN: it deliberately writes no
            // terminal StateChange, leaving the channel `input-required` so
            // every surface keeps showing that a human still owes it an
            // answer. Without this arm it would fall into the `Ok` case below
            // and be recorded as `done` — claiming work that never ran.
            // No channel terminal recorded, but the kill-switch, the cap or a
            // cancel halted it.
            (_, Ok(out)) if out.status == mur_common::pipeline::PipelineStatus::Stopped => {
                job.status = JobStatus::Canceled;
                job.error = Some(super::cancel::stop_text(budget.as_deref(), cancelled));
            }
            (_, Ok(out)) if out.status == mur_common::pipeline::PipelineStatus::Skipped => {
                job.status = JobStatus::Blocked;
                job.error = Some(
                    "awaiting approval — approve the pending request(s), then re-run this fleet"
                        .to_string(),
                );
            }
            (_, Ok(out)) => {
                job.status = JobStatus::Done;
                job.result = out.output_text.clone().filter(|t| !t.is_empty());
            }
            (_, Err(e)) => {
                job.status = JobStatus::Failed;
                job.error = Some(format!("{e:#}"));
            }
        }
        super::jobs::save_job(mur_home, name, job)?;
        super::cancel::clear_saved(&cancel_latch, mur_home, name, job);
    }
    // ── Close the triage loop ──────────────────────────────────────────────
    // Recorded on BOTH exit paths, and before the `?` below, because the runs
    // that fail are precisely the ones triage was supposed to see coming.
    // Recording only successes would score triage against the sample that
    // makes it look best.
    if triage_cfg.enabled {
        let (price_per_1k, _) = super::loop_run::fleet_price_per_1k(mur_home);
        let (spent, stop_reason, success) = match &exec_result {
            Ok(o) => (
                // Billable spend when a cap is live (#2083); otherwise the
                // flat all-tokens figure triage has always scored against.
                Some(budget.as_ref().map_or_else(
                    || super::loop_run::iteration_cost_usd(o.tokens_used, price_per_1k),
                    |b| b.spent_usd(),
                )),
                // The DAG surfaces a guard stop through the step text, not a
                // field of its own; `None` here means "no guard reported",
                // and a cost overrun is still detected from `spent` vs cap.
                None,
                // A kill-switch stop says nothing about whether triage was
                // right; counting it a success would flatter the gate.
                !matches!(
                    o.status,
                    mur_common::pipeline::PipelineStatus::Failed
                        | mur_common::pipeline::PipelineStatus::Stopped
                ),
            ),
            Err(_) => (None, None, false),
        };
        crate::executor::triage_gate::record_outcome(
            mur_home,
            &run_id,
            spent,
            triage_started.elapsed(),
            stop_reason,
            success,
        );
    }

    let out = exec_result?;
    if let Some(t) = out.output_text.filter(|t| !t.is_empty()) {
        println!("{t}");
    }

    // Tail agent-authored replies from THIS run (seq > pre-run cursor), peer-writes-own.
    // Note: prints payload["text"]; confirm the exact reply payload shape in the live Harness test.
    for (id, text) in member_replies(&svc.load_events(&fleet.channel_id)?, since) {
        println!("[{id}] {text}");
    }

    // Tier 1: leave worktrees + tracks.json intact for the existing reconcilers
    // (auto-destroy would discard the agents' committed work). Print next steps.
    if let Some(run) = &parallel_run {
        // Collision guard (best-effort): new porcelain entries in the MAIN checkout
        // mean an agent ignored its cwd routing. This stray rate is exactly the
        // signal that would justify Tier 2 (runtime-enforced cwd).
        let after = git_porcelain(&run.repo_root);
        let strayed: Vec<&String> = after.difference(&run.main_dirty_before).collect();
        if !strayed.is_empty() {
            println!(
                "\n[parallel] ⚠ {} path(s) changed in the MAIN checkout — an agent left its worktree:",
                strayed.len()
            );
            for s in strayed.iter().take(10) {
                println!("    {s}");
            }
            println!("  Tier 1 routing is best-effort; strays justify Tier 2 enforced cwd.");
        }

        let is_partition = fleet
            .parallel
            .as_ref()
            .map(|c| c.mode == ParallelMode::Partition)
            .unwrap_or(false);
        println!(
            "\n[parallel] {} track(s) done in their worktrees. Reconcile with:",
            run.tracks.tracks.len()
        );
        if is_partition {
            println!("  mur fleet merge {name}");
        } else {
            println!("  mur fleet compare {name}");
            println!("  MUR_PARALLEL_CONCURRENT=1 mur fleet merge-concurrent {name} --stats");
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
