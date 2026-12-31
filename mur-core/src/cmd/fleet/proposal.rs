//! `mur fleet proposal` — review and apply the `fleet.yaml` changes agents
//! proposed with `fleet_propose` (#2994).
//!
//! An agent's sandbox cannot write `~/.mur/fleets/`, and neither can a
//! `mur fleet proposal accept` it runs from its own bash: accepting is the
//! owner's act by construction, not by a check here.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use mur_common::fleet::Fleet;
use mur_common::fleet_proposal::{
    FLEET_HISTORY_DIR, FLEET_HISTORY_KEEP, FLEET_PROPOSAL_DIR, FLEET_PROPOSAL_MAX_BYTES,
    FLEET_PROPOSAL_MAX_FILES, FleetProposal, check_identity, content_sha256, fleet_yaml_path,
    is_legacy_proposal_id, is_proposal_id, parse_fleet, proposal_file_id, proposal_files,
    read_proposal_text, sensitive_changes,
};
use mur_common::pinned_dir::PinnedDir;

use super::store;

/// One proposal file found on disk.
pub struct Found {
    pub agent: String,
    pub id: String,
    pub proposal: FleetProposal,
}

/// A proposal file over [`FLEET_PROPOSAL_MAX_BYTES`]. It is never loaded, so
/// all that is known is where it is — enough to decline it.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Oversized {
    agent: String,
    id: String,
}

/// What one pass over the proposal directories found.
#[derive(Default)]
struct Listing {
    found: Vec<Found>,
    oversized: Vec<Oversized>,
    legacy: Vec<LegacyProposal>,
    /// Agents with more files than are read, and how many were left.
    unread: Vec<(String, usize)>,
    /// Agents whose directory could not be listed, and why.
    failed: Vec<(String, String)>,
}

/// What reading one proposal file gave.
enum ReadOutcome {
    Proposal(FleetProposal),
    TooLarge,
    /// Not a regular file, not readable, or not a proposal.
    Unusable,
}

/// Refuse an agent name that is not a plain directory name before it is
/// joined onto `agents/`.
fn check_agent(agent: &str) -> Result<()> {
    mur_common::agent_name::validate_agent_name(agent)
        .map_err(|e| anyhow::anyhow!("invalid agent name {agent:?}: {e}"))
}

/// Refuse anything but a generated id before it is joined onto a path.
fn check_id(id: &str) -> Result<()> {
    if is_legacy_proposal_id(id) {
        bail!(
            "{id:?} is a proposal from before proposal ids were lengthened; it cannot be \
             reviewed or accepted. Ask the agent to propose the change again, and discard this \
             one with `mur fleet proposal decline <agent> {id}`"
        );
    }
    if !is_proposal_id(id) {
        bail!("{id:?} is not a proposal id — see `mur fleet proposal list`");
    }
    Ok(())
}

fn proposal_dir(mur_home: &Path, agent: &str) -> PathBuf {
    mur_home
        .join(mur_common::paths::AGENTS)
        .join(agent)
        .join(FLEET_PROPOSAL_DIR)
}

/// Pin `agent`'s proposal directory: opened once without following a link
/// at it, then listed, read and unlinked only through that handle. The agent
/// owns the directory and can swap it for a symlink at any moment; the CLI
/// runs as the owner, so a path re-walked after a check could be led to a
/// file the agent may not read or delete. `None` when there is no directory
/// there; one that is there but cannot be opened is an error, never "nothing
/// pending". A link there is never followed; the OS decides which of the
/// two it is.
fn pin(mur_home: &Path, agent: &str) -> std::io::Result<Option<PinnedDir>> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    match PinnedDir::open(&proposal_dir(mur_home, agent)) {
        Ok(dir) => Ok(Some(dir)),
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => Ok(None),
        Err(e) => Err(e),
    }
}

/// [`pin`] for a command that names one agent.
fn pin_named(mur_home: &Path, agent: &str) -> Result<Option<PinnedDir>> {
    pin(mur_home, agent).with_context(|| format!("open the proposals of agent '{agent}'"))
}

