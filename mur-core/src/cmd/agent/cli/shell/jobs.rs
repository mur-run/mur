//! The background job table: commands the user sent to the background with
//! `!cmd &` (or detached from the foreground slot), their output tails, and
//! the per-channel queue of finished output waiting for the agent.
//!
//! Pure bookkeeping — nothing here spawns or awaits. The one side effect is
//! signalling process groups, on `/jobs kill` (via the cancel oneshot) and on drop
//! (directly, so a panicking or exiting murmur never leaves a job behind).

use std::path::{Path, PathBuf};
use std::time::Instant;

use tokio::sync::oneshot;

use super::{Detached, OwnedPid, cap_tail, signal_group};
use super::{SIGKILL_NUM, SIGTERM_NUM, TERM_IS_GRACEFUL};

/// Most background jobs one murmur session holds at once.
pub const MAX_JOBS: usize = 8;
/// Bytes of each job's output kept in memory; the spool holds the rest.
pub const JOB_TAIL_BYTES: usize = 16 * 1024;
/// Largest spool slice `/jobs <id>` will show.
pub const JOB_VIEW_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Origin tag for a conversation that has no channel yet.
pub const UNSAVED_TAG: &str = "new";

pub fn jobs_full_note() -> String {
    format!("{MAX_JOBS} jobs running — stop one first with /jobs kill N")
}

/// Where a job was started: the session epoch plus the channel id, if one existed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobOrigin {
    pub epoch: u64,
    pub channel_id: Option<String>,
    pub tag: String,
}

pub struct Job {
    pub id: u64,
    pub gen_id: u64,
    pub pid: OwnedPid,
    /// `None` once `/jobs kill` fired.
    pub cancel: Option<oneshot::Sender<()>>,
    pub cmd: String,
    pub started: Instant,
    /// At most `JOB_TAIL_BYTES` (plus the truncation marker's slack).
    pub tail: String,
    pub origin: JobOrigin,
    pub spool: Option<PathBuf>,
}

/// Which conversation a job's output belongs to, seen from the current one.
#[derive(Debug, PartialEq, Eq)]
pub enum Home {
    Current,
    Other(String),
    Lost,
}

/// What to do with a finished job's output. There is deliberately no
/// `Start` variant: a job finishing never opens a turn on its own.
#[derive(Debug, PartialEq, Eq)]
pub enum JobRoute {
    Steer(String),
    Queue,
    Skip(&'static str),
}

pub struct Queued {
    pub origin: JobOrigin,
    pub block: String,
}

/// A job that has finished but whose spool is still on disk for `/jobs N`.
pub struct Finished {
    pub id: u64,
    pub cmd: String,
    pub spool: PathBuf,
}

pub struct Jobs {
    next_id: u64,
    jobs: Vec<Job>,
    queued: Vec<Queued>,
    /// No cap: the spool dir is removed at exit and ids are per session.
    finished: Vec<Finished>,
    /// Set once quit's teardown has signalled every group; `Drop` then has
    /// nothing left to back-stop. Cleared by the next `insert`.
    disarmed: bool,
    /// How a group is signalled. Always `signal_group` outside tests, which
    /// swap in a recorder to count what quit's teardown really sends.
    signal: fn(OwnedPid, i32) -> bool,
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            next_id: 0,
            jobs: Vec::new(),
            queued: Vec::new(),
            finished: Vec::new(),
            disarmed: false,
            signal: signal_group,
        }
    }
}

impl Jobs {
    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Job> {
        self.jobs.iter()
    }

    /// Add a job. A full table hands the `Detached` back untouched, so the
    /// caller still owns the process and can keep it in the foreground.
    pub fn insert(
        &mut self,
        d: Detached,
        cmd: String,
        started: Instant,
        tail: String,
        origin: JobOrigin,
        spool: Option<PathBuf>,
    ) -> Result<u64, Detached> {
        if self.jobs.len() >= MAX_JOBS {
            return Err(d);
        }
        self.next_id += 1;
        self.disarmed = false;
        let id = self.next_id;
        self.jobs.push(Job {
            id,
            gen_id: d.gen_id,
            pid: d.pid,
            cancel: Some(d.cancel),
            cmd,
            started,
            tail,
            origin,
            spool,
        });
        Ok(id)
    }

