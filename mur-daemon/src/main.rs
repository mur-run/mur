mod action_tick;
mod bonjour;
mod consumer;
#[cfg(all(test, unix))]
mod fake_agent;
mod fleet_tick;
mod inbox;
mod lock;
mod logging;
mod mobile_server;
mod monitor_tick;
mod phone;
mod reindex_requests;
mod relay_client;
mod shared_sweep;
mod signal_server;
mod skill_upgrade_tick;
mod sleep;
mod snapshot_requests;
mod store_health;
mod stt_sink;
mod tts_sink;

use anyhow::Result;
use chrono::Utc;
use lock::{AcquireError, LockState, acquire_singleton, lock_path, write_lock};
use mur_core::inject::event::{EventKind, NormalizedEvent};
use mur_core::inject::index::{format_l0, load as load_capability_index};
use mur_daemon::supervise;
use std::time::Instant;

const L0_BUDGET_CHARS: usize = 2400;

fn process_event(event: &NormalizedEvent) -> Result<()> {
    match event.kind {
        EventKind::Prompt => {
            let Some(ref session_id) = event.session_id else {
                return Ok(());
            };
            let index = load_capability_index().unwrap_or_else(|_| {
                mur_core::inject::index::CapabilityIndex {
                    entries: vec![],
                    project: None,
                }
            });
            let content = format_l0(&index, L0_BUDGET_CHARS);
            if !content.is_empty() {
                let path = inbox::inbox_path(session_id);
                inbox::write_inbox(&path, &content)?;
            }
        }
        EventKind::Stop => {
            let mur_bin = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("mur")))
                .unwrap_or_else(|| std::path::PathBuf::from("mur"));
            for subcmd in &["sync", "evolve", "emerge"] {
                if let Ok(mut child) = std::process::Command::new(&mur_bin)
                    .arg(subcmd)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                {
                    // Detached fire-and-forget: reap on a background thread so
                    // the child never lingers as a zombie (std::process::Child
                    // has no built-in reaper, unlike tokio's).
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// How long a stop signal waits for in-flight reindex workers to be killed
/// and their locks released before the daemon exits anyway.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Wait for SIGTERM (unix) or Ctrl-C, tell the reindex task to stop, give it
/// [`SHUTDOWN_GRACE`] to clean up, then exit. Only installed while the
/// reindex task runs; otherwise the default signal action stays in place.
async fn exit_on_signal(stop: tokio::sync::watch::Sender<bool>, task: tokio::task::JoinHandle<()>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "no SIGTERM handler; reindex workers rely on process-group teardown");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;

    let _ = stop.send(true);
    if tokio::time::timeout(SHUTDOWN_GRACE, task).await.is_err() {
        tracing::warn!("reindex workers did not stop within the grace period");
    }
    // Deliberately `exit`, not a return through `main`: with this handler
    // installed a stop signal no longer kills the process by itself, so
    // something has to end it. Destructors are skipped exactly as they were
    // under the default signal action, and nothing depends on them: the
    // singleton lock is an flock the OS drops with the process, and the
    // reindex task has already released its index locks above.
    std::process::exit(0);
}

/// How often the periodic ticks run.
const TICK_PERIOD: std::time::Duration = std::time::Duration::from_secs(30);

/// Call `tick` every [`TICK_PERIOD`], first one period from now, restarting the loop if it dies.
fn spawn_tick(name: &'static str, mur_home: &std::path::Path, tick: fn(&std::path::Path)) {
    let mur_home = mur_home.to_path_buf();
    supervise::spawn(name, move || {
        let mur_home = mur_home.clone();
        async move {
            let mut interval = tokio::time::interval(TICK_PERIOD);
            interval.tick().await; // skip first immediate fire
            loop {
                interval.tick().await;
                tick(&mur_home);
            }
        }
    });
}

/// git runs this same binary as `GIT_ASKPASS` for a broker push (https design §5). That
/// invocation must not start a runtime, take the singleton lock, or read config: it answers one
/// prompt from an inherited fd and exits. So the check comes before anything else, and the real
/// `main` is only entered when it does not apply.
fn main() -> Result<()> {
    // mur-git-broker is an empty crate off unix, so the askpass entry exists only there.
    #[cfg(unix)]
    if std::env::var_os(mur_git_broker::askpass::ENV_FD).is_some() {
        std::process::exit(mur_git_broker::askpass::run_from_env());
    }
    daemon_main()
}

#[tokio::main]
async fn daemon_main() -> Result<()> {
    logging::init();
    let lock_file = lock_path();

    // Exclude a second daemon with an flock, BEFORE touching anything else.
    // The heartbeat in murmurd.lock used to be the gate; it could not hold
    // the door shut (check-then-act, plus a live-but-starved daemon reads as
    // dead), which is how five murmurds ended up in Activity Monitor. The
    // guard lives until process exit — that is the point, so `_guard` and not
    // `_`, which would drop it here and release the lock immediately.
    let _guard = match acquire_singleton(&lock_file) {
        Ok(g) => g,
        Err(AcquireError::AlreadyRunning { pid }) => {
            match pid {
                Some(pid) => eprintln!("murmurd already running (pid {pid})"),
                None => eprintln!("murmurd already running"),
            }
            std::process::exit(1);
        }
        Err(e @ AcquireError::Io(_)) => {
            eprintln!("murmurd: cannot take singleton lock: {e}");
            std::process::exit(1);
        }
    };

    let started = Utc::now();
    let state = LockState {
        pid: std::process::id(),
        started_at: started,
        heartbeat_at: started,
    };
    write_lock(&lock_file, &state)?;
    tracing::info!(pid = state.pid, "murmurd started");

    // §4.2.7 — startup store health checks (best-effort)
    let mur_dir = mur_core::store::default_mur_dir();
    store_health::run(&mur_dir);
    // Fleet run state moved out of `fleets/<name>/` into `fleet-state/`.
    // The daemon runs outside every agent sandbox, so this is the pass that
    // reliably finishes a move a sandboxed `fleet_run` child could not.
    mur_core::cmd::fleet::state_migrate::migrate_all(&mur_dir);

    // E5 — start HTTP signal server (best-effort; failure is non-fatal)
    match signal_server::ensure_token() {
        Ok(token) => {
            signal_server::spawn(token);
        }
        Err(e) => tracing::error!("signal-server token error: {e:#}"),
    }

    // Memory-federation P0 — serve signed snapshot requests (best-effort loop;
    // verification + scope assembly happen here, outside every agent sandbox).
    snapshot_requests::spawn(mur_dir.clone());

    // Sandboxed codebase reindex: sealed agents drop payload-free wake-ups,
    // and stale indexes are rebuilt here, outside every sandbox. On SIGTERM /
    // Ctrl-C the task kills its workers and releases their index locks
    // before the process exits.
    let (reindex_stop, reindex_stop_rx) = tokio::sync::watch::channel(false);
    if let Some(task) = reindex_requests::spawn(mur_dir.clone(), reindex_stop_rx) {
        tokio::spawn(exit_on_signal(reindex_stop, task));
    }

    // #2116 — launch fleets a sealed agent requested but cannot sign for
    // (router != requester). Verified + re-authorized here, outside every
    // sandbox, so the run's child signs with the router's own key.
    mur_daemon::fleet_dispatch::spawn(mur_dir.clone());
    mur_daemon::jobs_dispatch::spawn(mur_dir.clone());

    // Git push broker intake (plan T12). Off unless `git_push.enabled`; no
    // agent is enrolled before sub-project 2, so every request it takes is
    // answered `rejected` and none reaches the approval queue.
    #[cfg(unix)]
    mur_daemon::git_push_broker::spawn(mur_dir.clone());

    // Durable monitor (P1) — recover stranded leases once at startup, then
    // poll due monitors every `TICK_INTERVAL` on its own OS thread (blocking
    // adapters must never occupy a tokio worker). `Handle::current()` is
    // taken here, on the tokio runtime, and handed to the plain OS thread so
    // its `drain_actions` gate calls can `Handle::block_on` back onto the
    // runtime for the async HITL channel — the mirror-image bug (calling
    // `block_on` from a tokio worker) never applies to this thread.
    monitor_tick::spawn(mur_dir.clone(), tokio::runtime::Handle::current());

    // Agent Shared Area: delete stale `<mur_home>/shared/<agent>/<run>/` dirs
    // on `shared.sweep_interval`, by the same function as `mur shared prune`.
    shared_sweep::spawn(mur_dir.clone());

    // P1 — start the mobile WebSocket endpoint (best-effort; failure is non-fatal).
    // No persistent pairing token: enrollment uses on-demand single-use windows
    // minted by `mur agent pair` / the Hub. One shared enrollment lock makes a
    // window's single-use claim atomic across the LAN and relay transports.
    {
        let enroll_lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        mobile_server::spawn(mur_dir.clone(), enroll_lock.clone());
        bonjour::advertise(mur_core::mobile::mobile_port());

        // Sweep expired (unclaimed) pairing windows off disk so a lapsed window
        // can't be revived by rolling the wall clock back.
        {
            let home = mur_dir.clone();
            supervise::spawn("pair-window-sweep", move || {
                let home = home.clone();
                async move {
                    let mut iv = tokio::time::interval(std::time::Duration::from_secs(
                        mur_core::mobile::PAIR_WINDOW_SWEEP_SECS,
                    ));
                    loop {
                        iv.tick().await;
                        mur_core::mobile::sweep_expired_pair_window(&home);
                    }
                }
            });
        }

        // P4: start relay client if configured in ~/.mur/config.yaml
        let cfg = mur_common::config::Config::load_or_default(&mur_dir.join("config.yaml"));
        if let (Some(relay_url), Some(api_key)) =
            (cfg.mobile_relay.relay_url, cfg.mobile_relay.api_key)
        {
            relay_client::spawn(mur_dir.clone(), relay_url, api_key, enroll_lock.clone());
        }
    }

    let queue_file = consumer::queue_path();
    let offset_file = consumer::offset_path();
    let mut offset = consumer::read_offset(&offset_file);

    // Heartbeat: update lock every 10 seconds
    let lock_file_hb = lock_file.clone();
    let pid = state.pid;
    let started_hb = state.started_at;
    supervise::spawn("lock-heartbeat", move || {
        let lock_file = lock_file_hb.clone();
        async move {
            let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(10));
            loop {
                interval.tick().await;
                let new_state = LockState {
                    pid,
                    started_at: started_hb,
                    heartbeat_at: Utc::now(),
                };
                let _ = write_lock(&lock_file, &new_state);
            }
        }
    });

    // One task each, so a panic in one cannot stop the others: a trash warning that could not
    // be logged used to end fleet autorun with it (#3282).
    spawn_tick("action-tick", &mur_dir, |home| {
        if let Err(e) = action_tick::scan_all_agents(home) {
            tracing::error!(error = %e, "action_tick failed");
        }
    });
    // Phase 2b: auto-run any fleets whose interval trigger is due.
    spawn_tick("fleet-tick", &mur_dir, fleet_tick::tick);
    // Daily auto-upgrade of origin-stamped (registry-installed) skills.
    spawn_tick("skill-upgrade-tick", &mur_dir, skill_upgrade_tick::tick);

    // Event loop: poll queue every second; track idle for sleep cycle.
    let mut poll = tokio::time::interval(tokio::time::Duration::from_secs(1));
    let mut last_event_at = Instant::now();
    let mut sleep_cycle_fired = false;
    loop {
        poll.tick().await;
        let (events, new_offset) = consumer::drain_new(&queue_file, offset)?;
        // `!=`, not `>`. After the capture queue rotates (#983) `drain_new`
        // restarts from zero, so the new offset is SMALLER than the one we
        // held — a `>` test reads that as "nothing happened", never persists
        // the reset, and re-processes the same records every tick forever
        // while `queue/offset` stays pinned to the pre-rotation value.
        //
        // Observed on a real machine: after the first rotation of a 976 MB
        // queue the daemon looped on the same handful of events once a second
        // and the offset file never moved. #996 fixed the seek; this is the
        // half that persists it.
        let had_events = consumer::should_persist(offset, new_offset);
        if had_events {
            consumer::write_offset(&offset_file, new_offset)?;
            offset = new_offset;
            last_event_at = Instant::now();
            sleep_cycle_fired = false;
        }
        for event in &events {
            if let Err(e) = process_event(event) {
                tracing::error!("process_event error: {e:#}");
            }
        }
        // Fire sleep cycle once per idle period when opt-in enabled.
        if !sleep_cycle_fired && sleep::is_enabled() {
            let threshold = std::time::Duration::from_secs(sleep::idle_threshold_minutes() * 60);
            if last_event_at.elapsed() >= threshold {
                sleep::run_sleep_cycle();
                sleep_cycle_fired = true;
            }
        }
    }
}
