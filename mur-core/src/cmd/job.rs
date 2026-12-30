//! `mur job` — query and stop runs. Rendering only: every verdict comes from
//! `run_status::classify`, which is the sole derivation point (spec §4).

use std::path::Path;

use anyhow::{Context, Result};
use clap::Subcommand;

use crate::run_status::{Liveness, RunStatus, State, store};

#[derive(Subcommand, Debug)]
pub enum JobAction {
    /// List runs. Hides cleanly finished runs unless `--all`.
    List {
        /// Include runs that finished, failed, or were stopped.
        #[arg(long)]
        all: bool,
    },
    /// Show one run in detail.
    Status {
        /// Run id (from `mur job list`).
        run_id: String,
    },
    /// Stop a run: no further step starts, member turns in flight are cancelled.
    ///
    /// A shell step already running finishes first. A fleet's run is stopped
    /// with `mur fleet stop <name>`.
    // Never by signal: a record rebuilt from the channel carries `pid: 0`, and
    // `kill(0, sig)` hits the CALLER's whole process group. The executor polls
    // the record this marks (`dag::stop::with_job_stop`).
    Stop {
        /// Run id (from `mur job list`).
        run_id: String,
    },
    /// Host a `parallel_jobs` run a sealed agent asked `mur-daemon` for
    /// (#2379). Launched by the daemon only; re-verifies the request itself.
    #[command(name = "run-request", hide = true)]
    RunRequest {
        /// The signed request file the daemon admitted.
        path: std::path::PathBuf,
    },
}

/// Whether a run appears in `mur job list` without `--all`.
///
/// A crashed run — `State::Running` with `Liveness::Dead` — is deliberately
/// visible: nothing wrote a terminal state for it, and it is precisely what an
/// operator is looking for.
pub fn visible_in_list(status: &RunStatus) -> bool {
    !status.state.is_terminal()
}

fn load_status(mur_home: &Path, run_id: &str) -> Result<Option<RunStatus>> {
    crate::run_status::status_of(mur_home, run_id)
}

/// A run `mur job list` could not read: its id and why.
type UnreadableRun = (String, anyhow::Error);

/// The rows for `mur job list`, newest first, plus every run that could not
/// be read.
///
/// One bad `run.json` (a corrupt write, or a state value written by a newer
/// MUR) must not hide every other run, so a per-run read failure is returned
/// beside the rows rather than aborting the list. Failing to enumerate the
/// runs directory itself is still an error: then there is no list to show.
fn collect_list_rows(mur_home: &Path, all: bool) -> Result<(Vec<RunStatus>, Vec<UnreadableRun>)> {
    let mut rows = Vec::new();
    let mut unreadable = Vec::new();
    for id in store::list_ids(mur_home)? {
        match load_status(mur_home, &id) {
            Ok(Some(status)) if all || visible_in_list(&status) => rows.push(status),
            Ok(_) => {}
            Err(error) => unreadable.push((id, error)),
        }
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.run.started_at));
    Ok((rows, unreadable))
}

fn liveness_label(l: Liveness) -> &'static str {
    match l {
        Liveness::Alive => "alive",
        Liveness::Stalled => "STALLED",
        Liveness::Dead => "DEAD",
        Liveness::Unknown => "unknown",
        Liveness::NotApplicable => "-",
    }
}

pub fn state_label(s: State) -> &'static str {
    match s {
        State::Running => "running",
        State::Blocked => "blocked",
        State::Done => "done",
        State::Failed => "failed",
        State::Stopped => "stopped",
        State::Paused => "paused",
        State::Skipped => "skipped",
    }
}

/// The STATE a surface prints for a run. The stored state, except that a run
/// `classify` judged `abandoned` says so — printing `running` for a process
/// that died long ago is the lie #1622 removed from `mur monitor`.
pub fn state_cell(s: &RunStatus) -> &'static str {
    if s.abandoned {
        "abandoned"
    } else {
        state_label(s.state)
    }
}