    pub fn get(&self, id: u64) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }

    pub fn latest_id(&self) -> Option<u64> {
        self.jobs.iter().map(|j| j.id).max()
    }

    /// Append output to the job running under `gen_id`; `false` when no job
    /// owns that generation (it belongs to the foreground, or is stale).
    pub fn push_output(&mut self, gen_id: u64, chunk: &str) -> bool {
        let Some(job) = self.jobs.iter_mut().find(|j| j.gen_id == gen_id) else {
            return false;
        };
        job.tail.push_str(chunk);
        if job.tail.len() > JOB_TAIL_BYTES {
            job.tail = cap_tail(&job.tail, JOB_TAIL_BYTES);
        }
        true
    }

    /// Remove the job that just finished under `gen_id`, remembering its
    /// spool so `/jobs N` can still show the output.
    pub fn take_by_gen(&mut self, gen_id: u64) -> Option<Job> {
        let i = self.jobs.iter().position(|j| j.gen_id == gen_id)?;
        let job = self.jobs.remove(i);
        if let Some(spool) = &job.spool {
            self.finished.push(Finished {
                id: job.id,
                cmd: job.cmd.clone(),
                spool: spool.clone(),
            });
        }
        Some(job)
    }

    pub fn finished(&self) -> &[Finished] {
        &self.finished
    }

    /// Job `id`'s command and spool, running or finished. `None` when there
    /// is no such job; `Some((cmd, None))` for a running job without a spool.
    pub fn spool_of(&self, id: u64) -> Option<(&str, Option<&Path>)> {
        if let Some(j) = self.get(id) {
            return Some((j.cmd.as_str(), j.spool.as_deref()));
        }
        self.finished
            .iter()
            .find(|f| f.id == id)
            .map(|f| (f.cmd.as_str(), Some(f.spool.as_path())))
    }

    pub fn take(&mut self, id: u64) -> Option<Job> {
        let i = self.jobs.iter().position(|j| j.id == id)?;
        Some(self.jobs.remove(i))
    }

    /// Undo a `take` that could not complete: the job keeps its id.
    pub fn put_back(&mut self, job: Job) {
        self.jobs.push(job);
        self.jobs.sort_by_key(|j| j.id);
    }

    /// Fire the job's cancel once; its run task does the TERM → KILL escalation.
    pub fn request_kill(&mut self, id: u64) -> Result<(), &'static str> {
        let job = self
            .jobs
            .iter_mut()
            .find(|j| j.id == id)
            .ok_or("no such job")?;
        let cancel = job.cancel.take().ok_or("already stopping")?;
        // A closed receiver means the task already finished; nothing to stop.
        let _ = cancel.send(());
        Ok(())
    }

    /// Kill every group, synchronously and with no grace: TERM then KILL
    /// where TERM is graceful, the single forced TERM where it is not. The
    /// drop and panic path, where nothing is left to wait on an escalation.
    /// Returns whether every signal was delivered (or its group was already
    /// gone); `false` leaves a live group possible.
    pub fn kill_all_now(&mut self) -> bool {
        self.kill_all_with(TERM_IS_GRACEFUL, self.signal)
    }

    /// `kill_all_now` with the platform facts injected, so both shapes are
    /// testable on any host. Where TERM is already a forced tree kill
    /// (`taskkill /F /T` on Windows) a follow-up KILL would only re-run a
    /// synchronous `taskkill` against a dead tree, so it is skipped (#2809).
    fn kill_all_with(
        &self,
        term_is_graceful: bool,
        mut signal: impl FnMut(OwnedPid, i32) -> bool,
    ) -> bool {
        let mut all_ok = true;
        for job in &self.jobs {
            all_ok &= signal(job.pid, SIGTERM_NUM);
            if term_is_graceful {
                all_ok &= signal(job.pid, SIGKILL_NUM);
            }
        }
        all_ok
    }

    /// Record that quit's teardown already signalled every group, so `Drop`
    /// does not repeat it. Only Windows quit calls this: there TERM is a
    /// synchronous `taskkill` and the repeat is a process spawn against a
    /// dead tree (#2809). Unix quit leaves `Drop`'s `killpg` backstop armed.
    ///
    /// Windows quit disarms only after every signal reported success
    /// (#2822); a failed delivery stays armed so `Drop` retries it.
    pub fn disarm(&mut self) {
        self.disarmed = true;
    }

    /// Test seam: route every group signal through `f` instead of the OS.
    #[cfg(test)]
    pub fn set_signal(&mut self, f: fn(OwnedPid, i32) -> bool) {
        self.signal = f;
    }

    /// Signal every group; `true` only if every delivery succeeded.
    pub fn signal_all(&self, sig: i32) -> bool {
        let mut all_ok = true;
        for job in &self.jobs {
            all_ok &= (self.signal)(job.pid, sig);
        }
        all_ok
    }

    pub fn pids(&self) -> Vec<u32> {
        self.jobs.iter().map(|j| j.pid.pid()).collect()
    }

    pub fn enqueue(&mut self, origin: JobOrigin, block: String) {
        self.queued.push(Queued { origin, block });
    }

    pub fn queued_for(&self, cur_epoch: u64, cur_channel: Option<&str>) -> usize {
        self.queued
            .iter()
            .filter(|q| resolve_home(&q.origin, cur_epoch, cur_channel) == Home::Current)
            .count()
    }

    /// Remove and return, in insertion order, the blocks that belong to the
    /// current conversation; other channels' blocks stay queued.
    pub fn take_queued(&mut self, cur_epoch: u64, cur_channel: Option<&str>) -> Vec<String> {
        let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.queued)
            .into_iter()
            .partition(|q| resolve_home(&q.origin, cur_epoch, cur_channel) == Home::Current);
        self.queued = rest;
        mine.into_iter().map(|q| q.block).collect()
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        if !self.disarmed {
            self.kill_all_now();
        }
    }
}

