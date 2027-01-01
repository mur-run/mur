//! Background bash jobs: the table behind `bash`'s yield.
//!
//! Spec `2026-09-12-bash-yield-not-kill-design.md`. A timeout is a yield (D1):
//! the child keeps running here, owned by a pump task, as a process group
//! (D9), stamped with the task that started it (D8), its output masked as it
//! streams (D10) into a spool file and a bounded tail (D7).

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::secrets::{SecretVault, StreamMasker};

/// D12: a constant, not a profile key. A doom-looping model must not
/// fork-bomb the host.
pub const MAX_JOBS: usize = 8;

/// Read-only `mur ...` status queries (`mur fleet status`) are one-shot and
/// exit in moments, so they do not draw on `MAX_JOBS` — a turn that has filled
/// the cap must still be able to look at what is running. They get a small cap
/// of their own so the exemption cannot become a way around D12.
pub const MAX_STATUS_JOBS: usize = 4;

/// How much of a job's command the `TooMany` refusal quotes back.
const CMD_PREVIEW_CHARS: usize = 80;
/// Per-stream in-memory retention; the reply never carries more than this.
pub const TAIL_BYTES: usize = 16 * 1024;
/// The spool stops growing here; the tail stays live.
pub const SPOOL_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Under the agent home: where every job's `j-<uuid>.log` spool goes.
pub const SPOOL_DIR: &str = "jobs";
/// An exited job nobody collected is dropped after this.
pub const JOB_RESULT_TTL: Duration = Duration::from_secs(60 * 60);
/// SIGTERM → this → SIGKILL, on the whole group.
/// A running job nobody has polled and that has printed nothing for this long
/// is presumed abandoned. It is only ever reclaimed when its lane is full and a
/// new command needs the slot — never on a timer.
pub const IDLE_RECLAIM: Duration = Duration::from_secs(30 * 60);

pub const KILL_GRACE: Duration = Duration::from_secs(2);
/// After the shell exits, how long the pump waits for the pipes to drain
/// before recording the exit. A grandchild holding the pipe (`sleep 60 &`)
/// must not make the job look alive.
const DRAIN_GRACE: Duration = Duration::from_millis(250);
const READ_BUF: usize = 8 * 1024;

tokio::task_local! {
    /// The task whose turn is executing the current tool call (D8). Scoped by
    /// `TaskRunner` around both execute sites; read here at spawn.
    pub static CURRENT_TASK_ID: String;
}

pub fn current_task_id() -> Option<String> {
    CURRENT_TASK_ID.try_with(|s| s.clone()).ok()
}

/// How a job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exit {
    /// `None` when a signal ended it.
    pub code: Option<i32>,
    /// `Some("SIGTERM")` / `Some("SIGKILL")` / `Some("taskkill")` when
    /// `kill` ended it.
    pub killed_by: Option<&'static str>,
    pub ended_at: Instant,
}

#[derive(Debug, Default)]
struct Chan {
    /// Masked bytes, head-dropped to the last `TAIL_BYTES`.
    tail: Vec<u8>,
    /// Total masked bytes ever produced on this stream.
    total: u64,
}

#[derive(Debug, Default)]
struct Output {
    stdout: Chan,
    stderr: Chan,
    spool_written: u64,
    spool_capped: bool,
    spool_error: Option<String>,
    /// Last time the child wrote anything.
    last_output: Option<Instant>,
}

struct Job {
    owner: Option<String>,
    /// For display only (the cap refusal, [`Poll`]), so masked whole at
    /// spawn: a later cut cannot keep part of a value (#2917).
    command: String,
    /// A read-only `mur` status query: counted against `MAX_STATUS_JOBS`,
    /// not `MAX_JOBS`.
    status_query: bool,
    pid: u32,
    started_at: Instant,
    spool: Option<PathBuf>,
    out: Arc<Mutex<Output>>,
    done: watch::Receiver<Option<Exit>>,
    /// Set by `kill` before the signal, so the recorded exit names it.
    killed_by: Arc<Mutex<Option<&'static str>>>,
    cursor_stdout: u64,
    cursor_stderr: u64,
    /// Last `bash_wait` / `bash_kill` that named this job.
    last_polled: Instant,
    /// Reclaimed as idle: already signalled, no longer counts against its lane.
    reclaimed: bool,
    /// Ended by a turn cancel / shutdown, not by `bash_kill` (#2613). The
    /// exit then stays in the table for whoever is still waiting on it.
    cancelled: bool,
}

