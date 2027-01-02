//! Inbox intake for the git push broker.
//!
//! For each agent home, every request file in `inbox/git-push/` is verified
//! against that agent's on-disk pubkey (the agent id comes from the verified
//! path, never the payload), then answered with a status. A request that passes
//! every check and whose (agent, repo, remote) is enrolled goes to
//! `Broker::submit_request` with the epoch and repo identity the *current*
//! enrollment records carry; anything else is refused with a code and leaves no
//! row. The records are read per request, never cached, so a revoke applies to
//! the next request without a restart. Unreadable records refuse the request
//! (`enrollment_unavailable`); they never read as "nothing enrolled" for work
//! that is already pending.
//!
//! A retry of a request the broker already holds is answered with that row's state, before any
//! of those checks: it starts nothing, and it must not hide how the request ended.

use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use mur_common::config::Config;
use mur_common::git_push::{enrollments_path, inbox_dir, private_dir, status_dir};
use mur_common::hitl::approval_token::SECRETS_DIR;
use mur_common::identity::AgentIdentity;
use mur_git_broker::approval::SystemClock;
use mur_git_broker::binding::{EnrollmentSource, FileEnrollments};
use mur_git_broker::broker::{Broker, BrokerConfig};
use mur_git_broker::credential_source::FileCredentials;
use mur_git_broker::error::BrokerError;
use mur_git_broker::import::RlimitSpawn;
use mur_git_broker::pending::State;
use mur_git_broker::policy::BrokerLimits;
use mur_git_broker::prefetch::GitFetchReader;
use mur_git_broker::push::NoAuth;
use mur_git_broker::request_file::{
    REQUEST_EXT, RequestFile, RequestFileError, pack_path, validate_id, verify_request,
};

use crate::request_inbox::RemoveOnDrop;

/// The agent is not in `git_push.agents`.
pub const CODE_NOT_ALLOWLISTED: &str = "agent_not_allowlisted";
/// Verified and allowlisted, but no remote is enrolled for it yet.
pub const CODE_NOT_ENROLLED: &str = "not_enrolled";
/// Deciding a verified request panicked. It is dropped, not retried.
pub const CODE_INTERNAL_ERROR: &str = "internal_error";
const STATE_REJECTED: &str = "rejected";
const STATUS_EXT: &str = "yaml";
const TMP_EXT: &str = "tmp";
const AGENTS_DIR: &str = "agents";
/// Broker-private state, under [`private_dir`].
pub(super) const PENDING_DB: &str = "pending.sqlite";
const WORK_DIR: &str = "work";
const PRIVATE_DIR_MODE: u32 = 0o700;
const GIT_BIN_NAME: &str = "git";
/// The pack's size is checked before it is hashed, so an oversized file is never read whole.
const CODE_PACK_REJECTED: &str = "invalid_request";
/// How often the inboxes are swept. Intake only reads small files.
pub const SWEEP_INTERVAL_SECS: u64 = 5;

/// The broker, opened on first use and then kept: opening settles half-done rows
/// (`PendingStore::recover`), which must not happen on every sweep. Only a panic opens it again
/// (see [`BrokerSlot::reset`]).
#[derive(Default)]
pub struct BrokerSlot(Mutex<Option<Arc<Broker>>>);

impl BrokerSlot {
    pub fn get(&self, mur_home: &Path) -> Result<Arc<Broker>, BrokerError> {
        let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(b) = &*g {
            return Ok(b.clone());
        }
        let b = Arc::new(open_broker(mur_home)?);
        correct_stale_statuses(mur_home, &b);
        *g = Some(b.clone());
        Ok(b)
    }

    /// Forget the broker, so the next use opens a new one. Needed after a panic: one that hit
    /// while the pending store was locked leaves that lock poisoned, and every later request
    /// would fail on it. Reopening also settles the half-done row, as after a crash.
    fn reset(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

/// Run `f`, containing a panic to it. `None` means it panicked and `slot` was reset.
pub(super) fn contained<T>(slot: &BrokerSlot, f: impl FnOnce() -> T) -> Option<T> {
    // Unwind safe because the broker is the only state that outlives `f`, and it is dropped here.
    let r = catch_unwind(AssertUnwindSafe(f)).ok();
    if r.is_none() {
        slot.reset();
    }
    r
}

fn storage(e: impl std::fmt::Display) -> BrokerError {
    BrokerError::Storage(e.to_string())
}

fn find_git() -> Result<PathBuf, BrokerError> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join(GIT_BIN_NAME))
        .find(|c| c.is_file())
        .ok_or_else(|| storage("git not found"))
}

