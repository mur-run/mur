//! Saving a settled job without stopping the caller (#2845). A failed write is
//! reported to the operator on two channels — a `tracing::warn!` event and a
//! line on stderr — instead of being discarded.

use std::io::Write;
use std::path::Path;

use mur_common::fleet::Job;

use super::jobs::save_job;

/// The `message` of the `tracing::warn!` event a failed save emits.
pub(super) const SAVE_FAILED_EVENT: &str = "fleet job: settled state not saved";

/// [`save_job`] for paths that settle a job and must keep going (a loop
/// iteration's exit, a stop while paused). The write stays best-effort, but a
/// failure is reported instead of discarded, so the operator learns the YAML
/// no longer matches what the loop did. Returns whether the job was persisted.
///
/// Nothing retries this write, and nothing guarantees the intended outcome is
/// rebuilt or saved later. A broken store still fails loudly at the next
/// claim, whose own `save_job` propagates the error. A record left `running`
/// may be moved later by `jobs::reconcile_jobs`, best-effort only, working
/// from other evidence than this call's `job`: in order, it leaves a paused
/// job that matches the checkpoint alone; adopts the last recognised terminal
/// event of the whole *fleet* channel (not matched to this job's run) if the
/// job has a `run_id` and that read yields one; otherwise marks it
/// `Failed` if `started_at` parses and is `RUNNING_GRACE_SECS` old; otherwise
/// leaves it `running`. That can land on the same status by chance, but never
/// restores this call's `error`/`result`, never produces `Blocked`, and its
/// own save can fail. The warning is the operator's signal.
pub(super) fn save_job_or_warn(mur_home: &Path, fleet: &str, job: &Job) -> bool {
    save_job_reporting(mur_home, fleet, job, &mut std::io::stderr())
}

/// [`save_job_or_warn`] with the operator-facing line written to `out`
/// instead of stderr, so tests can check what is actually reported.
fn save_job_reporting(mur_home: &Path, fleet: &str, job: &Job, out: &mut dyn Write) -> bool {
    match save_job(mur_home, fleet, job) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(fleet, job_id = %job.id, status = ?job.status, error = %format!("{error:#}"), "{SAVE_FAILED_EVENT}");
            // Reporting must not fail the caller either: a closed stderr is
            // ignored, the tracing event above has already gone out.
            let _ = writeln!(
                out,
                "warning: fleet '{fleet}': job {} could not be saved as {:?} ({error:#}); its record may still show the old state",
                job.id, job.status
            );
            false
        }
    }
}

/// Runs `f` with a scoped subscriber that records `WARN` and above, and
/// returns what it wrote. Lets a test see the `tracing::warn!` a call emitted.
#[cfg(test)]
pub(super) fn capture_warnings<R>(f: impl FnOnce() -> R) -> (R, String) {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
        type Writer = Buf;
        fn make_writer(&'a self) -> Buf {
            self.clone()
        }
    }

    let buf = Buf::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    let r = tracing::subscriber::with_default(subscriber, f);
    let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    (r, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::fleet::jobs::{jobs_dir, list_jobs_raw};
    use mur_common::fleet::JobStatus;

    fn canceled_job(id: &str) -> Job {
        Job {
            id: id.into(),
            text: "t".into(),
            source: "cli".into(),
            status: JobStatus::Canceled,
            created_at: "2026-01-01T00:00:00Z".into(),
            started_at: Some("2026-01-01T00:00:00Z".into()),
            finished_at: None,
            run_id: Some("run-0".into()),
            result: None,
            error: None,
            spent_usd: None,
        }
    }

    /// A file where the jobs directory must go makes `create_dir_all` fail.
    fn block_jobs_dir(home: &Path) {
        let dir = jobs_dir(home, "dev");
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::fs::write(&dir, b"not a directory").unwrap();
    }

    #[test]
    fn a_successful_save_persists_and_reports_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let job = canceled_job("abcd1234-save");
        let mut out = Vec::new();
        let (saved, events) =
            capture_warnings(|| save_job_reporting(tmp.path(), "dev", &job, &mut out));
        assert!(saved);
        assert!(out.is_empty(), "{}", String::from_utf8_lossy(&out));
        assert!(events.is_empty(), "{events}");
        let on_disk = list_jobs_raw(tmp.path(), "dev").unwrap();
        assert_eq!(on_disk.len(), 1);
        assert_eq!(on_disk[0].status, JobStatus::Canceled);
    }

    #[test]
    fn a_failed_save_reports_on_stderr_and_as_a_tracing_warning() {
        let tmp = tempfile::tempdir().unwrap();
        block_jobs_dir(tmp.path());
        let job = canceled_job("abcd1234-fail");
        let mut out = Vec::new();
        let (saved, events) =
            capture_warnings(|| save_job_reporting(tmp.path(), "dev", &job, &mut out));
        assert!(!saved);

        // The operator's line: fleet, job id, the unsaved status, the cause.
        let line = String::from_utf8(out).unwrap();
        assert_eq!(line.lines().count(), 1, "{line}");
        assert!(line.starts_with("warning: fleet 'dev':"), "{line}");
        assert!(line.contains("abcd1234-fail"), "{line}");
        assert!(line.contains("Canceled"), "{line}");
        assert!(line.contains("create jobs dir"), "{line}");

        // The structured event carries the same facts.
        assert!(events.contains("WARN"), "{events}");
        assert!(events.contains(SAVE_FAILED_EVENT), "{events}");
        assert!(events.contains("job_id=abcd1234-fail"), "{events}");
        assert!(events.contains("status=Canceled"), "{events}");
        assert!(events.contains("create jobs dir"), "{events}");
    }
}