/// The proposal `name` in `dir`, if it is a regular file (never a link, a
/// FIFO or a device — opening one never blocks) within the size limit that
/// parses and names a valid fleet.
fn read_one(dir: &PinnedDir, name: &str) -> ReadOutcome {
    match dir.open_regular(name) {
        Ok(Some(f)) => parse_one(f),
        _ => ReadOutcome::Unusable,
    }
}

/// [`read_one`] for a file already opened.
fn parse_one(f: impl std::io::Read) -> ReadOutcome {
    #[cfg(test)]
    tests::READS.with(|c| c.set(c.get() + 1));
    let body = match read_proposal_text(f) {
        Ok(Some(body)) => body,
        Ok(None) => return ReadOutcome::TooLarge,
        Err(_) => return ReadOutcome::Unusable,
    };
    match serde_yaml_ng::from_str::<FleetProposal>(&body) {
        Ok(p) if mur_common::fleet::valid_fleet_name(&p.fleet) => ReadOutcome::Proposal(p),
        _ => ReadOutcome::Unusable,
    }
}

/// Add the proposal files in one pinned directory to `out`, reading at most
/// [`FLEET_PROPOSAL_MAX_FILES`] of them. Only regular files count, exactly as
/// for [`cmd_decline`]: a link or FIFO is never offered for a decline that
/// would refuse it.
fn scan(dir: &PinnedDir, agent: &str, out: &mut Listing) {
    let files = match proposal_files(dir, None) {
        Ok(files) => files,
        Err(e) => return out.failed.push((agent.to_string(), e.to_string())),
    };
    if files.unread > 0 {
        out.unread.push((agent.to_string(), files.unread));
    }
    for id in files.ids {
        // Opened once: what was checked is what is read.
        let Ok(Some(f)) = dir.open_regular(&format!("{id}.yaml")) else {
            continue;
        };
        let read = parse_one(f);
        let agent = agent.to_string();
        if is_legacy_proposal_id(&id) {
            let too_large = matches!(read, ReadOutcome::TooLarge);
            let p = match read {
                ReadOutcome::Proposal(p) => Some(p),
                _ => None,
            };
            out.legacy.push(LegacyProposal {
                agent,
                id,
                fleet: p.as_ref().map(|p| p.fleet.clone()),
                reason: p.and_then(|p| p.reason),
                too_large,
            });
            continue;
        }
        match read {
            ReadOutcome::Proposal(proposal) => out.found.push(Found {
                agent,
                id,
                proposal,
            }),
            ReadOutcome::TooLarge => out.oversized.push(Oversized { agent, id }),
            ReadOutcome::Unusable => {}
        }
    }
}

/// A proposal file from before ids were lengthened (#3025). It cannot be
/// reviewed — accept re-derives a longer id — so it is listed apart, to
/// re-propose or decline, never dropped silently.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LegacyProposal {
    pub agent: String,
    pub id: String,
    /// What the file says it proposes, when it still parses and is within the
    /// size limit — enough for the user to tell which change to ask the agent for again.
    pub fleet: Option<String>,
    pub reason: Option<String>,
    /// Over the size limit, so it was not read.
    pub too_large: bool,
}