/// A broker whose every decision re-reads `enrollments.yaml`. A remote enrolled with a
/// credential gets it from `credentials` for both the pre-approval prefetch (read-only) and the
/// post-approval push, each through its own short-lived askpass; `auth` (`NoAuth`) is only the
/// fallback for remotes enrolled without one, e.g. `file://`.
pub fn open_broker(mur_home: &Path) -> Result<Broker, BrokerError> {
    use std::os::unix::fs::DirBuilderExt;
    let private = private_dir(mur_home);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR_MODE)
        .create(&private)
        .map_err(storage)?;
    let git_bin = find_git()?;
    let reader_git = git_bin.clone();
    Broker::new(BrokerConfig {
        store_path: private.join(PENDING_DB),
        work_root: private.join(WORK_DIR),
        limits: BrokerLimits::default(),
        git_bin,
        enrollments: Box::new(FileEnrollments::new(enrollments_path(mur_home))),
        reader: Box::new(move |url: &str| {
            Box::new(GitFetchReader {
                remote_url: url.to_string(),
                git_bin: reader_git.clone(),
            })
        }),
        spawn: Box::new(RlimitSpawn),
        auth: Box::new(NoAuth),
        askpass_bin: std::env::current_exe().map_err(storage)?,
        credentials: Box::new(FileCredentials::new(mur_home.join(SECRETS_DIR))),
        clock: Arc::new(SystemClock),
    })
}

/// The daemon loop. Each pass runs on the blocking pool: it is file I/O.
pub fn spawn(mur_home: std::path::PathBuf) {
    crate::supervise::spawn("git-push-broker", move || run(mur_home.clone()));
}

async fn run(mur_home: std::path::PathBuf) {
    let period = std::time::Duration::from_secs(SWEEP_INTERVAL_SECS);
    let slot = Arc::new(BrokerSlot::default());
    loop {
        let home = mur_home.clone();
        let slot = slot.clone();
        let pass = move || {
            one_pass(
                &slot,
                || sweep_with(&home, &slot),
                || super::approvals::approval_pass(&home, &slot),
            )
        };
        if let Err(e) = tokio::task::spawn_blocking(pass).await {
            tracing::warn!(error = %e, "git push sweep panicked");
        }
        tokio::time::sleep(period).await;
    }
}

/// Intake first, so a request that just became pending is asked about in the same pass. Neither
/// half can keep the other from running.
fn one_pass(slot: &BrokerSlot, intake: impl FnOnce(), approvals: impl FnOnce()) {
    if contained(slot, intake).is_none() {
        tracing::error!("git push intake panicked");
    }
    if contained(slot, approvals).is_none() {
        tracing::error!("git push approval pass panicked");
    }
}

#[derive(serde::Serialize)]
struct Status<'a> {
    state: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    action_hash: Option<&'a str>,
}

/// One pass with a throwaway broker slot. Tests and one-shot callers use this; the daemon keeps
/// one slot for its lifetime via [`spawn`].
pub fn sweep_inboxes(mur_home: &Path) {
    sweep_with(mur_home, &BrokerSlot::default());
}

/// One pass over every agent inbox under `mur_home`. Errors are logged per
/// file; one bad file never stops the sweep. With `git_push.enabled` off it
/// touches nothing, re-read each pass so the switch needs no restart.
pub fn sweep_with(mur_home: &Path, slot: &BrokerSlot) {
    sweep_steps(mur_home, slot, &STEPS);
}

type Verify = fn(&Path, &str, &[u8; 32]) -> Result<RequestFile, RequestFileError>;
type Decide =
    fn(&Path, &Config, &BrokerSlot, &str, &RequestFile, Option<&Path>) -> Result<Held, String>;