/// What one `bash` / `bash_wait` / `bash_kill` reply gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Poll {
    pub job_id: String,
    pub command: String,
    pub new_stdout: String,
    pub new_stderr: String,
    /// Bytes that fell out of the tails before this poll read them.
    pub skipped: u64,
    /// Sum of both streams' totals — the fingerprint input (D4).
    pub bytes_seen: u64,
    pub elapsed: Duration,
    pub spool: Option<PathBuf>,
    pub spool_note: Option<String>,
    pub exit: Option<Exit>,
    /// The job was ended by a cancel of its turn (#2613), not by the model.
    pub cancelled: bool,
}

pub struct SpawnSpec<'a> {
    pub command: &'a str,
    pub cwd: &'a Path,
    /// `PATH` plus the vault's env pairs — everything the child gets.
    pub env: Vec<(String, String)>,
    pub spool_dir: &'a Path,
    pub vault: Option<Arc<SecretVault>>,
    /// Held until the child exits (cross-agent cargo cap), then dropped.
    pub slot: Option<crate::tools::bash_cargo_slot::CargoSlot>,
    /// Held just as long: a build may need the sccache server only late (#3353).
    pub sccache: Option<crate::agent_paths::sccache_server::ServerHold>,
}

#[derive(Debug, thiserror::Error)]
pub enum JobError {
    #[error(
        "job cap reached ({MAX_JOBS} commands, {MAX_STATUS_JOBS} `mur` status queries) — bash_wait or bash_kill one first:\n{0}"
    )]
    TooMany(String),
    #[error("spawn failed: {0}")]
    Spawn(#[source] std::io::Error),
    #[error("no such job {0}; jobs known: {1}")]
    Unknown(String, String),
}

pub struct JobTable {
    jobs: Mutex<HashMap<String, Job>>,
    idle_after: Duration,
}

impl Default for JobTable {
    fn default() -> Self {
        Self {
            jobs: Mutex::default(),
            idle_after: IDLE_RECLAIM,
        }
    }
}

impl JobTable {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    #[cfg(test)]
    fn with_idle_after(idle_after: Duration) -> Arc<Self> {
        Arc::new(Self {
            jobs: Mutex::default(),
            idle_after,
        })
    }