fn agent_names(mur_home: &Path, agent: Option<&str>) -> Vec<String> {
    match agent {
        Some(a) => vec![a.to_string()],
        None => std::fs::read_dir(mur_home.join(mur_common::paths::AGENTS))
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|a| check_agent(a).is_ok())
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Proposals left by `agent`, or by every agent when `None`, oldest first.
/// A file that does not parse, is not a regular file, is not named by a
/// generated id, or names an invalid fleet is skipped: it cannot be reviewed
/// safely, and `decline` removes it by id. One over the size limit is set
/// apart, to be reported rather than dropped silently, and so is the number of
/// files past the per-agent limit.
fn list(mur_home: &Path, agent: Option<&str>) -> Listing {
    let mut out = Listing::default();
    for a in agent_names(mur_home, agent) {
        match pin(mur_home, &a) {
            Ok(Some(dir)) => scan(&dir, &a, &mut out),
            Ok(None) => {}
            Err(e) => out.failed.push((a, e.to_string())),
        }
    }
    out.found
        .sort_by(|a, b| a.proposal.proposed_at.cmp(&b.proposal.proposed_at));
    out.oversized.sort();
    out.legacy.sort();
    out.unread.sort();
    out.failed.sort();
    out
}

/// One proposal, plus the pinned directory it was read from — accept later
/// removes it through the same handle, not by walking the path again.
fn get(mur_home: &Path, agent: &str, id: &str) -> Result<(Found, PinnedDir)> {
    check_agent(agent)?;
    check_id(id)?;
    let missing = || {
        anyhow::anyhow!(
            "no fleet proposal {id:?} from agent '{agent}' — see `mur fleet proposal list`"
        )
    };
    let dir = pin_named(mur_home, agent)?.ok_or_else(missing)?;
    let proposal = match read_one(&dir, &format!("{id}.yaml")) {
        ReadOutcome::Proposal(p) => p,
        ReadOutcome::TooLarge => bail!(
            "proposal {id} from agent '{agent}' is larger than {FLEET_PROPOSAL_MAX_BYTES} bytes, \
             so it cannot be reviewed or accepted; discard it with \
             `mur fleet proposal decline {agent} {id}`"
        ),
        ReadOutcome::Unusable => return Err(missing()),
    };
    let found = Found {
        agent: agent.to_string(),
        id: id.to_string(),
        proposal,
    };
    Ok((found, dir))
}

/// Everything a reviewer is told about one proposal, and what accept checks.
pub struct Review {
    current_raw: String,
    proposed: std::result::Result<Fleet, String>,
    /// `Some(reason)` when the proposal can never be accepted as it stands.
    blocker: Option<String>,
    sensitive: Vec<&'static str>,
}

/// Judge `found` against the fleet on disk now. The file is read once: the
/// bytes hashed, parsed, diffed and later kept as the backup are the same.
pub fn review(mur_home: &Path, found: &Found) -> Result<Review> {
    let p = &found.proposal;
    let path = fleet_yaml_path(mur_home, &p.fleet).map_err(anyhow::Error::msg)?;
    let current_raw =
        std::fs::read_to_string(&path).with_context(|| format!("read fleet '{}'", p.fleet))?;
    let current = parse_fleet(&current_raw, &p.fleet).map_err(anyhow::Error::msg)?;
    let proposed = parse_fleet(&p.fleet_yaml, &p.fleet);
    let mut sensitive = Vec::new();
    let blocker = if p.id() != found.id {
        // The id is a hash of the content: a mismatch means the file was
        // edited after the agent wrote it.
        Some("the proposal file was changed after it was written".to_string())
    } else if content_sha256(current_raw.as_bytes()) != p.base_sha256 {
        Some(format!(
            "fleet.yaml changed since this was proposed — ask '{}' for a fresh proposal",
            found.agent
        ))
    } else {
        match &proposed {
            Err(e) => Some(format!("the proposed file does not load: {e}")),
            Ok(new) => {
                sensitive = sensitive_changes(&current, new);
                check_identity(&current, new).err()
            }
        }
    };
    Ok(Review {
        current_raw,
        proposed,
        blocker,
        sensitive,
    })
}

/// One old-id proposal as `cmd_list` prints it. The reason is the agent's
/// text, so it is made terminal-safe; the rest is validated on read.
fn legacy_entry(l: &LegacyProposal) -> String {
    let what = match &l.fleet {
        Some(fleet) => format!("fleet '{fleet}'"),
        None if l.too_large => {
            format!("(not read: larger than {FLEET_PROPOSAL_MAX_BYTES} bytes)")
        }
        None => "(unreadable)".to_string(),
    };
    let mut out = format!("    {}  {}  {what}\n", l.id, l.agent);
    if let Some(r) = &l.reason {
        out.push_str(&format!("      {}\n", terminal_safe(r)));
    }
    out.push_str(&format!(
        "      mur fleet proposal decline {} {}\n",
        l.agent, l.id
    ));
    out
}

/// The oversized files as `cmd_list` prints them; empty when there are none.
fn oversized_section(oversized: &[Oversized]) -> String {
    if oversized.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "{} proposal(s) larger than {FLEET_PROPOSAL_MAX_BYTES} bytes were not read and cannot be \
         reviewed; discard each one:\n",
        oversized.len()
    );
    for o in oversized {
        out.push_str(&format!(
            "    mur fleet proposal decline {} {}\n",
            o.agent, o.id
        ));
    }
    out
}

