//! Built-in `fleet_propose` tool (#2994): let an agent ask for a `fleet.yaml`
//! change it may not make.
//!
//! `~/.mur/fleets/` is read-only to agents — the file holds the roster,
//! limits, schedule and standing HITL approvals. An agent maintaining a
//! fleet used to print a shell one-liner for the user to paste. Now it writes
//! the whole proposed file into its own home; `mur fleet proposal accept`
//! shows the user a diff and applies it.
//!
//! The proposal is checked here with the same parser a run loads with, so an
//! agent learns at once that its file is broken instead of telling the user a
//! change is pending that can never be accepted.

use crate::tools::{ToolDef, ToolError, ToolExecutor, ToolOutput};
use mur_common::fleet_proposal::{
    FLEET_PROPOSAL_DIR, FLEET_PROPOSAL_MAX_BYTES, FLEET_PROPOSAL_MAX_FILES, FLEET_PROPOSE_TOOL,
    FleetProposal, check_identity, content_sha256, fleet_yaml_path, parse_fleet, proposal_files,
    read_proposal_text,
};
use mur_common::pinned_dir::PinnedDir;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const FLEET_PROPOSE: &str = FLEET_PROPOSE_TOOL;

/// How long a revision waits for another revision of the same fleet to finish
/// publishing. The lock is a file in the agent's own home, so the agent can
/// hold it indefinitely; past this the tool reports busy instead of hanging.
const PROPOSAL_LOCK_WAIT: Duration = Duration::from_secs(10);
/// Pause between attempts to take the per-fleet lock.
const PROPOSAL_LOCK_POLL: Duration = Duration::from_millis(50);

pub struct FleetProposeTool {
    pub mur_home: std::path::PathBuf,
    pub agent_home: std::path::PathBuf,
    pub agent_name: String,
}