pub fn resolve_home(o: &JobOrigin, cur_epoch: u64, cur_channel: Option<&str>) -> Home {
    if o.epoch == cur_epoch || (o.channel_id.is_some() && o.channel_id.as_deref() == cur_channel) {
        return Home::Current;
    }
    match &o.channel_id {
        Some(id) => Home::Other(id.clone()),
        None => Home::Lost,
    }
}

pub fn route_job_output(
    reaches_agent: bool,
    home: &Home,
    streaming: bool,
    task_id: Option<&str>,
) -> JobRoute {
    if !reaches_agent {
        return JobRoute::Skip("job stopped — not sent to the agent");
    }
    match (home, streaming, task_id) {
        (Home::Lost, _, _) => JobRoute::Skip(
            "job finished, but the conversation it started in was never saved — see /jobs",
        ),
        (Home::Current, true, Some(task)) => JobRoute::Steer(task.to_string()),
        _ => JobRoute::Queue,
    }
}

/// Stand-in for `signal_group` in tests (see `Jobs::set_signal`): records
/// every `(pid, sig)` instead of delivering it. Thread-local, so tests that
/// share a process (plain `cargo test`) never see each other's signals; every
/// caller runs on one thread, `#[tokio::test]` being a current-thread runtime.
#[cfg(test)]
pub mod signal_probe {
    use std::cell::RefCell;

    thread_local! {
        static SENT: RefCell<Vec<(u32, i32)>> = const { RefCell::new(Vec::new()) };
        static FAILS: RefCell<Vec<(u32, i32)>> = const { RefCell::new(Vec::new()) };
    }

    /// Records the signal; reports failure for a pair named by `fail_on`.
    pub fn record(owned: super::OwnedPid, sig: i32) -> bool {
        SENT.with(|s| s.borrow_mut().push((owned.pid(), sig)));
        !FAILS.with(|f| f.borrow().contains(&(owned.pid(), sig)))
    }

    /// From now on, `record` reports `(pid, sig)` as a failed delivery.
    pub fn fail_on(pid: u32, sig: i32) {
        FAILS.with(|f| f.borrow_mut().push((pid, sig)));
    }

    /// Forget every `fail_on`.
    pub fn clear_fails() {
        FAILS.with(|f| f.borrow_mut().clear());
    }