/// The agents whose files were not all read, as `cmd_list` prints them; empty
/// when there are none.
fn unread_section(unread: &[(String, usize)], failed: &[(String, String)]) -> String {
    let mut out = String::new();
    for (agent, e) in failed {
        out.push_str(&format!(
            "the proposals of agent '{agent}' could not be listed: {e}\n"
        ));
    }
    for (agent, n) in unread {
        out.push_str(&format!(
            "agent '{agent}' has {n} more proposal file(s) that were not read (at most \
             {FLEET_PROPOSAL_MAX_FILES} are); discard all of its proposals with:\n    \
             mur fleet proposal decline {agent} --all\n"
        ));
    }
    out
}

pub fn cmd_list(mur_home: &Path, agent: Option<&str>) -> Result<()> {
    write_list(mur_home, agent, &mut std::io::stdout())
}

/// What [`cmd_list`] prints, written to `out`.
fn write_list(mur_home: &Path, agent: Option<&str>, out: &mut dyn Write) -> Result<()> {
    if let Some(a) = agent {
        check_agent(a)?;
    }
    write_listing(list(mur_home, agent), out)
}

fn write_listing(listing: Listing, out: &mut dyn Write) -> Result<()> {
    let Listing {
        found,
        oversized,
        legacy,
        unread,
        failed,
    } = listing;
    if !unread.is_empty() || !failed.is_empty() {
        write!(out, "{}", unread_section(&unread, &failed))?;
        if found.is_empty() && legacy.is_empty() && oversized.is_empty() {
            return Ok(());
        }
        writeln!(out)?;
    }
    if found.is_empty() && legacy.is_empty() && oversized.is_empty() {
        writeln!(out, "no pending fleet proposals")?;
        return Ok(());
    }
    if !oversized.is_empty() {
        write!(out, "{}", oversized_section(&oversized))?;
        if found.is_empty() && legacy.is_empty() {
            return Ok(());
        }
        writeln!(out)?;
    }
    if !legacy.is_empty() {
        writeln!(
            out,
            "{} proposal(s) from before proposal ids were lengthened cannot be reviewed; ask \
             the agent to propose again, then discard each one:",
            legacy.len()
        )?;
        for l in &legacy {
            write!(out, "{}", legacy_entry(l))?;
        }
        if found.is_empty() {
            return Ok(());
        }
        writeln!(out)?;
    }
    for f in &found {
        let p = &f.proposal;
        writeln!(
            out,
            "{}  {}  fleet '{}'  {}",
            f.id,
            f.agent,
            p.fleet,
            terminal_safe(&p.proposed_at)
        )?;
        if let Some(r) = &p.reason {
            writeln!(out, "      {}", terminal_safe(r))?;
        }
    }
    writeln!(
        out,
        "\nreview one with: mur fleet proposal show <agent> <id>"
    )?;
    Ok(())
}

pub fn cmd_show(mur_home: &Path, agent: &str, id: &str) -> Result<()> {
    let (found, _dir) = get(mur_home, agent, id)?;
    let r = review(mur_home, &found)?;
    write_review(&found, &r, &mut std::io::stdout())?;
    Ok(())
}

/// Escape what a terminal would act on instead of print, or what would not
/// show at all: control characters (ESC sequences, `\r` that rewrites a line,
/// backspace), every format character — Unicode category `Cf`: bidi and
/// zero-width marks, soft hyphen, the U+E0000 tag block used to smuggle
/// hidden ASCII — line/paragraph separators, and everything Unicode marks
/// `Default_Ignorable_Code_Point`: variation selectors, Hangul fillers, the
/// combining grapheme joiner. Whole properties, not a hand-kept list, so a
/// newly found invisible mark is covered without a code change. Newlines and tabs stay, so
/// the diff keeps its shape. Everything a proposal carries — reason,
/// timestamp, the proposed file itself — is the agent's text, shown to the
/// human who decides on it.
pub(crate) fn terminal_safe(s: &str) -> String {
    static HIDDEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[[\p{Cc}\p{Cf}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}]&&[^\n\t]]")
            .expect("static pattern")
    });
    HIDDEN
        .replace_all(s, |c: &regex::Captures| {
            c[0].chars()
                .flat_map(char::escape_unicode)
                .collect::<String>()
        })
        .into_owned()
}