/// Render one run's full status — the shared renderer for `mur job status`
/// AND `mur fleet status`. Spec §4: these two surfaces derive through
/// `status_of` and render through this ONE function; two renderers is how
/// two surfaces drift into disagreeing about one fact.
pub fn print_status(w: &mut dyn std::io::Write, s: &RunStatus) {
    let _ = writeln!(w, "run       {}", s.run.run_id);
    let _ = writeln!(w, "kind      {:?}", s.run.kind);
    let _ = writeln!(w, "label     {}", s.run.label);
    let _ = writeln!(w, "state     {}", state_cell(s));
    let _ = writeln!(w, "liveness  {}", liveness_label(s.liveness));
    if s.abandoned {
        // Same wording as `mur monitor show`: say what is known, and that it
        // is not a verdict on the work.
        let _ = writeln!(
            w,
            "note      process died without recording a result; the record still says `{}` \
             (not a failure verdict — rerun to find out)",
            state_label(s.state)
        );
    }
    // `last_heartbeat_at` is the one field a rebuild cannot recover, so `None`
    // IS the rebuilt marker (see `RunState`'s field doc). Deriving it once
    // keeps the pid and heartbeat lines from ever disagreeing about what this
    // record is — a bare `pid 0` reads like a real pid out of context, and a
    // record that admits "heartbeat rebuilt" must not print a pid as fact.
    let rebuilt = s.run.last_heartbeat_at.is_none();
    if rebuilt {
        let _ = writeln!(w, "pid       unknown (record rebuilt)");
    } else {
        let _ = writeln!(w, "pid       {}", s.run.pid);
    }
    let _ = writeln!(w, "started   {}", s.run.started_at.to_rfc3339());
    match s.run.last_heartbeat_at {
        Some(b) => {
            let _ = writeln!(w, "heartbeat {}", b.to_rfc3339());
        }
        None => {
            let _ = writeln!(w, "heartbeat unknown (record was rebuilt from the channel)");
        }
    }
    if let Some(c) = &s.run.channel_id {
        let _ = writeln!(w, "channel   {c}");
    }
    if let Some(b) = &s.run.blocked_on {
        let _ = writeln!(
            w,
            "blocked   {} — {} (since {})",
            b.hitl_id,
            b.summary,
            b.since.to_rfc3339()
        );
    }
    for step in &s.run.steps {
        let _ = writeln!(
            w,
            "  step {:<12} {:<9} {}{}",
            step.id,
            state_label(step.state),
            step.member.as_deref().unwrap_or("-"),
            step.attempt
                .label()
                .map_or(String::new(), |a| format!("  [{a}]"))
        );
        // The reason is the whole point of asking; print it on its own line
        // rather than squeezing it into the fixed-width row.
        if let Some(err) = &step.error {
            let _ = writeln!(w, "       └─ {}", err.replace('\n', " "));
        }
    }
}

/// The `paused` detail line for a paused fleet run, or `None` for any other
/// run. Shared by `mur job status`, `mur fleet status`, and `mur_job_status`
/// so the frozen spend reads the same everywhere (pause/resume design §5.5).
/// A paused record without a readable checkpoint says so and names the way
/// out, instead of going quiet.
pub fn paused_line(mur_home: &Path, s: &RunStatus) -> Option<String> {
    if s.state != State::Paused || s.run.kind != crate::run_status::RunKind::Fleet {
        return None;
    }
    use crate::cmd::fleet::loop_run::checkpoint;
    // Never the record's `label`: it is display text (`fleet <name> loop`),
    // and a command built from it does not run.
    let fleet = fleet_of_record(mur_home, s);
    let stop_hint = |what: String| match fleet.as_deref() {
        Some(fleet) => format!("{what} — `mur fleet stop {fleet}` discards the run"),
        None => format!("{what} — the run's fleet could not be resolved"),
    };
    // The checkpoint lives in the fleet's own tree (#2316): no fleet, no
    // checkpoint to read.
    let Some(fleet_name) = fleet.as_deref() else {
        return Some(stop_hint("no checkpoint to resume from".to_string()));
    };
    Some(
        match checkpoint::load(mur_home, fleet_name, &s.run.run_id) {
            Ok(Some(cp)) => format!(
                "{} — `mur fleet resume {}` continues it",
                checkpoint::summary_line(&cp),
                cp.fleet
            ),
            Ok(None) => stop_hint("no checkpoint to resume from".to_string()),
            Err(e) => stop_hint(format!("unreadable checkpoint ({e:#})")),
        },
    )
}