#[async_trait::async_trait]
impl ToolExecutor for FleetProposeTool {
    fn name(&self) -> &str {
        FLEET_PROPOSE
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: FLEET_PROPOSE.into(),
            description: "Propose a change to a fleet's fleet.yaml for the user to review. Agents \
cannot write ~/.mur/fleets/, so use this instead of printing a shell or sed command for the user \
to paste. Read the current fleet.yaml first, then pass the WHOLE new file. It is checked with the \
same loader a fleet run uses; nothing changes until the user runs `mur fleet proposal accept`, so \
say that you have proposed the change, not that it is made. Membership is not changed this way: \
to add or remove a member, ask the user to run `mur fleet add` / `mur fleet remove`."
                .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "required": ["fleet", "fleet_yaml"],
                "properties": {
                    "fleet": {
                        "type": "string",
                        "description": "Fleet name, e.g. \"deep-research\""
                    },
                    "fleet_yaml": {
                        "type": "string",
                        "description": "The complete proposed fleet.yaml, not a diff or a fragment. Keep the fleet's name and channel_id unchanged."
                    },
                    "reason": {
                        "type": "string",
                        "description": "One or two sentences: what the change does and why. Shown to the reviewer above the diff."
                    }
                }
            }),
        }
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let field = |k: &str| -> Option<String> {
            input
                .get(k)
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        };
        let fleet = field("fleet")
            .map(|s| s.trim().to_string())
            .ok_or_else(|| ToolError::InvalidInput("provide `fleet` — the fleet name".into()))?;
        let fleet_yaml = field("fleet_yaml").ok_or_else(|| {
            ToolError::InvalidInput("provide `fleet_yaml` — the whole proposed file".into())
        })?;
        let path = fleet_yaml_path(&self.mur_home, &fleet).map_err(ToolError::InvalidInput)?;
        let current_raw = std::fs::read_to_string(&path).map_err(|e| {
            ToolError::InvalidInput(format!(
                "fleet '{fleet}' has no fleet.yaml at {} ({e}). A proposal changes an existing \
                 fleet; creating one is `mur fleet create`.",
                path.display()
            ))
        })?;
        if current_raw == fleet_yaml {
            return Err(ToolError::InvalidInput(
                "`fleet_yaml` is identical to the current file — nothing to propose".into(),
            ));
        }
        let current = parse_fleet(&current_raw, &fleet).map_err(|e| {
            ToolError::Execution(format!(
                "the current fleet.yaml does not load ({e}); the user has to fix it by hand"
            ))
        })?;
        let proposed = parse_fleet(&fleet_yaml, &fleet).map_err(|e| {
            ToolError::InvalidInput(format!(
                "the proposed fleet.yaml would not load, so it cannot be accepted: {e}"
            ))
        })?;
        check_identity(&current, &proposed).map_err(ToolError::InvalidInput)?;

        let proposal = FleetProposal {
            fleet: fleet.clone(),
            base_sha256: content_sha256(current_raw.as_bytes()),
            fleet_yaml,
            reason: field("reason").map(|s| s.trim().to_string()),
            reply_to: crate::task_runner::origin_channel::current(),
            proposed_at: chrono::Utc::now().to_rfc3339(),
        };
        let id = proposal.id();
        let body = encode(&proposal)?;
        // Opened once; every write, rename and unlink below goes through this
        // handle, so swapping the path for a link afterwards changes nothing.
        let dir = pin_proposal_dir(&self.agent_home.join(FLEET_PROPOSAL_DIR))?;
        // Off the async worker: `publish` may wait on the per-fleet lock, and
        // that lock is a file the agent can hold itself. A cancelled turn drops
        // this future but not the blocking task, so the drop is signalled to it.
        {
            let cancelled = Arc::new(AtomicBool::new(false));
            let _on_drop = SetOnDrop(cancelled.clone());
            let fleet = fleet.clone();
            let id = id.clone();
            let agent = self.agent_name.clone();
            #[cfg(test)]
            let probe = tests::Probe::current();
            tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                let _probe = probe.map(tests::Probe::install);
                let res = publish(
                    &dir,
                    &agent,
                    &fleet,
                    &id,
                    body.as_bytes(),
                    PROPOSAL_LOCK_WAIT,
                    &cancelled,
                );
                #[cfg(test)]
                tests::probe_finished(&res);
                res
            })
            .await
            .map_err(|e| ToolError::Execution(format!("publish proposal: {e}")))??;
        }

        Ok(format!(
            "Proposed a change to fleet '{fleet}' ({id}). This is a PROPOSAL — nothing changed. \
             The user reviews the diff with:\n    mur fleet proposal show {agent} {id}\nand \
             applies it with:\n    mur fleet proposal accept {agent} {id}\nSay that you have \
             proposed the change, not that it is made.",
            agent = self.agent_name
        )
        .into())
    }
}

/// The file text of `proposal`, refused when it is over the size the reviewer's
/// side reads: writing it would report a proposal that can never be accepted.
fn encode(proposal: &FleetProposal) -> Result<String, ToolError> {
    let body = serde_yaml_ng::to_string(proposal)
        .map_err(|e| ToolError::Execution(format!("serialise proposal: {e}")))?;
    if body.len() > FLEET_PROPOSAL_MAX_BYTES {
        return Err(ToolError::InvalidInput(format!(
            "the proposal is too large: {} bytes with its reason, the limit is \
             {FLEET_PROPOSAL_MAX_BYTES} — nothing was proposed",
            body.len()
        )));
    }
    Ok(body)
}

/// Raises its flag when dropped — how the blocking publish learns that the
/// call waiting for it has been cancelled.
struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Create `dir` if missing, then pin it: opened once without following a
/// symlink at it. The agent owns its home and can plant links there; the
/// runtime writes with more reach than the agent, so it must never be led
/// out of the proposal directory — not at the check, and not after it.
fn pin_proposal_dir(dir: &Path) -> Result<PinnedDir, ToolError> {
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::create_dir_all(dir)
            .map_err(|e| ToolError::Execution(format!("create proposal dir: {e}")))?,
        Err(e) => return Err(ToolError::Execution(format!("inspect proposal dir: {e}"))),
        Ok(_) => {}
    }
    PinnedDir::open(dir).map_err(|e| {
        ToolError::Execution(format!(
            "{} is not a real directory (a symlink, or not a directory) — proposals are only \
             written to one: {e}",
            dir.display()
        ))
    })
}