/// The review text: who, why, what is blocked or sensitive, lint warnings,
/// then the unified diff. Split out so tests read exactly what is printed.
/// All of it passes through [`terminal_safe`] on the way out.
pub fn write_review(found: &Found, r: &Review, out: &mut dyn Write) -> std::io::Result<()> {
    let mut buf = Vec::new();
    render_review(found, r, &mut buf)?;
    out.write_all(terminal_safe(&String::from_utf8_lossy(&buf)).as_bytes())
}

fn render_review(found: &Found, r: &Review, out: &mut dyn Write) -> std::io::Result<()> {
    let p = &found.proposal;
    writeln!(
        out,
        "proposal {} from '{}' for fleet '{}'",
        found.id, found.agent, p.fleet
    )?;
    writeln!(out, "proposed at {}", p.proposed_at)?;
    if let Some(reason) = &p.reason {
        writeln!(out, "reason: {reason}")?;
    }
    if let Some(b) = &r.blocker {
        writeln!(out, "\nCANNOT BE ACCEPTED: {b}")?;
    }
    if !r.sensitive.is_empty() {
        writeln!(
            out,
            "\nchanges {} — who acts, what runs without asking, or what it may spend. \
             Accepting needs --allow-sensitive.",
            r.sensitive.join(", ")
        )?;
    }
    if let Ok(new) = &r.proposed {
        if let Some(warning) = super::done_policy::schedule_warning(new) {
            writeln!(out, "\n{warning}")?;
        }
        let mut lint = Vec::new();
        super::step_refs_warn::write_undeclared_step_refs(new, &mut lint);
        if !lint.is_empty() {
            writeln!(out)?;
            out.write_all(&lint)?;
        }
    }
    writeln!(out)?;
    let diff = similar::TextDiff::from_lines(&r.current_raw, &p.fleet_yaml);
    write!(
        out,
        "{}",
        diff.unified_diff()
            .context_radius(3)
            .header("fleet.yaml (current)", "fleet.yaml (proposed)")
    )?;
    Ok(())
}

pub fn cmd_accept(mur_home: &Path, agent: &str, id: &str, allow_sensitive: bool) -> Result<()> {
    let (found, dir) = get(mur_home, agent, id)?;
    let fleet = &found.proposal.fleet;
    // Everything from the hash check to the swap happens under the fleet's
    // write lock — the one every `mur fleet` edit takes — so the file judged
    // is the file backed up and replaced.
    let _lock = hold_accept_lock(mur_home, fleet)?;
    let r = review(mur_home, &found)?;
    if let Some(b) = r.blocker {
        bail!("not accepted: {}", terminal_safe(&b));
    }
    if !r.sensitive.is_empty() && !allow_sensitive {
        bail!(
            "not accepted: this proposal changes {} — review it with `mur fleet proposal show \
             {agent} {id}` and rerun accept with --allow-sensitive",
            r.sensitive.join(", ")
        );
    }
    // A paused run resumes by reloading fleet.yaml, so swapping it now would
    // change a run midway. A live run loaded it at start and is unaffected.
    if let Some(pause) = super::control::pause_request(mur_home, fleet) {
        bail!(
            "not accepted: fleet '{fleet}' has a paused run ({}) that would resume on the new \
             definition — finish it (`mur fleet resume {fleet}`) or discard it \
             (`mur fleet stop {fleet}`) first",
            pause.run_id
        );
    }
    let kept = apply(mur_home, fleet, &r.current_raw, &found.proposal.fleet_yaml)?;
    println!(
        "accepted — fleet '{fleet}' updated; previous version kept at {}",
        kept.display()
    );
    let new = r.proposed.as_ref().ok();
    if let Some(warning) = new.and_then(super::done_policy::schedule_warning) {
        println!("{}", terminal_safe(&warning));
    }
    // The fleet is already replaced: failing to tidy up must not read as a
    // failed accept, or the user would retry something that happened.
    // Through the handle the proposal was read from: the agent may have
    // swapped the directory path since.
    if let Err(e) = remove_accepted(&dir, &format!("{id}.yaml")) {
        eprintln!(
            "warning: could not remove the accepted proposal {id} ({e}); decline it with \
             `mur fleet proposal decline {agent} {id}`"
        );
    }
    if super::loop_run::run_lock::is_held(mur_home, fleet) {
        println!(
            "a run of '{fleet}' is live and keeps the definition it started with; the next run uses this one"
        );
    }
    Ok(())
}