    /// Free one slot in a full lane: the running job in it that has gone
    /// longest without a poll or any output, if that exceeds `idle_after`.
    /// SIGTERMs it now and escalates to SIGKILL after `KILL_GRACE`; the exit
    /// stays collectable by `bash_wait` and names the signal.
    fn reclaim_idle(&self, jobs: &mut HashMap<String, Job>, status_query: bool) -> Option<String> {
        let now = Instant::now();
        let idle_of = |j: &Job| {
            let seen = j.out.lock().unwrap_or_else(|e| e.into_inner()).last_output;
            now.duration_since(seen.map_or(j.last_polled, |o| o.max(j.last_polled)))
        };
        let (id, idle) = jobs
            .iter()
            .filter(|(_, j)| {
                j.status_query == status_query && !j.reclaimed && j.done.borrow().is_none()
            })
            .map(|(id, j)| (id.clone(), idle_of(j)))
            .filter(|(_, idle)| *idle >= self.idle_after)
            .max_by_key(|(_, idle)| *idle)?;
        let j = jobs.get_mut(&id)?;
        j.reclaimed = true;
        *j.killed_by.lock().unwrap_or_else(|e| e.into_inner()) = Some(FIRST_SIGNAL);
        signal_group(j.pid, Signal::Term);
        let (pid, mut done, killed_by) = (j.pid, j.done.clone(), j.killed_by.clone());
        tokio::spawn(async move {
            if tokio::time::timeout(KILL_GRACE, done.wait_for(|e| e.is_some()))
                .await
                .is_err()
            {
                *killed_by.lock().unwrap_or_else(|e| e.into_inner()) = Some(SECOND_SIGNAL);
                signal_group(pid, Signal::Kill);
            }
        });
        Some(format!("{id} (idle {}s)", idle.as_secs()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Job>> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn known(jobs: &HashMap<String, Job>) -> String {
        let mut ids: Vec<&str> = jobs.keys().map(String::as_str).collect();
        ids.sort_unstable();
        if ids.is_empty() {
            "none".to_string()
        } else {
            ids.join(", ")
        }
    }

    /// Drop exited jobs nobody collected within `JOB_RESULT_TTL`.
    fn reap_expired(&self) {
        let now = Instant::now();
        self.lock().retain(|_, j| match &*j.done.borrow() {
            Some(e) => now.duration_since(e.ended_at) < JOB_RESULT_TTL,
            None => true,
        });
    }

    pub fn running_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .lock()
            .iter()
            .filter(|(_, j)| j.done.borrow().is_none())
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort_unstable();
        ids
    }

    pub fn pid(&self, job_id: &str) -> Option<u32> {
        self.lock().get(job_id).map(|j| j.pid)
    }

    pub fn spawn(&self, spec: SpawnSpec<'_>) -> Result<String, JobError> {
        self.reap_expired();
        let mut jobs = self.lock();
        let running = self.running_ids_locked(&jobs);
        let status_query = mur_common::hitl::bash_class::is_mur_status_query(spec.command);
        let in_lane = running
            .iter()
            .filter(|id| {
                jobs.get(*id)
                    .is_some_and(|j| j.status_query == status_query && !j.reclaimed)
            })
            .count();
        let cap = if status_query {
            MAX_STATUS_JOBS
        } else {
            MAX_JOBS
        };
        if in_lane >= cap && self.reclaim_idle(&mut jobs, status_query).is_none() {
            return Err(JobError::TooMany(Self::describe_running(&jobs, &running)));
        }
        let mut cmd = Command::new("bash");
        cmd.arg("-c")
            .arg(spec.command)
            .current_dir(spec.cwd)
            // Nothing inherited: `spec.env` is the whole environment, so the
            // runtime's own `SSH_AUTH_SOCK` or a stray token cannot leak.
            .env_clear()
            .envs(spec.env)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        // D9: the child leads its own group so `kill` reaches `cargo`, test
        // binaries and pipeline stages, not just the shell. A `setpgid`
        // failure surfaces as a spawn error — never an ungrouped child that
        // `bash_kill` would then lie about.
        #[cfg(unix)]
        cmd.process_group(0);
        // Spec 2026-12-06 D2L: only bash children may reach the PTY broker.
        #[cfg(unix)]
        crate::sandbox::pty_broker::arm_child(&mut cmd);
        #[cfg(unix)]
        crate::sandbox::pty_lifeline::arm_child(&mut cmd);
        let mut child = cmd.spawn().map_err(JobError::Spawn)?;
        let pid = child.id().unwrap_or(0);
        let id = format!("j-{}", uuid::Uuid::now_v7());
        let (spool_path, spool_file, spool_error) = match std::fs::create_dir_all(spec.spool_dir)
            .and_then(|()| {
                let p = spec.spool_dir.join(format!("{id}.log"));
                std::fs::File::create(&p).map(|f| (p, f))
            }) {
            Ok((p, f)) => (Some(p), Some(f), None),
            Err(e) => (None, None, Some(e.to_string())),
        };
        let out = Arc::new(Mutex::new(Output {
            spool_error,
            ..Default::default()
        }));
        let shown = match &spec.vault {
            Some(v) => v.mask(spec.command).into_owned(),
            None => spec.command.to_string(),
        };
        let (done_tx, done_rx) = watch::channel(None);
        let killed_by = Arc::new(Mutex::new(None));
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        tokio::spawn(pump(
            child,
            stdout,
            stderr,
            out.clone(),
            spool_file,
            done_tx,
            spec.vault,
            killed_by.clone(),
            (spec.slot, spec.sccache),
        ));
        jobs.insert(
            id.clone(),
            Job {
                owner: current_task_id(),
                command: shown,
                status_query,
                pid,
                started_at: Instant::now(),
                spool: spool_path,
                out,
                done: done_rx,
                killed_by,
                cursor_stdout: 0,
                cursor_stderr: 0,
                last_polled: Instant::now(),
                reclaimed: false,
                cancelled: false,
            },
        );
        Ok(id)
    }

    /// One line per live job — id, age, command — so the caller can pick one
    /// to `bash_kill` instead of guessing from bare ids.
    fn describe_running(jobs: &HashMap<String, Job>, ids: &[String]) -> String {
        ids.iter()
            .filter_map(|id| jobs.get(id).map(|j| (id, j)))
            .map(|(id, j)| {
                let mut cmd: String = j.command.chars().take(CMD_PREVIEW_CHARS).collect();
                if j.command.chars().count() > CMD_PREVIEW_CHARS {
                    cmd.push('…');
                }
                let cmd = cmd.replace('\n', " ");
                format!("  {id} ({}s): {cmd}", j.started_at.elapsed().as_secs())
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn running_ids_locked(&self, jobs: &HashMap<String, Job>) -> Vec<String> {
        let mut ids: Vec<String> = jobs
            .iter()
            .filter(|(_, j)| j.done.borrow().is_none())
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort_unstable();
        ids
    }

    fn done_of(&self, job_id: &str) -> Result<watch::Receiver<Option<Exit>>, JobError> {
        let mut jobs = self.lock();
        if let Some(j) = jobs.get_mut(job_id) {
            j.last_polled = Instant::now();
        }
        jobs.get(job_id)
            .map(|j| j.done.clone())
            .ok_or_else(|| JobError::Unknown(job_id.to_string(), Self::known(&jobs)))
    }

    /// Wait up to `wait` for the job to exit, then report what is new since
    /// the last poll. An exited job is removed once reported.
    pub async fn poll(&self, job_id: &str, wait: Duration) -> Result<Poll, JobError> {
        let mut done = self.done_of(job_id)?;
        if done.borrow().is_none() && !wait.is_zero() {
            let _ = tokio::time::timeout(wait, done.wait_for(|e| e.is_some())).await;
        }
        self.take_snapshot(job_id)
    }

    /// SIGTERM the group, wait `KILL_GRACE`, SIGKILL it, then report.
    pub async fn kill(&self, job_id: &str) -> Result<Poll, JobError> {
        self.kill_within(job_id, KILL_GRACE).await
    }

    /// `kill` with a caller-chosen grace: SIGTERM, wait `grace`, SIGKILL,
    /// wait `grace` for the reap. Worst case is `2 x grace`.
    async fn kill_within(&self, job_id: &str, grace: Duration) -> Result<Poll, JobError> {
        self.signal_and_wait(job_id, grace, false).await?;
        self.take_snapshot(job_id)
    }

    /// SIGTERM, wait `grace`, SIGKILL, wait `grace` for the reap. Reports
    /// nothing and removes nothing: the exit stays for the next poll.
    /// `cancel` marks the job as ended by its turn's cancel (#2613).
    async fn signal_and_wait(
        &self,
        job_id: &str,
        grace: Duration,
        cancel: bool,
    ) -> Result<(), JobError> {
        let (pid, mut done, killed_by) = {
            let mut jobs = self.lock();
            let known = Self::known(&jobs);
            let j = jobs
                .get_mut(job_id)
                .ok_or_else(|| JobError::Unknown(job_id.to_string(), known))?;
            if cancel && j.done.borrow().is_none() {
                j.cancelled = true;
            }
            (j.pid, j.done.clone(), j.killed_by.clone())
        };
        if done.borrow().is_none() {
            *killed_by.lock().unwrap_or_else(|e| e.into_inner()) = Some(FIRST_SIGNAL);
            signal_group(pid, Signal::Term);
            if tokio::time::timeout(grace, done.wait_for(|e| e.is_some()))
                .await
                .is_err()
            {
                *killed_by.lock().unwrap_or_else(|e| e.into_inner()) = Some(SECOND_SIGNAL);
                signal_group(pid, Signal::Kill);
                let _ = tokio::time::timeout(grace, done.wait_for(|e| e.is_some())).await;
            }
        }
        Ok(())
    }

    /// Hold the table while `f` runs, then give `job_id` to the task it
    /// names, if any.
    #[cfg(all(test, unix))]
    pub(crate) fn hand_over_while_held_for_tests(
        &self,
        job_id: &str,
        f: impl FnOnce() -> Option<String>,
    ) {
        let mut jobs = self.lock();
        if let Some(owner) = f() {
            jobs.get_mut(job_id).expect("a known job").owner = Some(owner);
        }
    }

    /// D3/D8: end every running job the given task started.
    pub async fn kill_owned_by(&self, task_id: &str) -> usize {
        self.kill_listed(self.running_owned_by(task_id)).await
    }

    /// The running jobs the given task started, for [`Self::kill_listed`].
    pub(crate) fn running_owned_by(&self, task_id: &str) -> Vec<String> {
        self.lock()
            .iter()
            .filter(|(_, j)| j.owner.as_deref() == Some(task_id) && j.done.borrow().is_none())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// End these jobs as their turn's cancel does.
    pub(crate) async fn kill_listed(&self, ids: Vec<String>) -> usize {
        self.kill_each(ids, KILL_GRACE).await
    }

    /// Every running job, whoever started it.
    pub async fn kill_all(&self) -> usize {
        self.kill_all_within(KILL_GRACE).await
    }

    /// Runtime shutdown: `kill_all` with a shorter grace, so the last step
    /// of a stop fits the service manager's budget (#1909). Bounded by
    /// `2 x grace` however many jobs ignore SIGTERM.
    pub async fn kill_all_within(&self, grace: Duration) -> usize {
        self.kill_each(self.running_ids(), grace).await
    }

    /// Kill the jobs concurrently: each kill may sit out its full grace on
    /// a SIGTERM-ignoring group, and serial waits would stack those past a
    /// shutdown's stop budget (#1909).
    ///
    /// The exits are NOT taken (#2613): a foreground `bash` may still be
    /// waiting on one of these jobs, and the report is its to collect. An
    /// exit nobody collects is dropped by `reap_expired` after the TTL.
    async fn kill_each(&self, ids: Vec<String>, grace: Duration) -> usize {
        futures::future::join_all(ids.iter().map(|id| self.signal_and_wait(id, grace, true)))
            .await
            .into_iter()
            .filter(|r| r.is_ok())
            .count()
    }

    fn take_snapshot(&self, job_id: &str) -> Result<Poll, JobError> {
        let mut jobs = self.lock();
        // Two steps, not `get_mut(..).ok_or_else(..)`: the closure would
        // borrow `jobs` while `get_mut` holds it mutably.
        if !jobs.contains_key(job_id) {
            return Err(JobError::Unknown(job_id.to_string(), Self::known(&jobs)));
        }
        let j = jobs.get_mut(job_id).expect("checked above");
        let exit = j.done.borrow().clone();
        let (new_stdout, new_stderr, skipped, bytes_seen, spool_note) = {
            let o = j.out.lock().unwrap_or_else(|e| e.into_inner());
            let (so, sk1) = read_since(&o.stdout, &mut j.cursor_stdout);
            let (se, sk2) = read_since(&o.stderr, &mut j.cursor_stderr);
            let note = if let Some(e) = &o.spool_error {
                Some(format!("spool unavailable: {e}"))
            } else if o.spool_capped {
                Some(format!(
                    "spool capped at {} MiB; later output only in this tail",
                    SPOOL_MAX_BYTES / (1024 * 1024)
                ))
            } else {
                None
            };
            (so, se, sk1 + sk2, o.stdout.total + o.stderr.total, note)
        };
        let poll = Poll {
            job_id: job_id.to_string(),
            command: j.command.clone(),
            new_stdout,
            new_stderr,
            skipped,
            bytes_seen,
            elapsed: exit
                .as_ref()
                .map(|e| e.ended_at.duration_since(j.started_at))
                .unwrap_or_else(|| j.started_at.elapsed()),
            spool: j.spool.clone(),
            spool_note,
            exit,
            cancelled: j.cancelled,
        };
        if poll.exit.is_some() {
            // Reported once; a second wait on it is "no such job" (§4).
            jobs.remove(job_id);
        }
        Ok(poll)
    }
}

/// Bytes of `chan` from `*cursor` to the end, bounded by what the tail still
/// holds. Advances the cursor. Returns `(text, skipped)`.
fn read_since(chan: &Chan, cursor: &mut u64) -> (String, u64) {
    let tail_start = chan.total - chan.tail.len() as u64;
    let from = (*cursor).max(tail_start);
    let skipped = from - *cursor;
    let text = String::from_utf8_lossy(&chan.tail[(from - tail_start) as usize..]).into_owned();
    *cursor = chan.total;
    (text, skipped)
}

#[derive(Clone, Copy)]
pub(crate) enum Signal {
    Term,
    Kill,
}

#[cfg(unix)]
const FIRST_SIGNAL: &str = "SIGTERM";
#[cfg(unix)]
const SECOND_SIGNAL: &str = "SIGKILL";
#[cfg(not(unix))]
const FIRST_SIGNAL: &str = "taskkill";
#[cfg(not(unix))]
const SECOND_SIGNAL: &str = "taskkill";

#[cfg(unix)]
pub(crate) fn signal_group(pid: u32, sig: Signal) {
    let sig = match sig {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    // SAFETY: `pid` came from `Child::id()` of a child we spawned with
    // `process_group(0)`, so it is also the group id; `killpg` on a raw pgid
    // has no memory-safety hazard, and a dead group returns ESRCH.
    unsafe {
        libc::killpg(pid as libc::pid_t, sig);
    }
}

#[cfg(not(unix))]
pub(crate) fn signal_group(pid: u32, _sig: Signal) {
    // ponytail: taskkill /T kills the tree on Windows; Job Objects if a
    // Windows user reports an orphan this misses.
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    // SAFETY: signal 0 probes existence only.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[allow(clippy::too_many_arguments)]
async fn pump(
    mut child: Child,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    out: Arc<Mutex<Output>>,
    spool: Option<std::fs::File>,
    done: watch::Sender<Option<Exit>>,
    vault: Option<Arc<SecretVault>>,
    killed_by: Arc<Mutex<Option<&'static str>>>,
    held: impl Send + 'static,
) {
    let spool = spool.map(|f| Arc::new(Mutex::new(f)));
    let a = tokio::spawn(copy_stream(
        stdout,
        Which::Stdout,
        out.clone(),
        spool.clone(),
        vault.as_ref().map(|v| v.masker()),
    ));
    let b = tokio::spawn(copy_stream(
        stderr,
        Which::Stderr,
        out.clone(),
        spool.clone(),
        vault.as_ref().map(|v| v.masker()),
    ));
    let status = child.wait().await;
    drop(held);
    // Bounded drain: a grandchild holding the pipe open must not keep the
    // job "running" after the shell is gone. Dropping the handles detaches
    // the readers; they keep appending to the tail until EOF.
    let _ = tokio::time::timeout(DRAIN_GRACE, async {
        let _ = a.await;
        let _ = b.await;
    })
    .await;
    let code = match status {
        Ok(s) => s.code(),
        Err(e) => {
            out.lock()
                .unwrap_or_else(|e| e.into_inner())
                .stderr
                .append(format!("\n[wait failed: {e}]").as_bytes());
            None
        }
    };
    let exit = Exit {
        code,
        killed_by: *killed_by.lock().unwrap_or_else(|e| e.into_inner()),
        ended_at: Instant::now(),
    };
    let _ = done.send(Some(exit));
}

#[derive(Clone, Copy)]
enum Which {
    Stdout,
    Stderr,
}

impl Chan {
    fn append(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        self.tail.extend_from_slice(bytes);
        if self.tail.len() > TAIL_BYTES {
            let drop = self.tail.len() - TAIL_BYTES;
            self.tail.drain(..drop);
        }
    }
}

async fn copy_stream<R: AsyncRead + Unpin>(
    reader: Option<R>,
    which: Which,
    out: Arc<Mutex<Output>>,
    spool: Option<Arc<Mutex<std::fs::File>>>,
    mut masker: Option<StreamMasker>,
) {
    let Some(mut r) = reader else { return };
    let mut buf = vec![0u8; READ_BUF];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let bytes = match masker.as_mut() {
                    Some(m) => m.push(&buf[..n]),
                    None => buf[..n].to_vec(),
                };
                append(&out, which, spool.as_deref(), &bytes, SPOOL_MAX_BYTES);
            }
        }
    }
    if let Some(m) = masker.as_mut() {
        let rest = m.finish();
        append(&out, which, spool.as_deref(), &rest, SPOOL_MAX_BYTES);
    }
}

/// One masked chunk into the tail and the spool. `cap` is a parameter so the
/// cap path is testable without writing 64 MiB.
fn append(
    out: &Mutex<Output>,
    which: Which,
    spool: Option<&Mutex<std::fs::File>>,
    bytes: &[u8],
    cap: u64,
) {
    if bytes.is_empty() {
        return;
    }
    let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
    o.last_output = Some(Instant::now());
    match which {
        Which::Stdout => o.stdout.append(bytes),
        Which::Stderr => o.stderr.append(bytes),
    }
    let Some(f) = spool else { return };
    if o.spool_capped || o.spool_error.is_some() {
        return;
    }
    let room = cap.saturating_sub(o.spool_written) as usize;
    let take = bytes.len().min(room);
    let res = f
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .write_all(&bytes[..take]);
    match res {
        // A logging failure never touches the child (§4).
        Err(e) => o.spool_error = Some(e.to_string()),
        Ok(()) => {
            o.spool_written += take as u64;
            if take < bytes.len() {
                o.spool_capped = true;
            }
        }
    }
}

#[cfg(test)]
mod tests;