/// A request the broker holds, and where it stands.
struct Held {
    state: State,
    action_hash: String,
}

/// The two steps of serving a request; a parameter so tests can make either one panic.
struct Steps {
    verify: Verify,
    decide: Decide,
}

const STEPS: Steps = Steps {
    verify: verify_request,
    decide,
};

fn sweep_steps(mur_home: &Path, slot: &BrokerSlot, steps: &Steps) {
    let cfg = Config::load_or_default(&mur_home.join("config.yaml"));
    if !cfg.git_push.enabled {
        return;
    }
    let Ok(agents) = std::fs::read_dir(mur_home.join(AGENTS_DIR)) else {
        return;
    };
    for agent_home in agents.flatten().map(|e| e.path()) {
        let Some(agent) = agent_home.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(files) = std::fs::read_dir(inbox_dir(&agent_home)) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = files
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == REQUEST_EXT))
            .collect();
        paths.sort();
        for path in paths {
            let served = contained(slot, || {
                intake_one(mur_home, &cfg, slot, &agent_home, agent, &path, steps)
            });
            if served.is_none() {
                tracing::error!(agent, request = %path.display(), "git push request panicked");
            }
        }
    }
}

fn intake_one(
    mur_home: &Path,
    cfg: &Config,
    slot: &BrokerSlot,
    agent_home: &Path,
    agent: &str,
    path: &Path,
    steps: &Steps,
) {
    // The pack's name comes from the file name, which the agent chose, so it must be a valid id
    // before it is joined onto a path.
    let pack = match (path.parent(), path.file_stem().and_then(|s| s.to_str())) {
        (Some(dir), Some(stem)) if validate_id(stem, "request_id").is_ok() => {
            Some(pack_path(dir, stem))
        }
        _ => None,
    };
    // Single-shot either way: gone once this is decided, also when that panics, or the same
    // request would panic every pass (#3341). The pack goes with it, refused or not; the broker
    // has copied what it needs by the time `decide` returns.
    let consumed = (RemoveOnDrop(path), pack.as_deref().map(RemoveOnDrop));
    let verified = AgentIdentity::load_pubkey(agent_home)
        .map_err(|e| e.to_string())
        .and_then(|pk| (steps.verify)(path, agent, &pk).map_err(|e| e.to_string()));
    let outcome = match verified {
        Ok(req) => {
            // Contained here as well, so the agent gets an answer: the request is verified.
            let result = contained(slot, || {
                (steps.decide)(mur_home, cfg, slot, agent, &req, pack.as_deref())
            })
            .unwrap_or_else(|| {
                tracing::error!(agent, request_id = %req.request_id, "deciding a git push request panicked");
                Err(CODE_INTERNAL_ERROR.into())
            });
            Some((result, req))
        }
        Err(e) => {
            tracing::warn!(agent, request = %path.display(), error = %e, "git push request refused");
            None
        }
    };
    drop(consumed);
    let Some((result, req)) = outcome else { return };
    let published = match &result {
        Ok(held) => {
            let (id, state) = (&req.request_id, held.state.as_str());
            tracing::info!(agent, request_id = %id, state, "git push request held");
            // Already said, perhaps with a code only the one who ended the row knew: keep it.
            if published_status(mur_home, agent, id).is_some_and(|p| p.says(held)) {
                return;
            }
            publish(mur_home, agent, id, state, None, Some(&held.action_hash))
        }
        Err(code) => {
            tracing::info!(agent, request_id = %req.request_id, code, "git push request rejected");
            publish(
                mur_home,
                agent,
                &req.request_id,
                STATE_REJECTED,
                Some(code),
                None,
            )
        }
    };
    if let Err(e) = published {
        tracing::warn!(agent, request_id = %req.request_id, error = %e, "git push status not written");
    }
}