/// The fleet a run record belongs to, resolved from its channel: the persisted
/// fleet whose `channel_id` it is, else the `fleet-<name>` convention. `None`
/// when the record names no channel or the channel names no fleet.
fn fleet_of_record(mur_home: &Path, s: &RunStatus) -> Option<String> {
    let channel = s.run.channel_id.as_deref()?;
    let store = crate::cmd::fleet::store::list_fleets(mur_home).unwrap_or_default();
    store
        .into_iter()
        .find(|name| {
            crate::cmd::fleet::store::load_fleet(mur_home, name)
                .is_ok_and(|f| f.channel_id == channel)
        })
        .or_else(|| mur_common::fleet::fleet_name_from_channel_id(channel).map(str::to_string))
}

/// Write [`paused_line`] under the `print_status` block, when there is one.
pub fn print_paused(w: &mut dyn std::io::Write, mur_home: &Path, s: &RunStatus) {
    if let Some(line) = paused_line(mur_home, s) {
        let _ = writeln!(w, "paused    {line}");
    }
}

pub async fn run(mur_home: &Path, action: JobAction) -> Result<()> {
    match action {
        JobAction::RunRequest { path } => super::job_run_request::run(mur_home, &path).await,
        JobAction::List { all } => {
            let (rows, unreadable) = collect_list_rows(mur_home, all)?;
            // Named on stderr, never swallowed: the operator who wonders why a
            // run is missing from the table gets the id and the reason.
            for (id, error) in &unreadable {
                eprintln!("warning: skipped unreadable run `{id}`: {error:#}");
            }
            if rows.is_empty() {
                println!("no runs");
                return Ok(());
            }
            println!("{:<28} {:<9} {:<9} LABEL", "RUN", "STATE", "LIVENESS");
            for s in rows {
                println!(
                    "{:<28} {:<9} {:<9} {}",
                    s.run.run_id,
                    state_cell(&s),
                    liveness_label(s.liveness),
                    s.run.label
                );
            }
            Ok(())
        }
        JobAction::Status { run_id } => {
            let Some(s) = load_status(mur_home, &run_id)? else {
                anyhow::bail!("no run recorded for `{run_id}` (try `mur job list --all`)");
            };
            print_status(&mut std::io::stdout(), &s);
            print_paused(&mut std::io::stdout(), mur_home, &s);
            Ok(())
        }
        JobAction::Stop { run_id } => {
            println!("{}", stop(mur_home, &run_id)?);
            Ok(())
        }
    }
}

/// `mur job stop`: mark the run `stopped`, which its executor polls for
/// (#3313), and return what to tell the operator.
fn stop(mur_home: &Path, run_id: &str) -> Result<String> {
    // By id alone, refuse a run recorded in more than one place: another
    // fleet's agent can plant a copy under this id in its own tree, and
    // stopping that copy would leave the real run as it was while saying it
    // is stopping.
    let dirs = store::run_dirs_of(mur_home, run_id);
    if dirs.len() > 1 {
        let list: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
        anyhow::bail!(
            "run `{run_id}` is recorded in more than one place ({}); not stopping \
             either — for a fleet's run use `mur fleet stop <name>`",
            list.join(", ")
        );
    }
    let Some(status) = load_status(mur_home, run_id)? else {
        anyhow::bail!("no run recorded for `{run_id}`");
    };
    if status.state.is_terminal() {
        return Ok(format!(
            "run {run_id} already {}",
            state_label(status.state)
        ));
    }
    let gone = status.liveness == Liveness::Dead;
    // A fleet's loop does not read this record, so marking it would only make
    // it lie. Once the process is gone, this is the only way to close it.
    if status.run.kind == crate::run_status::RunKind::Fleet && !gone {
        let fleet = fleet_of_record(mur_home, &status).unwrap_or_else(|| "<name>".into());
        anyhow::bail!("run `{run_id}` belongs to a fleet; stop it with `mur fleet stop {fleet}`");
    }
    // Through `update`, not load + save: the executor may still be beating this
    // record, and a bare read-modify-write would be reverted by the next beat.
    let mut settled = None;
    let existed = store::update(mur_home, run_id, |record| {
        if record.state.is_terminal() {
            settled = Some(record.state);
        } else {
            record.state = State::Stopped;
        }
    })
    .with_context(|| format!("stop run `{run_id}`"))?;
    // Known only from the daemon's dispatch verdict, or rebuilt from the
    // channel: there is no record for an executor to read.
    anyhow::ensure!(
        existed,
        "run `{run_id}` has no record to stop yet. If it is waiting for your approval, deny \
         that instead; otherwise try again in a moment"
    );
    Ok(match settled {
        Some(state) => format!("run {run_id} already {}", state_label(state)),
        None if gone => format!("run {run_id} marked stopped; its process was already gone"),
        None => format!(
            "run {run_id} is stopping: no further step starts, and member turns in flight are \
             cancelled. A shell step already running finishes first."
        ),
    })
}