/// Take the fleet's write lock, or fail at once when another writer holds
/// it — the accept is then rerun and judged on whatever that writer left.
/// Only contention reads as "busy"; any other failure says what and where,
/// so a permanent error is not retried.
pub(super) fn hold_accept_lock(mur_home: &Path, fleet: &str) -> Result<store::FleetLock> {
    store::lock_fleet(mur_home, fleet, store::LockWait::Try).map_err(|e| {
        if e.is::<store::LockBusy>() {
            anyhow::anyhow!(
                "another command is changing fleet '{fleet}' right now — rerun \
                 `mur fleet proposal accept` once it finishes"
            )
        } else {
            e.context(format!("not accepted: cannot lock fleet '{fleet}'"))
        }
    })
}

/// Keep `current_raw` under `history/`, then replace `fleet.yaml` with
/// `new_raw` by temp-file + rename. Both files are created fresh (`O_EXCL`),
/// so nothing already at those names — a leftover, a link — is written
/// through.
///
/// Order matters: every slow step (temp write, backup write, both syncs) is
/// done first, and only then is the live file read again and compared with
/// `current_raw`, immediately before the rename. If it changed — a writer
/// that does not take the fleet lock, such as a hand edit or the GUI —
/// nothing is replaced and the fresh backup is removed. Old history is only
/// pruned after the rename succeeded.
///
/// The compare and the rename are two syscalls, not one: a writer outside the
/// fleet lock that lands between them is still overwritten (its version is
/// then lost, though `current_raw` is kept). Only the lock rules that out.
/// Returns where the old version went.
fn apply(mur_home: &Path, fleet: &str, current_raw: &str, new_raw: &str) -> Result<PathBuf> {
    let path = fleet_yaml_path(mur_home, fleet).map_err(anyhow::Error::msg)?;
    let dir = store::fleet_dir(mur_home, fleet);
    let history = dir.join(FLEET_HISTORY_DIR);
    std::fs::create_dir_all(&history).with_context(|| format!("create {}", history.display()))?;

    let mut tmp = tempfile::Builder::new()
        .prefix(".fleet.")
        .suffix(".yaml.tmp")
        .tempfile_in(&dir)
        .with_context(|| format!("create a temp file in {}", dir.display()))?;
    tmp.write_all(new_raw.as_bytes())
        .and_then(|()| tmp.as_file().sync_all())
        .context("write the new fleet.yaml")?;
    let kept = keep_version(&history, current_raw)?;

    before_swap_hook(&path);
    let unchanged = std::fs::read(&path)
        .map(|live| content_sha256(&live) == content_sha256(current_raw.as_bytes()))
        .with_context(|| format!("re-read {}", path.display()));
    if !matches!(unchanged, Ok(true)) {
        // Nothing replaced, so the backup is not a replaced version.
        let _ = std::fs::remove_file(&kept);
        unchanged?;
        bail!(
            "not accepted: {} changed while this accept was running; nothing was replaced — \
             review the proposal again",
            path.display()
        );
    }
    tmp.persist(&path)
        .map_err(|e| e.error)
        .with_context(|| format!("rename to {}", path.display()))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&kept);
        })?;
    prune_history(&history, &kept);
    Ok(kept)
}

/// Remove the accepted proposal file. Tests inject a failure here instead
/// of relying on permission bits, which root ignores.
fn remove_accepted(dir: &PinnedDir, name: &str) -> std::io::Result<()> {
    #[cfg(test)]
    if tests::FAIL_CLEANUP.with(std::cell::Cell::get) {
        return Err(std::io::Error::other("injected cleanup failure"));
    }
    dir.unlink(name)
}

/// Test seam: runs after the backup is synced and before the final re-read,
/// so a test can stage an edit that lands mid-accept. A no-op outside tests.
#[cfg(not(test))]
fn before_swap_hook(_path: &Path) {}

