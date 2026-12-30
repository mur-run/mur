//! Agent Shared Area retention sweep (`shared.retention`, `shared.sweep_interval`).
//!
//! One function does the deletion — `mur_core::cmd::shared::sweep`, the same
//! one `mur shared prune` calls — so the daemon and the CLI can never disagree
//! about what is stale. The filesystem walk is blocking, so each pass runs on
//! the blocking pool and never occupies an async worker.
//!
//! The config is re-read before every pass: a changed `retention` or
//! `sweep_interval` takes effect without restarting the daemon.

use std::path::PathBuf;
use std::time::Duration;

pub fn spawn(mur_home: PathBuf) {
    mur_daemon::supervise::spawn("shared-sweep", move || run(mur_home.clone()));
}

async fn run(mur_home: PathBuf) {
    loop {
        let home = mur_home.clone();
        let next = tokio::task::spawn_blocking(move || pass(&home))
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "shared sweep task failed");
                mur_core::cmd::shared::configured(&mur_home).sweep_interval()
            });
        tokio::time::sleep(next).await;
    }
}

/// One sweep at the configured retention; returns how long to wait before the
/// next, from the same config read.
fn pass(mur_home: &std::path::Path) -> Duration {
    let cfg = mur_core::cmd::shared::configured(mur_home);
    let rows = mur_core::cmd::shared::sweep(mur_home, cfg.retention(), false, None);
    use mur_core::cmd::shared::Status;
    for r in &rows {
        let error = r.error.as_deref().unwrap_or("unknown");
        match r.status {
            Status::Deleted => tracing::info!(
                agent = %r.agent, run = %r.run, idle_secs = r.idle_secs.unwrap_or_default(),
                "shared sweep: deleted stale run"
            ),
            // The daemon always sweeps with dry_run=false, so a dry-run row
            // means the sweep contract changed underneath us. Fail loudly in
            // debug builds, but never take the daemon down in release.
            Status::WouldDelete => {
                debug_assert!(false, "daemon shared sweep must never run dry");
                tracing::error!(
                    agent = %r.agent, run = %r.run,
                    "shared sweep: got a dry-run row from a live sweep; nothing deleted"
                );
            }
            Status::Failed => tracing::warn!(
                agent = %r.agent, run = %r.run, %error,
                "shared sweep: could not delete stale run"
            ),
            Status::Undetermined => tracing::info!(
                agent = %r.agent, run = %r.run, %error,
                "shared sweep: kept, not swept"
            ),
        }
    }
    cfg.sweep_interval()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn a_pass_deletes_stale_runs_and_returns_the_configured_interval() {
        let h = tempfile::tempdir().unwrap();
        let run = mur_common::paths::agent_shared_dir(h.path(), "pm").join("old");
        std::fs::create_dir_all(&run).unwrap();
        let f = run.join("a");
        std::fs::write(&f, "x").unwrap();
        // `filetime`: Windows cannot `File::open` a directory to set its mtime.
        let old = filetime::FileTime::from_system_time(
            SystemTime::now() - Duration::from_secs(30 * 86_400),
        );
        filetime::set_file_mtime(&f, old).unwrap();
        filetime::set_file_mtime(&run, old).unwrap();
        std::fs::write(
            h.path().join("config.yaml"),
            "shared:\n  retention: 1d\n  sweep_interval: 5m\n",
        )
        .unwrap();

        assert_eq!(pass(h.path()), Duration::from_secs(300));
        assert!(!run.exists());
        assert!(mur_common::paths::agent_shared_dir(h.path(), "pm").is_dir());
    }
}