#[cfg(test)]
#[path = "job_stop_tests.rs"]
mod stop_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_status::{Liveness, RUN_SCHEMA, RunKind, RunState, State, classify};

    fn status(state: State, pid: u32, beat: Option<i64>) -> crate::run_status::RunStatus {
        let now = chrono::Utc::now();
        classify(
            RunState {
                schema: RUN_SCHEMA,
                run_id: "r".into(),
                channel_id: None,
                kind: RunKind::Job,
                label: "l".into(),
                pid,
                started_at: now,
                last_heartbeat_at: beat.map(|s| now - chrono::Duration::seconds(s)),
                state,
                steps: vec![],
                blocked_on: None,
                binary_version: "0.0.0-test".into(),
                build_sha: "deadbee".into(),
            },
            now,
            chrono::Duration::seconds(30),
        )
    }

    /// A pid that is certainly not running: spawn a trivial child, wait for
    /// it, and reuse its reaped pid.
    ///
    /// NEVER call external utilities that may not exist on the target
    /// platform: `true` does not ship with Windows (a CI workspace gate
    /// without true.exe would panic before testing classification), so the
    /// helper is cfg'd — `true` on Unix, the always-present `cmd` on
    /// Windows.
    pub(super) fn dead_pid() -> u32 {
        #[cfg(unix)]
        {
            let mut c = std::process::Command::new("true").spawn().unwrap();
            let pid = c.id();
            c.wait().unwrap();
            pid
        }
        #[cfg(windows)]
        {
            // `cmd /C exit 1` returns immediately and the child is
            // definitely dead by the time its pid is reused. `cmd` is
            // guaranteed to exist on every Windows install.
            let mut c = std::process::Command::new("cmd")
                .args(["/C", "exit 1"])
                .spawn()
                .unwrap();
            let pid = c.id();
            c.wait().unwrap();
            pid
        }
    }

    /// §5.5: a paused fleet run shows its frozen spend and how to continue;
    /// a paused record with no checkpoint names `stop` instead; any other
    /// run prints nothing extra.
    #[test]
    fn paused_line_shows_frozen_spend_or_the_way_out() {
        use crate::cmd::fleet::loop_run::checkpoint;
        let home = tempfile::tempdir().unwrap();
        let mut s = status(State::Paused, 0, None);
        s.run.kind = RunKind::Fleet;
        s.run.label = "fleet dev loop".into();
        s.run.channel_id = Some("fleet-dev".into());

        let line = paused_line(home.path(), &s).unwrap();
        assert!(line.contains("no checkpoint"), "{line}");
        assert!(line.contains("mur fleet stop dev"), "{line}");

        checkpoint::save(home.path(), &checkpoint::sample_for_test("r")).unwrap();
        let line = paused_line(home.path(), &s).unwrap();
        assert!(
            line.contains("$1.84 of $5.00 · 6m52s of 30m active"),
            "{line}"
        );
        assert!(line.contains("mur fleet resume dev"), "{line}");

        let mut out = Vec::new();
        print_paused(&mut out, home.path(), &s);
        assert!(
            String::from_utf8(out)
                .unwrap()
                .starts_with("paused    paused at ")
        );

        s.state = State::Running;
        assert!(paused_line(home.path(), &s).is_none());
        s.state = State::Paused;
        s.run.kind = RunKind::Job;
        assert!(paused_line(home.path(), &s).is_none());
    }

    /// The recovery commands name the fleet, never the record's display label:
    /// a real outer-loop record is labelled `fleet <name> loop`
    /// (`loop_run/run_record.rs`), and `mur fleet resume fleet dev loop` is not
    /// a command. With a checkpoint the name is `cp.fleet`; without one it is
    /// resolved from the record's channel.
    #[test]
    fn paused_line_names_the_fleet_not_the_production_label() {
        use crate::cmd::fleet::loop_run::checkpoint;
        let home = tempfile::tempdir().unwrap();
        let mut s = status(State::Paused, 0, None);
        s.run.kind = RunKind::Fleet;
        s.run.label = "fleet dev loop".into();
        s.run.channel_id = Some("fleet-dev".into());

        let line = paused_line(home.path(), &s).unwrap();
        assert!(line.contains("`mur fleet stop dev`"), "{line}");
        assert!(!line.contains("fleet dev loop"), "{line}");

        checkpoint::save(home.path(), &checkpoint::sample_for_test("r")).unwrap();
        let line = paused_line(home.path(), &s).unwrap();
        assert!(line.contains("`mur fleet resume dev`"), "{line}");
        assert!(!line.contains("fleet dev loop"), "{line}");
    }

    /// No checkpoint and no channel that names a fleet: say the fleet could
    /// not be resolved instead of printing a command built from the label.
    #[test]
    fn paused_line_without_a_resolvable_fleet_names_no_command() {
        let home = tempfile::tempdir().unwrap();
        let mut s = status(State::Paused, 0, None);
        s.run.kind = RunKind::Fleet;
        s.run.label = "fleet dev loop".into();
        s.run.channel_id = None;
        let line = paused_line(home.path(), &s).unwrap();
        assert!(line.contains("no checkpoint"), "{line}");
        assert!(!line.contains("mur fleet stop"), "{line}");
    }

    /// `print_status` is the shared renderer for `mur job status` AND
    /// `mur fleet status` (spec §4: one derivation, many renderers — these
    /// two share even their renderer). Rendering into a writer makes that
    /// sharing testable: the state/liveness lines must appear verbatim.
    #[test]
    fn print_status_renders_state_and_liveness_lines() {
        let s = status(State::Running, std::process::id(), Some(1));
        let mut out = Vec::new();
        print_status(&mut out, &s);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("state     running\n"),
            "missing the state line: {text}"
        );
        assert!(
            text.contains("liveness  alive\n"),
            "missing the liveness line: {text}"
        );
        assert!(
            text.contains(&format!("pid       {}\n", std::process::id())),
            "missing the pid line: {text}"
        );
    }

    /// #2954: a step's row says which attempt is current, and a first
    /// attempt adds nothing to the row.
    #[test]
    fn print_status_names_a_steps_current_attempt() {
        let mut s = status(State::Done, 0, Some(1));
        let step = |id: &str, attempt| crate::run_status::StepState {
            id: id.into(),
            member: None,
            state: State::Done,
            started_at: None,
            ended_at: None,
            error: None,
            attempt,
        };
        s.run.steps = vec![
            step("first", Default::default()),
            step(
                "again",
                crate::run_status::StepAttempt {
                    rerun: 1,
                    retry: 2,
                    reused: false,
                },
            ),
        ];
        let mut out = Vec::new();
        print_status(&mut out, &s);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("step first        done      -\n"), "{text}");
        assert!(
            text.contains("step again        done      -  [rerun 1 · retry 2]\n"),
            "{text}"
        );
    }

    /// A rebuilt record (no heartbeat, pid 0) must not print a bare
    /// `pid 0`, which reads like a real pid out of context — it must say
    /// the pid is unknown and why.
    #[test]
    fn print_status_renders_a_rebuilt_pid_honestly() {
        let s = status(State::Running, 0, None);
        let mut out = Vec::new();
        print_status(&mut out, &s);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("pid       unknown (record rebuilt)\n"),
            "a rebuilt record did not say the pid is unknown: {text}"
        );
        assert!(
            !text.contains("pid       0\n"),
            "a rebuilt record printed a bare pid 0: {text}"
        );
    }

    /// The two rebuilt-record lines must agree. A non-zero pid left in a
    /// rebuilt record must not make the pid line speak as fact while the
    /// heartbeat line admits the record was rebuilt — one predicate, one
    /// story.
    #[test]
    fn a_rebuilt_record_never_prints_a_pid_as_fact() {
        let s = status(State::Running, 4242, None);
        let mut out = Vec::new();
        print_status(&mut out, &s);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("pid       unknown (record rebuilt)\n"),
            "a rebuilt record printed its stale pid as fact: {text}"
        );
        assert!(
            !text.contains("pid       4242\n"),
            "a rebuilt record printed a bare pid: {text}"
        );
    }

    /// A crashed run — `running` on disk with no process — is the single most
    /// important row in the list. Filtering it out as "not running" would
    /// hide exactly what the operator came to find.
    #[test]
    fn crashed_run_stays_visible_in_the_default_list() {
        let s = status(State::Running, dead_pid(), Some(1));
        assert_eq!(s.liveness, Liveness::Dead);
        assert!(
            visible_in_list(&s),
            "a crashed run was filtered out of the list"
        );
    }

    /// #1622 follow-up: a run whose process died long ago without a result
    /// must not keep reading `running`. Both renderers (`mur job status` /
    /// `mur fleet status` share `print_status`; `mur job list` uses the same
    /// label) say `abandoned`, while liveness still says `DEAD`.
    #[test]
    fn a_dead_run_past_grace_renders_as_abandoned_not_running() {
        let grace_secs =
            crate::run_status::abandon::grace(chrono::Duration::seconds(30)).num_seconds();
        let s = status(State::Running, dead_pid(), Some(grace_secs + 60));
        assert!(s.abandoned);
        assert_eq!(state_cell(&s), "abandoned");
        let mut out = Vec::new();
        print_status(&mut out, &s);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("state     abandoned\n"), "{text}");
        assert!(text.contains("liveness  DEAD\n"), "{text}");
        assert!(
            !text.contains("state     running"),
            "a long-dead run still reads as running: {text}"
        );
        let note = text
            .lines()
            .find(|l| l.starts_with("note"))
            .unwrap_or_else(|| panic!("no explanation line:\n{text}"));
        assert!(note.contains("not a failure"), "{note}");
    }

    /// Inside the grace window a result may still reconcile from the
    /// channel, so the stored state is shown as-is; a stalled live process
    /// is never abandoned.
    #[test]
    fn a_fresh_crash_or_a_stall_is_not_called_abandoned() {
        let fresh = status(State::Running, dead_pid(), Some(5));
        assert!(!fresh.abandoned);
        assert_eq!(state_cell(&fresh), "running");

        let stalled = status(State::Running, std::process::id(), Some(100_000));
        assert_eq!(stalled.liveness, Liveness::Stalled);
        assert!(!stalled.abandoned);
        assert_eq!(state_cell(&stalled), "running");
    }

    #[test]
    fn unfinished_runs_are_visible_and_finished_ones_are_not() {
        let live = std::process::id();
        assert!(visible_in_list(&status(State::Running, live, Some(1))));
        assert!(visible_in_list(&status(State::Blocked, live, Some(1))));
        assert!(visible_in_list(&status(State::Running, live, Some(999))));
        for terminal in [State::Done, State::Failed, State::Stopped] {
            assert!(
                !visible_in_list(&status(terminal, live, Some(1))),
                "{terminal:?} should be hidden without --all"
            );
        }
    }

    /// #1674: one unreadable `run.json` must not hide every other run. The
    /// good run is listed and the bad one is reported by id, not dropped.
    #[test]
    fn list_skips_an_unreadable_run_and_reports_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mur_home = tmp.path();
        let mut good = status(State::Running, std::process::id(), Some(1)).run;
        good.run_id = "run-good".into();
        store::save(mur_home, &good).unwrap();
        // No sidecar, so `status_of` cannot rebuild it from a channel either.
        let bad = store::run_path(mur_home, "run-bad");
        std::fs::create_dir_all(bad.parent().unwrap()).unwrap();
        std::fs::write(&bad, b"{ not json").unwrap();

        let (rows, unreadable) = collect_list_rows(mur_home, true).unwrap();

        let ids: Vec<_> = rows.iter().map(|r| r.run.run_id.as_str()).collect();
        assert_eq!(
            ids,
            ["run-good"],
            "the bad record must not hide the good one"
        );
        assert_eq!(unreadable.len(), 1);
        assert_eq!(unreadable[0].0, "run-bad", "the skipped run must be named");
    }
}