    /// Everything recorded since the last call.
    pub fn take() -> Vec<(u32, i32)> {
        SENT.with(|s| std::mem::take(&mut *s.borrow_mut()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// pid 0 is never signalled (`signal_group` returns early on it).
    fn det(gen_id: u64) -> Detached {
        let (cancel, _) = oneshot::channel();
        Detached {
            gen_id,
            pid: OwnedPid::unowned(0),
            cancel,
        }
    }

    fn origin(epoch: u64, ch: Option<&str>) -> JobOrigin {
        JobOrigin {
            epoch,
            channel_id: ch.map(str::to_string),
            tag: "#1".into(),
        }
    }

    #[test]
    fn ninth_job_is_refused_and_no_job_is_touched() {
        let mut j = Jobs::default();
        for g in 1..=MAX_JOBS as u64 {
            j.insert(
                det(g),
                "x".into(),
                Instant::now(),
                String::new(),
                origin(1, None),
                None,
            )
            .unwrap();
        }
        let back = j.insert(
            det(99),
            "y".into(),
            Instant::now(),
            String::new(),
            origin(1, None),
            None,
        );
        assert!(
            back.is_err(),
            "refused, and the Detached handed back so the caller can keep it"
        );
        assert_eq!(j.len(), MAX_JOBS);
        assert_eq!(
            jobs_full_note(),
            "8 jobs running — stop one first with /jobs kill N"
        );
    }

    #[test]
    fn ids_are_monotonic_and_never_reused() {
        let mut j = Jobs::default();
        let a = j
            .insert(
                det(1),
                "a".into(),
                Instant::now(),
                String::new(),
                origin(1, None),
                None,
            )
            .unwrap();
        j.take(a);
        let b = j
            .insert(
                det(2),
                "b".into(),
                Instant::now(),
                String::new(),
                origin(1, None),
                None,
            )
            .unwrap();
        assert!(b > a);
        assert_eq!(j.latest_id(), Some(b));
    }

    #[test]
    fn output_tail_is_capped_and_routed_by_generation() {
        let mut j = Jobs::default();
        j.insert(
            det(7),
            "c".into(),
            Instant::now(),
            String::new(),
            origin(1, None),
            None,
        )
        .unwrap();
        assert!(!j.push_output(8, "nope"));
        assert!(j.push_output(7, &"z".repeat(JOB_TAIL_BYTES * 2)));
        assert!(j.iter().next().unwrap().tail.len() <= JOB_TAIL_BYTES + 64);
        assert!(j.take_by_gen(8).is_none());
        assert!(j.take_by_gen(7).is_some());
        assert!(j.is_empty());
    }

    #[test]
    fn request_kill_fires_cancel_once() {
        let mut j = Jobs::default();
        let (t, mut r) = oneshot::channel();
        let id = j
            .insert(
                Detached {
                    gen_id: 3,
                    pid: OwnedPid::unowned(0),
                    cancel: t,
                },
                "s".into(),
                Instant::now(),
                String::new(),
                origin(1, None),
                None,
            )
            .unwrap();
        assert_eq!(j.request_kill(id), Ok(()));
        assert_eq!(r.try_recv(), Ok(()));
        assert!(j.request_kill(id).is_err(), "already stopping");
        assert!(j.request_kill(42).is_err(), "no such job");
    }

    #[test]
    fn home_follows_epoch_or_channel_id() {
        assert_eq!(resolve_home(&origin(2, None), 2, None), Home::Current);
        assert_eq!(
            resolve_home(&origin(1, Some("c1")), 5, Some("c1")),
            Home::Current,
            "switched back"
        );
        assert_eq!(
            resolve_home(&origin(1, Some("c1")), 5, Some("c2")),
            Home::Other("c1".into())
        );
        assert_eq!(
            resolve_home(&origin(1, None), 5, None),
            Home::Lost,
            "never-saved conversation left"
        );
    }

    #[test]
    fn a_finished_job_never_opens_a_turn() {
        use JobRoute::*;
        assert_eq!(
            route_job_output(true, &Home::Current, true, Some("t")),
            Steer("t".into())
        );
        assert_eq!(route_job_output(true, &Home::Current, false, None), Queue);
        assert_eq!(route_job_output(true, &Home::Current, true, None), Queue);
        assert_eq!(
            route_job_output(true, &Home::Other("c".into()), true, Some("t")),
            Queue,
            "the live turn belongs to another channel"
        );
        assert!(matches!(
            route_job_output(false, &Home::Current, true, Some("t")),
            Skip(_)
        ));
        assert!(matches!(
            route_job_output(true, &Home::Lost, false, None),
            Skip(_)
        ));
    }

    #[test]
    fn queued_output_rides_only_its_own_channel() {
        let mut j = Jobs::default();
        j.enqueue(origin(1, Some("c1")), "b1".into());
        j.enqueue(origin(2, Some("c2")), "b2".into());
        assert_eq!(j.queued_for(9, Some("c2")), 1);
        assert_eq!(j.take_queued(9, Some("c2")), vec!["b2".to_string()]);
        assert_eq!(j.take_queued(9, Some("c2")), Vec::<String>::new());
        assert_eq!(j.queued_for(9, Some("c1")), 1, "c1's output is untouched");
    }

    /// Record every `(pid, sig)` that `kill_all_with` would deliver. The jobs
    /// use pid 0, so nothing real is signalled, even through `Drop`.
    fn kill_calls(graceful: bool, jobs: u64) -> Vec<(u32, i32)> {
        let mut j = Jobs::default();
        for g in 1..=jobs {
            j.insert(
                det(g),
                "x".into(),
                Instant::now(),
                String::new(),
                origin(1, None),
                None,
            )
            .unwrap();
        }
        let mut calls = Vec::new();
        j.kill_all_with(graceful, |pid, sig| {
            calls.push((pid.pid(), sig));
            true
        });
        calls
    }

    #[test]
    fn kill_all_sends_term_then_kill_when_term_is_graceful() {
        assert_eq!(
            kill_calls(true, 2),
            vec![
                (0, SIGTERM_NUM),
                (0, SIGKILL_NUM),
                (0, SIGTERM_NUM),
                (0, SIGKILL_NUM)
            ]
        );
    }

    /// A table of `n` pid-0 jobs whose signals go to the probe, with the
    /// probe emptied. pid 0 is never delivered by `signal_group` either.
    fn probed_table(n: u64) -> Jobs {
        let mut j = Jobs::default();
        j.set_signal(signal_probe::record);
        for g in 1..=n {
            j.insert(
                det(g),
                "x".into(),
                Instant::now(),
                String::new(),
                origin(1, None),
                None,
            )
            .unwrap();
        }
        signal_probe::take();
        j
    }

    /// What one `kill_all_now` sends per job on this host.
    fn one_kill_per_job() -> Vec<(u32, i32)> {
        if TERM_IS_GRACEFUL {
            vec![(0, SIGTERM_NUM), (0, SIGKILL_NUM)]
        } else {
            vec![(0, SIGTERM_NUM)]
        }
    }

    #[test]
    fn drop_is_the_backstop_for_an_armed_table() {
        // The panic path never reaches `shutdown`, so nothing disarmed it.
        drop(probed_table(2));
        assert_eq!(signal_probe::take(), one_kill_per_job().repeat(2));
    }

    #[test]
    fn drop_after_disarm_signals_nothing() {
        let mut j = probed_table(2);
        j.disarm();
        drop(j);
        assert_eq!(signal_probe::take(), vec![]);
    }

    #[test]
    fn insert_rearms_a_disarmed_table() {
        let mut j = probed_table(1);
        j.disarm();
        j.insert(
            det(9),
            "late".into(),
            Instant::now(),
            String::new(),
            origin(1, None),
            None,
        )
        .unwrap();
        drop(j);
        // Both jobs are in the table, so a job started after teardown is
        // killed too rather than left behind.
        assert_eq!(signal_probe::take(), one_kill_per_job().repeat(2));
    }

    /// A table of jobs on distinct fake pids, so a recorded signal names
    /// its job. Signals go to the probe; nothing is delivered.
    fn probed_pids(pids: &[u32]) -> Jobs {
        let mut j = Jobs::default();
        j.set_signal(signal_probe::record);
        for (g, &pid) in (1..).zip(pids) {
            let mut d = det(g);
            d.pid = OwnedPid::unowned(pid);
            j.insert(
                d,
                "x".into(),
                Instant::now(),
                String::new(),
                origin(1, None),
                None,
            )
            .unwrap();
        }
        j
    }

    /// One failure anywhere makes the whole pass `false`, and the pass still
    /// reaches every job after it (#2822): first job, last job, or only the
    /// KILL escalation after a TERM that landed.
    #[test]
    fn a_failure_anywhere_fails_the_pass_without_cutting_it_short() {
        const A: u32 = 4_200_001;
        const B: u32 = 4_200_002;
        let (t, k) = (SIGTERM_NUM, SIGKILL_NUM);
        for (graceful, fail, full) in [
            (true, (A, t), vec![(A, t), (A, k), (B, t), (B, k)]),
            (true, (B, k), vec![(A, t), (A, k), (B, t), (B, k)]),
            (false, (A, t), vec![(A, t), (B, t)]),
            (false, (B, t), vec![(A, t), (B, t)]),
        ] {
            let mut j = probed_pids(&[A, B]);
            signal_probe::clear_fails();
            assert!(j.kill_all_with(graceful, signal_probe::record), "all ok");
            signal_probe::take();

            signal_probe::fail_on(fail.0, fail.1);
            assert!(!j.kill_all_with(graceful, signal_probe::record), "{fail:?}");
            assert_eq!(
                signal_probe::take(),
                full,
                "every job still signalled, {fail:?}"
            );
            assert_eq!(j.signal_all(t), fail.1 != t, "signal_all, {fail:?}");

            signal_probe::clear_fails();
            j.disarm();
            drop(j);
            signal_probe::take();
        }
    }

    #[test]
    fn kill_all_sends_one_signal_per_job_when_term_already_forces() {
        // Windows: `signal_group` is an unconditional `taskkill /F /T`, so a
        // second call per job is a redundant process spawn.
        assert_eq!(
            kill_calls(false, 2),
            vec![(0, SIGTERM_NUM), (0, SIGTERM_NUM)]
        );
    }

    /// Only CI runs this: it needs real Windows processes.
    #[cfg(windows)]
    #[test]
    fn kill_all_now_reaps_every_job_on_windows() {
        use std::time::Duration;

        /// Kills and reaps whatever is still running when the test ends,
        /// including on an early assert failure.
        struct Pings(Vec<std::process::Child>, Vec<OwnedPid>);
        impl Drop for Pings {
            fn drop(&mut self) {
                for c in &mut self.0 {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                for &o in &self.1 {
                    super::super::owned::release(o);
                }
            }
        }

        let spawn = || {
            std::process::Command::new("ping")
                .args(["-n", "60", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };
        let mut pings = Pings(vec![spawn(), spawn()], Vec::new());
        // Both must be running first, or "ended" below proves nothing.
        for (i, c) in pings.0.iter_mut().enumerate() {
            assert!(c.try_wait().unwrap().is_none(), "job {i} never ran");
        }
        let ids: Vec<u32> = pings.0.iter().map(|c| c.id()).collect();
        // Spawned here rather than through `run::spawn`, so claim them the way
        // it would: `signal_group` refuses a pid murmur does not own (#2851).
        for &pid in &ids {
            pings.1.push(super::super::owned::claim(pid));
        }
        let mut j = Jobs::default();
        for (g, pid) in [(1, pings.1[0]), (2, pings.1[1])] {
            let (cancel, _) = oneshot::channel();
            j.insert(
                Detached {
                    gen_id: g,
                    pid,
                    cancel,
                },
                "ping".into(),
                Instant::now(),
                String::new(),
                origin(1, None),
                None,
            )
            .unwrap();
        }
        j.kill_all_now();
        // One deadline for both: poll rather than `wait()`, since a kill that
        // missed would block for the 60 s the ping has left. (The `taskkill`
        // inside `kill_all_now` is synchronous and not covered by this.)
        let end = Instant::now() + Duration::from_secs(10);
        let mut status = [None, None];
        while Instant::now() < end && status.iter().any(Option::is_none) {
            for (c, st) in pings.0.iter_mut().zip(&mut status) {
                if st.is_none() {
                    *st = c.try_wait().unwrap();
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // A 60 s ping that exits 0 ran to completion: the kill missed it.
        for (i, st) in status.iter().enumerate() {
            assert!(st.is_some_and(|s| !s.success()), "job {i} survived");
        }
    }
}