/// Publish `body` as `<id>.yaml` and retire this agent's earlier drafts for
/// `fleet` — one live proposal per fleet, so the reviewer never accepts a
/// superseded one. Retiring runs only after the revision is on disk: a failed
/// write must leave the previous proposal pending, not leave nothing. Which
/// drafts to retire is settled before the write, so a directory with too many
/// files refuses the revision instead of leaving an unread draft beside it.
///
/// The whole publish-then-retire runs under a per-fleet lock: two revisions in
/// flight at once would otherwise each publish, then retire the other's file
/// as superseded, and both report success with nothing left pending.
///
/// The lock is only waited on for `wait`: it lives in the agent's home, so a
/// holder that never lets go makes this an error, never a hang.
///
/// `cancelled` is read while waiting and again once the lock is held, before
/// anything is written: a call cancelled while waiting must not overwrite
/// whatever was proposed after it. Past that check the write and the retire
/// happen under the one lock hold.
fn publish(
    dir: &PinnedDir,
    agent: &str,
    fleet: &str,
    id: &str,
    body: &[u8],
    wait: Duration,
    cancelled: &AtomicBool,
) -> Result<(), ToolError> {
    let lock = fleet_lock(dir, fleet)?;
    lock_within(&lock, fleet, wait, cancelled)?;
    #[cfg(test)]
    tests::probe_locked();
    if cancelled.load(Ordering::SeqCst) {
        return Err(cancelled_error());
    }
    let drafts = superseded(dir, agent, fleet, id)?;
    write_no_follow(dir, &format!("{id}.yaml"), body)?;
    #[cfg(test)]
    tests::probe_written();
    // Best-effort: a failure here must not lose the new proposal. Checked again
    // because the agent may have put another proposal at that name since.
    for name in drafts {
        if is_draft_for(dir, &name, fleet) {
            let _ = dir.unlink(&name);
        }
    }
    // The lock is released when `lock` is dropped, after the retire.
    drop(lock);
    Ok(())
}

fn cancelled_error() -> ToolError {
    ToolError::Execution("the call was cancelled — nothing was proposed".into())
}

/// Take `lock` exclusively, retrying until `wait` runs out or the call is
/// `cancelled`.
fn lock_within(
    lock: &std::fs::File,
    fleet: &str,
    wait: Duration,
    cancelled: &AtomicBool,
) -> Result<(), ToolError> {
    retry_lock(fleet, wait, cancelled, &SystemClock, || {
        #[cfg(test)]
        tests::probe_try();
        match fs2::FileExt::try_lock_exclusive(lock) {
            Ok(()) => Ok(true),
            // The OS code, not the kind: on Windows a lock violation has no
            // kind of its own, so comparing kinds also matches other errors.
            Err(e) if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() => Ok(false),
            Err(e) => Err(ToolError::Execution(format!(
                "lock proposals for '{fleet}': {e}"
            ))),
        }
    })
}

/// Time as [`retry_lock`] sees it; a seam so tests can run the retry loop on
/// a clock they step by hand.
trait Clock {
    fn now(&self) -> Instant;
    fn sleep(&self, d: Duration);
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// The retry loop behind [`lock_within`]. `try_once` reports `Ok(true)` when
/// the lock is taken and `Ok(false)` when someone else holds it. The first
/// attempt always runs, even with a zero `wait` (it then runs at the
/// deadline); no later attempt starts at or after the deadline, and no sleep
/// runs past it.
fn retry_lock(
    fleet: &str,
    wait: Duration,
    cancelled: &AtomicBool,
    clock: &impl Clock,
    mut try_once: impl FnMut() -> Result<bool, ToolError>,
) -> Result<(), ToolError> {
    let deadline = clock.now() + wait;
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }
        if try_once()? {
            return Ok(());
        }
        let left = deadline.saturating_duration_since(clock.now());
        clock.sleep(PROPOSAL_LOCK_POLL.min(left));
        // Checked before the next try, so `wait` is a hard bound.
        if clock.now() >= deadline {
            return Err(ToolError::Execution(format!(
                "another revision of fleet '{fleet}' is still being written (or something holds \
                 .{fleet}.lock in the proposal directory) — nothing was proposed; try again"
            )));
        }
    }
}