/// `Ok` once the broker holds the request, new or from before; otherwise the code to publish.
fn decide(
    mur_home: &Path,
    cfg: &Config,
    slot: &BrokerSlot,
    agent: &str,
    req: &RequestFile,
    pack: Option<&Path>,
) -> Result<Held, String> {
    // No store means nothing was ever submitted, so there is no reason to open the broker.
    if private_dir(mur_home).join(PENDING_DB).exists() {
        let earlier = slot
            .get(mur_home)
            .and_then(|b| b.find_submitted(req))
            .map_err(|e| e.code().to_string())?;
        if let Some(row) = earlier {
            return Ok(Held {
                state: row.state,
                action_hash: row.action_hash,
            });
        }
    }
    if !cfg.git_push.agents.iter().any(|a| a == agent) {
        return Err(CODE_NOT_ALLOWLISTED.into());
    }
    // Asked per request. A missing file or no matching record never opens the broker at all.
    let records = FileEnrollments::new(enrollments_path(mur_home))
        .current()
        .map_err(|e| e.code().to_string())?;
    let enrolled = records
        .as_ref()
        .is_some_and(|e| e.binding(agent, &req.repo_id, &req.remote_id).is_some());
    if !enrolled {
        return Err(CODE_NOT_ENROLLED.into());
    }
    let pack = pack.ok_or_else(|| CODE_PACK_REJECTED.to_string())?;
    let within_cap = std::fs::metadata(pack)
        .is_ok_and(|m| m.is_file() && m.len() <= BrokerLimits::default().max_pack_bytes);
    if !within_cap || !req.verify_pack(pack) {
        return Err(CODE_PACK_REJECTED.into());
    }
    let broker = slot.get(mur_home).map_err(|e| e.code().to_string())?;
    broker
        .submit_verified(req, pack)
        .map(|action_hash| Held {
            state: State::PendingApproval,
            action_hash,
        })
        .map_err(|e| e.code().to_string())
}

#[derive(serde::Deserialize)]
struct PublishedStatus {
    state: String,
    action_hash: Option<String>,
}

impl PublishedStatus {
    /// The hash ties the file to one row: another task may have used the same request id.
    fn says(&self, held: &Held) -> bool {
        self.state == held.state.as_str() && self.action_hash.as_ref() == Some(&held.action_hash)
    }
}

fn published_status(mur_home: &Path, agent: &str, request_id: &str) -> Option<PublishedStatus> {
    let path = status_dir(mur_home, agent).join(format!("{request_id}.{STATUS_EXT}"));
    let text = std::fs::read_to_string(path).ok()?;
    serde_yaml_ng::from_str(&text).ok()
}

/// Opening the broker can end a row that a panic or a kill left half-done, and only the row says
/// so. Rewrite each status file that still calls such a request pending.
fn correct_stale_statuses(mur_home: &Path, broker: &Broker) {
    let ended = match broker.store().list_ended() {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "git push statuses not checked");
            return;
        }
    };
    for row in ended {
        let (agent, id) = (&row.key.agent_id, &row.key.request_id);
        let pending = Held {
            state: State::PendingApproval,
            action_hash: row.action_hash.clone(),
        };
        if !published_status(mur_home, agent, id).is_some_and(|p| p.says(&pending)) {
            continue;
        }
        let state = row.state.as_str();
        match publish(mur_home, agent, id, state, None, Some(&row.action_hash)) {
            Ok(()) => tracing::warn!(agent, request_id = %id, state, "git push status corrected"),
            Err(e) => {
                tracing::warn!(agent, request_id = %id, error = %e, "git push status not written")
            }
        }
    }
}

/// Atomic tmp + rename into `status/<agent>/<request_id>.yaml`.
pub(super) fn publish(
    mur_home: &Path,
    agent: &str,
    request_id: &str,
    state: &str,
    code: Option<&str>,
    action_hash: Option<&str>,
) -> anyhow::Result<()> {
    let dir = status_dir(mur_home, agent);
    std::fs::create_dir_all(&dir)?;
    let body = serde_yaml_ng::to_string(&Status {
        state,
        code,
        action_hash,
    })?;
    let tmp = dir.join(format!("{request_id}.{STATUS_EXT}.{TMP_EXT}"));
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(body.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, dir.join(format!("{request_id}.{STATUS_EXT}")))?;
    Ok(())
}

#[cfg(test)]
#[path = "intake_tests.rs"]
mod tests;
