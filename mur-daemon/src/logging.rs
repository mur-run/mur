//! Daemon logging that survives an unwritable log file.
//!
//! Code that runs for the life of the daemon must log through `tracing`, not `eprintln!`:
//! `eprintln!` panics when stderr cannot be written (a full disk), which ends the task it runs
//! in while the process stays up (#3282).

/// Default log filter when `RUST_LOG` is unset: warnings from everything, plus the daemon's own
/// `info` lines. The daemon logs under two targets: `murmurd` for the bin (`fleet_tick:
/// auto-running loop`) and `mur_daemon` for the library (`fleet dispatched by daemon`).
const DEFAULT_LOG_FILTER: &str = "warn,murmurd=info,mur_daemon=info,lance=warn,lancedb=warn";

/// Route `tracing` output to stderr, which the launcher points at `murmurd.log`. Without a
/// subscriber every `tracing::*` call in the daemon is a silent no-op, so a failed `fleet_tick`
/// left no trace. `try_init` so a second install is a no-op rather than a panic.
pub fn init() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(DEFAULT_LOG_FILTER));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false) // the sink is a file, not a terminal
        // On by default, this reports a failed log write with `eprintln!` to the same broken
        // stderr, which panics the task that was logging.
        .log_internal_errors(false)
        .try_init();
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio, exit};

    #[test]
    fn default_filter_keeps_info_from_both_daemon_crates_only() {
        use tracing::Level;
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(super::DEFAULT_LOG_FILTER)
            .with_writer(std::io::sink)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            assert!(tracing::enabled!(target: "murmurd::fleet_tick", Level::INFO));
            assert!(tracing::enabled!(target: "mur_daemon::fleet_dispatch", Level::INFO));
            assert!(!tracing::enabled!(target: "lancedb::table", Level::INFO));
        });
    }

    const CHILD_ENV: &str = "MUR_TEST_LOG_WRITE_FAILURE_CHILD";
    const EXIT_TASK_DIED: i32 = 3;
    const EXIT_STDERR_WRITABLE: i32 = 4;

    /// #3282: a full disk made a log write fail, and the failure report panicked the tokio task
    /// that was logging. Stderr here is a pipe with no reader, so every write to it fails. The
    /// check runs in a child process because it needs its own stderr and global subscriber.
    #[test]
    fn a_failed_log_write_does_not_kill_the_logging_task() {
        if std::env::var_os(CHILD_ENV).is_some() {
            child();
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "logging::tests::a_failed_log_write_does_not_kill_the_logging_task",
                // Captured output would never reach the broken stderr.
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env_remove("RUST_LOG")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Break stderr first, then release the child by closing its stdin.
        drop(child.stderr.take());
        drop(child.stdin.take());
        let status = child.wait().unwrap();
        assert_eq!(
            status.code(),
            Some(0),
            "{EXIT_TASK_DIED} = logging task died, {EXIT_STDERR_WRITABLE} = stderr was writable"
        );
    }

    fn child() -> ! {
        std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
        if writeln!(std::io::stderr(), "probe").is_ok() {
            exit(EXIT_STDERR_WRITABLE);
        }
        super::init();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let task = rt.spawn(async {
            for _ in 0..3 {
                tracing::warn!("log line that cannot be written");
                tokio::task::yield_now().await;
            }
        });
        exit(match rt.block_on(task) {
            Ok(()) => 0,
            Err(_) => EXIT_TASK_DIED,
        });
    }
}