/// `.<fleet>.lock` in the pinned directory, created on first use. Opened
/// through the handle and only if it is a regular file, so a link the agent
/// plants there is refused, never followed. The name has no `.yaml` suffix and
/// no id stem, so neither `superseded` nor `mur fleet proposal list` reads it.
fn fleet_lock(dir: &PinnedDir, fleet: &str) -> Result<std::fs::File, ToolError> {
    let name = format!(".{fleet}.lock");
    let err = |e: std::io::Error| ToolError::Execution(format!("open proposal lock {name}: {e}"));
    match dir.create_new(&name) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(err(e)),
    }
    dir.open_regular(&name).map_err(err)?.ok_or_else(|| {
        ToolError::Execution(format!(
            "proposal lock {name} is not a regular file — remove it and propose again"
        ))
    })
}

/// Write `name` in `dir` without following anything already at that path:
/// the bytes go to a freshly created (`O_EXCL`) temp file inside the pinned
/// directory, which is then renamed over the name — a rename replaces a
/// planted symlink itself, never the file it points at.
fn write_no_follow(dir: &PinnedDir, name: &str, body: &[u8]) -> Result<(), ToolError> {
    use std::io::Write;
    let err = |e: std::io::Error| ToolError::Execution(format!("write proposal: {e}"));
    let tmp = format!(".{}.tmp", uuid::Uuid::now_v7().simple());
    let written = dir
        .create_new(&tmp)
        .and_then(|mut f| f.write_all(body).and_then(|()| f.sync_all()))
        .and_then(|()| {
            // Injected once the temp file exists, so its cleanup is exercised.
            #[cfg(test)]
            if tests::FAIL_WRITE.with(std::cell::Cell::get) {
                return Err(std::io::Error::other("injected write failure"));
            }
            dir.rename(&tmp, name)
        });
    if let Err(e) = written {
        let _ = dir.unlink(&tmp);
        return Err(err(e));
    }
    Ok(())
}

/// Whether the file `r` is a proposal for `fleet`. False when it cannot be
/// read, does not parse, or is over the size limit.
fn proposes_for(r: impl std::io::Read, fleet: &str) -> bool {
    matches!(read_proposal_text(r), Ok(Some(body))
        if serde_yaml_ng::from_str::<FleetProposal>(&body).is_ok_and(|old| old.fleet == fleet))
}

/// Whether `name` in `dir` is, right now, a regular file proposing for `fleet`.
fn is_draft_for(dir: &PinnedDir, name: &str, fleet: &str) -> bool {
    let file = dir.open_regular(name).ok().flatten();
    file.is_some_and(|f| proposes_for(f, fleet))
}

/// File names of this agent's earlier proposals for `fleet`, which the revision
/// `keep_id` replaces. A file that cannot be read, or is over the size limit, is
/// left for the user to decline, never deleted on a guess. Only regular files
/// are read; a link or FIFO is skipped, never followed or blocked on.
///
/// Fails when the directory holds more files than are read, or would once the
/// revision is in it: an unread file may be an earlier draft for this fleet.
/// Revisions of different fleets do not share a lock, so two at once can still
/// end one file over; the next one is then refused.
fn superseded(
    dir: &PinnedDir,
    agent: &str,
    fleet: &str,
    keep_id: &str,
) -> Result<Vec<String>, ToolError> {
    let full = || {
        ToolError::Execution(format!(
            "too many proposal files are waiting (the limit is {FLEET_PROPOSAL_MAX_FILES}) — \
             nothing was proposed. Ask the user to review them with `mur fleet proposal list \
             {agent}` and discard some, or all of them with `mur fleet proposal decline {agent} \
             --all`"
        ))
    };
    let files = proposal_files(dir, Some(keep_id))
        .map_err(|e| ToolError::Execution(format!("list proposals: {e}")))?;
    if files.unread > 0 {
        return Err(full());
    }
    let others = files.ids.len();
    let drafts: Vec<String> = files
        .ids
        .into_iter()
        .map(|id| format!("{id}.yaml"))
        .filter(|name| is_draft_for(dir, name, fleet))
        .collect();
    if others - drafts.len() + 1 > FLEET_PROPOSAL_MAX_FILES {
        return Err(full());
    }
    Ok(drafts)
}

#[cfg(test)]
#[path = "fleet_propose_tests.rs"]
mod tests;