#[cfg(test)]
fn before_swap_hook(path: &Path) {
    if let Some(f) = tests::BEFORE_SWAP.with(|h| h.borrow_mut().take()) {
        f(path);
    }
}

/// Write `raw` to a new, uniquely named file in `history`. The name is the
/// time (so names sort oldest first) plus a counter when two land in the
/// same millisecond; an existing version is never overwritten.
fn keep_version(history: &Path, raw: &str) -> Result<PathBuf> {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
    for n in 0..FLEET_HISTORY_KEEP {
        let name = match n {
            0 => format!("fleet.{stamp}.yaml"),
            n => format!("fleet.{stamp}-{n}.yaml"),
        };
        let kept = history.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&kept)
        {
            Ok(mut f) => {
                f.write_all(raw.as_bytes())
                    .and_then(|()| f.sync_all())
                    .with_context(|| format!("write {}", kept.display()))?;
                return Ok(kept);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("create {}", kept.display())),
        }
    }
    bail!("could not pick a free name in {}", history.display())
}

/// Drop the oldest kept versions beyond [`FLEET_HISTORY_KEEP`]. Names sort by
/// time, but `newest` — the backup this accept just made — is never a
/// candidate: a clock that stepped back would otherwise sort it first and
/// prune the one version that was just replaced. Best-effort: a version that
/// cannot be removed only costs disk.
fn prune_history(history: &Path, newest: &Path) {
    let Ok(rd) = std::fs::read_dir(history) else {
        return;
    };
    let mut kept: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("fleet.") && n.ends_with(".yaml"))
        })
        .filter(|p| p != newest)
        .collect();
    kept.sort();
    // `newest` counts towards the bound; it is just never the one removed.
    let excess = (kept.len() + 1).saturating_sub(FLEET_HISTORY_KEEP);
    for p in kept.into_iter().take(excess) {
        let _ = std::fs::remove_file(p);
    }
}

pub fn cmd_decline(mur_home: &Path, agent: &str, id: &str) -> Result<()> {
    check_agent(agent)?;
    // An old-format id names a file that can only be discarded, so decline —
    // unlike show and accept — takes it.
    if !is_legacy_proposal_id(id) {
        check_id(id)?;
    }
    let name = format!("{id}.yaml");
    let missing = || anyhow::anyhow!("no fleet proposal {id:?} from agent '{agent}'");
    // Checked and removed through one pinned handle: only a regular file
    // counts as a proposal, and `unlinkat` removes a name, never what a link
    // swapped in since points at.
    let dir = pin_named(mur_home, agent)?.ok_or_else(missing)?;
    if !matches!(dir.open_regular(&name), Ok(Some(_))) {
        return Err(missing());
    }
    dir.unlink(&name)
        .with_context(|| format!("remove proposal {id}"))?;
    println!("declined {id}; fleet.yaml untouched");
    Ok(())
}

/// Discard every proposal file `agent` left, whatever its format or size. The
/// names are all collected first: only ids are kept, and removing entries while
/// listing a directory may skip some.
pub fn cmd_decline_all(mur_home: &Path, agent: &str) -> Result<()> {
    check_agent(agent)?;
    let dir = pin_named(mur_home, agent)?
        .ok_or_else(|| anyhow::anyhow!("no fleet proposals from agent '{agent}'"))?;
    let mut names = Vec::new();
    dir.for_each_entry(|n, regular| {
        // Only a regular file is a proposal, as for `cmd_decline`.
        if regular && proposal_file_id(n).is_some() {
            names.push(n.to_owned());
        }
    })
    .with_context(|| format!("list the proposals of agent '{agent}'"))?;
    let (mut removed, mut failed) = (0usize, Vec::new());
    for name in &names {
        match dir.unlink(name) {
            Ok(()) => removed += 1,
            // Already gone, e.g. retired by a revision in the meantime.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => failed.push(format!("{name}: {e}")),
        }
    }
    if let Some(first) = failed.first() {
        bail!(
            "declined {removed} proposal(s) from agent '{agent}', but {} could not be removed \
             (first: {first})",
            failed.len()
        );
    }
    println!("declined {removed} proposal(s) from agent '{agent}'; no fleet.yaml touched");
    Ok(())
}

#[cfg(test)]
#[path = "proposal_tests.rs"]
mod tests;
