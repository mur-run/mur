//! Running one local `!command`: spawn it as its own process group, stream
//! both pipes, and stop it on request.
//!
//! The process half of `!cmd`. Its sibling `shell/mod.rs` owns the UI-facing
//! lifecycle (which command is current, where its output goes); nothing here
//! knows about cards or turns.

use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, oneshot};

use super::super::stream::StreamMsg;
use super::owned::{self, OwnedPid};
use super::spool::Spool;

/// Cap on the `!command` block forwarded to the agent. Value unchanged from
/// the buffered implementation; what changed is which end survives (§1.4).
pub const SHELL_MAX_BYTES: usize = 8 * 1024;
/// Cap on what one `!command` card keeps in the transcript. Far larger than
/// the agent's block — a human scrolls, a model pays per token — but not
/// unbounded: `!yes` would otherwise grow the TUI without end (D6).
pub const SHELL_CARD_MAX_BYTES: usize = 256 * 1024;
/// SIGTERM -> this -> SIGKILL, on the whole group (D5).
pub const KILL_GRACE: Duration = Duration::from_secs(2);

/// Whether [`signal_group`] with `SIGTERM_NUM` leaves the target a grace to
/// exit on its own. On Unix it is a real SIGTERM; on Windows it is already
/// `taskkill /F`, so there is nothing to wait for — and `pid_alive` cannot
/// tell us otherwise there, since it always answers `true`.
pub const TERM_IS_GRACEFUL: bool = cfg!(unix);
/// After the child exits, how long to keep draining its pipes. A grandchild
/// can hold them open past the shell's own exit, so this must be bounded or
/// a `!cmd` that spawned a daemon would never finish.
const DRAIN_GRACE: Duration = Duration::from_millis(250);
/// Pump turns past [`DRAIN_GRACE`]; a count, so starvation cannot eat it.
const DRAIN_SETTLE_YIELDS: u32 = 32;
/// What the card says when that bound is what ended the drain. Silence here
/// would be a truncation the user cannot see (D9).
pub const DRAIN_INCOMPLETE_NOTE: &str =
    "[output may be incomplete — a background process still holds this command's pipes]";
const READ_BUF: usize = 8 * 1024;

/// Marker charged against the budget, not added on top of it (D6).
const TRUNCATED: &str = "[output truncated]\n";

/// Keep the last bytes of `text` that fit in `max`, on a char boundary,
/// prefixed with a marker when anything was dropped. The result is **always**
/// `<= max`: the marker comes out of the budget.
///
/// The tail, not the head: the exit marker and a test run's verdict are the
/// last lines written, and the old head-keeping cap dropped exactly those —
/// a failing command over the cap reached the agent looking clean (§1.4).
pub fn cap_tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    // Nudging `cut` forward to a char boundary only ever shrinks the result,
    // so both branches stay within the cap.
    if max <= TRUNCATED.len() {
        // No room to say anything about the truncation; keep what fits.
        let mut cut = text.len() - max;
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        return text[cut..].to_string();
    }
    let room = max - TRUNCATED.len();
    let mut cut = text.len() - room;
    while !text.is_char_boundary(cut) {
        cut += 1;
    }
    format!("{TRUNCATED}{}", &text[cut..])
}

/// How a `!command` ended (D10). One enum rather than `(Option<i32>, bool)`,
/// which could not tell a signal from a spawn failure from a missing code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellEnd {
    /// Ran to completion with this status code.
    Exited(i32),
    /// A signal ended it. `Some` where the platform reports the number.
    Signaled(Option<i32>),
    /// The user stopped it — Ctrl-C, quit, `/clear`, or a channel switch.
    Cancelled,
    /// The shell could not be started at all.
    SpawnFailed(String),
}

impl ShellEnd {
    /// The line stamped on the card, if this ending deserves one. A clean
    /// exit does not: `$ ls` followed by output reads better than `[exit 0]`.
    pub fn card_tail(&self) -> Option<String> {
        match self {
            ShellEnd::Exited(0) => None,
            ShellEnd::Exited(code) => Some(format!("[exit {code}]")),
            ShellEnd::Signaled(Some(n)) => Some(format!("[killed by signal {n}]")),
            ShellEnd::Signaled(None) => Some("[killed by a signal]".to_string()),
            ShellEnd::Cancelled => Some("[cancelled]".to_string()),
            ShellEnd::SpawnFailed(e) => Some(format!("[failed to run: {e}]")),
        }
    }

    /// D4: everything reaches the agent except a run the user called off.
    /// A spawn failure does reach it — "command not found" is exactly the
    /// kind of thing the agent should hear about.
    pub fn reaches_agent(&self) -> bool {
        !matches!(self, ShellEnd::Cancelled)
    }
}

#[cfg(unix)]
pub const SIGTERM_NUM: i32 = libc::SIGTERM;
#[cfg(unix)]
pub const SIGKILL_NUM: i32 = libc::SIGKILL;
#[cfg(not(unix))]
pub const SIGTERM_NUM: i32 = 0;
#[cfg(not(unix))]
pub const SIGKILL_NUM: i32 = 0;

/// Signal a whole process group.
///
/// Deliberately a local copy rather than `mur-agent-runtime`'s: the shared
/// part is three libc calls, the surrounding shapes differ (a job table and
/// a watch channel there, one child and a oneshot here), and making that
/// crate's private helper public would couple this TUI to the agent's
/// tool-execution internals. The group exists at all for the reason recorded
/// as D9 in the 2026-09-12 bash-yield spec: killing the shell alone leaves
/// `cargo`'s `rustc` children running.
///
/// Returns whether the signal was delivered or the group was already gone;
/// `false` means a live group may remain and the caller may retry. A claim
/// murmur no longer holds (see [`super::owned`]: never spawned by us, already
/// reaped, or the number since recycled into another job) counts as gone and
/// is never signalled (#2851, #2872). The ownership table stays locked until
/// the signal is out, so a release cannot interleave.
#[cfg(unix)]
pub fn signal_group(owned: OwnedPid, sig: i32) -> bool {
    // `killpg(0, …)` does NOT mean "no process" — POSIX defines pgid 0 as
    // THE CALLER'S OWN GROUP, so passing it here would signal murmur and the
    // terminal session it runs in. `spawn` refuses to produce a 0, which is
    // the real defence; this is the second lock on that door, and it also
    // lets a state-machine test use 0 to mean "no real process".
    // SAFETY: the pid came from `Child::id()` of a child spawned as its own
    // group leader (`setsid` in `spawn`, `process_group(0)` in `spawn_argv`),
    // so it is also the group id. `killpg` on a raw pgid has no memory-safety
    // hazard; a group that is already gone gives ESRCH.
    let rc = owned::while_owned(owned, |pid| {
        // `killpg(0, …)` does NOT mean "no process" — POSIX defines pgid 0
        // as THE CALLER'S OWN GROUP, so passing it here would signal murmur
        // and the terminal session it runs in. `spawn` refuses to produce a
        // 0, which is the real defence; this is the second lock on that door.
        (pid != 0).then(|| unsafe { libc::killpg(pid as libc::pid_t, sig) })
    })
    .flatten();
    // An unowned claim and a group that is already gone are both the
    // outcome the caller wanted.
    //
    // Limit: `killpg` succeeds when it reaches ANY member, so `true` does not
    // prove every member got it — a member it may not signal (a setuid child,
    // e.g. `!sudo … &`) is skipped silently, and only an all-members denial
    // comes back as EPERM (→ `false`). Nothing here can enumerate a group
    // cheaply, and nothing on Unix gates on this result: quit never disarms
    // `Drop` there (only Windows does), so the backstop pass still runs.
    match rc {
        None => true,
        Some(rc) => rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH),
    }
}

/// Windows: a tree kill, which reaches children but — unlike a Job Object —
/// does not bind a process that deliberately detaches. Spec §3.7 states that
/// weaker guarantee rather than pretending D5 holds identically here.
///
/// The ownership table stays locked across the whole `taskkill`, a process
/// launch: without that, the waiter could release and drop the child's handle
/// in between, freeing the number for a stranger's tree (#2872). Claims and
/// releases wait that long; nothing else does.
#[cfg(not(unix))]
pub fn signal_group(owned: OwnedPid, _sig: i32) -> bool {
    owned::while_owned(owned, |pid| {
        if pid == 0 {
            return true;
        }
        let exit = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()
            .and_then(|st| st.code());
        taskkill_outcome(exit, || pid_listed(pid))
    })
    .unwrap_or(true)
}

/// Judge one `taskkill /F /T` run. Exit 0 is the only code taken at its
/// word: the others are undocumented, and "not found", "access denied" and a
/// tree only partly killed are not reliably told apart by them (#2826). So
/// any other outcome asks whether the root pid is still listed, and only a
/// definite "not listed" counts as gone; an unsure answer is `false`, which
/// keeps the caller's retry armed.
///
/// A root that died while a child it spawned survived also reads as gone.
/// That is no lost retry: a repeat `taskkill /T` walks the tree from the
/// root, so with the root gone it could not reach that child either.
#[cfg(any(not(unix), test))]
pub(super) fn taskkill_outcome(exit: Option<i32>, listed: impl FnOnce() -> Option<bool>) -> bool {
    match exit {
        Some(0) => true,
        _ => listed() == Some(false),
    }
}

/// Whether `tasklist` still lists `pid`; `None` when it could not be asked
/// or its answer could not be read.
///
/// The full table is listed, not filtered by pid: a filtered miss prints a
/// localised "no tasks" line that cannot be told from garbage, while the full
/// table always carries rows (`System`, this process), so a readable table
/// without `pid` is a definite "gone". A pid is a number, not an identity: a
/// recycled pid reads as listed, which only costs one extra retry.
#[cfg(not(unix))]
fn pid_listed(pid: u32) -> Option<bool> {
    let out = std::process::Command::new("tasklist")
        .args(["/NH", "/FO", "CSV"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    tasklist_lists(&String::from_utf8_lossy(&out.stdout), pid)
}

/// Fields per row of `tasklist /FO CSV /NH` without `/V`: image name, pid,
/// session name, session number, memory usage.
#[cfg(any(not(unix), test))]
const TASKLIST_FIELDS: usize = 5;

/// Does `tasklist /FO CSV /NH` output carry a row for `pid`? Rows look like
/// `"ping.exe","1234","Console","1","4,560 K"`; the pid is the second field.
/// "Listed" needs only the matching row. "Gone" needs every non-blank line to
/// be strictly valid quoted CSV with a numeric pid and at least one row seen:
/// empty output, broken quoting or any stray text anywhere is unsure, never
/// proof of absence (#2826).
///
/// This checks CSV syntax, not table integrity. A cut that still leaves valid
/// CSV is indistinguishable from a complete table: one landing between two
/// rows, or one inside a last field that happens to close its quote. A row
/// must carry exactly [`TASKLIST_FIELDS`] fields; any other count is unsure.
/// `pid_listed` rules truncation out by reading to EOF and trusting only a
/// successful exit.
#[cfg(any(not(unix), test))]
pub(super) fn tasklist_lists(csv: &str, pid: u32) -> Option<bool> {
    let mut rows = 0usize;
    for row in csv.lines().map(str::trim).filter(|r| !r.is_empty()) {
        let fields = quoted_csv_fields(row)?;
        if fields.len() != TASKLIST_FIELDS {
            return None;
        }
        let row_pid = fields[1].parse::<u32>().ok()?;
        if row_pid == pid {
            return Some(true);
        }
        rows += 1;
    }
    (rows > 0).then_some(false)
}

/// Strictly split one `tasklist` CSV row whose every field is quoted: each
/// field opens and closes with `"`, an inner quote must be doubled (`""`),
/// and fields are joined by a bare `,`. Anything else (a lone inner quote,
/// text after a closing quote, an unquoted field) is `None` (#2826).
#[cfg(any(not(unix), test))]
fn quoted_csv_fields(row: &str) -> Option<Vec<String>> {
    let mut fields = Vec::new();
    let mut chars = row.chars().peekable();
    loop {
        if chars.next()? != '"' {
            return None;
        }
        let mut field = String::new();
        loop {
            match chars.next()? {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => break,
                c => field.push(c),
            }
        }
        fields.push(field);
        match chars.next() {
            None => return Some(fields),
            Some(',') => {}
            Some(_) => return None,
        }
    }
}

/// The terminal geometry a child should believe it has.
///
/// The child's streams are pipes, so it has no tty to query and tools such as
/// `tput` or `ls` fall back to 80x24. `COLUMNS`/`LINES` are the override those
/// tools honour without a tty; no PTY is introduced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermSize {
    /// Columns the transcript card renders output at.
    pub cols: u16,
    /// Rows of the real terminal.
    pub rows: u16,
}

impl TermSize {
    /// The `(name, value)` pairs exported to the child.
    pub fn env(self) -> [(&'static str, String); 2] {
        [
            ("COLUMNS", self.cols.to_string()),
            ("LINES", self.rows.to_string()),
        ]
    }
}

/// Start `cmd` under the user's shell, as its own process group.
///
/// `size`, when known, is exported as `COLUMNS`/`LINES`. A `COLUMNS=120 cmd`
/// assignment inside `cmd` still wins, since it applies after the inherited
/// environment.
///
/// Synchronous and separate from [`run`] so the caller holds the pid before
/// the child moves into a task: the quit path signals the group directly and
/// cannot wait for an async hop (§3.5).
pub async fn spawn(
    cmd: &str,
    size: Option<TermSize>,
) -> std::io::Result<(tokio::process::Child, OwnedPid)> {
    use tokio::process::Command;
    #[cfg(unix)]
    let (shell, flag) = (
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into()),
        "-c",
    );
    #[cfg(windows)]
    let (shell, flag) = (
        std::env::var("COMSPEC").unwrap_or_else(|_| "cmd".into()),
        "/C",
    );
    let mut command = Command::new(shell);
    command
        .arg(flag)
        .arg(cmd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(size) = size {
        command.envs(size.env());
    }
    // D5: its own group, so a kill reaches `cargo`'s children and not just
    // the shell. A refusal fails the spawn — never an ungrouped child, which
    // would make every later kill lie about what it ended.
    //
    // A new *session*, not just a group: still attached to murmur's terminal,
    // zsh asks it for the window size and overwrites the `COLUMNS`/`LINES`
    // exported above, and anything opening `/dev/tty` (a `sudo` prompt)
    // would scribble over the TUI. `setsid` also makes the child its own
    // group leader, so the pid is the pgid exactly as `process_group(0)` did.
    #[cfg(unix)]
    {
        // SAFETY: setsid(2) is async-signal-safe and touches no parent memory.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = command.spawn()?;
    // `id()` is `None` only once the child has been reaped, which cannot have
    // happened yet. Refuse rather than fall back to 0: that value means "my
    // own process group" to `killpg`, so a silent default would arm every
    // later kill against murmur itself.
    let Some(pid) = child.id() else {
        let _ = child.kill().await;
        return Err(std::io::Error::other(
            "spawned shell reported no pid; refusing to run a command we could not signal",
        ));
    };
    Ok((child, owned::claim(pid)))
}

/// Start an argv-shaped command as its own process group.
///
/// Unlike [`spawn`], this never invokes a shell: every argument remains data,
/// which is required for slash commands whose free-text tail came from the
/// user. The returned child otherwise has the same streaming/cancellation
/// contract as a `!command` child and can be passed straight to [`run`].
pub async fn spawn_argv(
    program: &std::path::Path,
    args: &[String],
    env: &[(&str, &str)],
) -> std::io::Result<(tokio::process::Child, OwnedPid)> {
    use tokio::process::Command;

    let mut command = Command::new(program);
    command
        .args(args)
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn()?;
    let Some(pid) = child.id() else {
        let _ = child.kill().await;
        return Err(std::io::Error::other(
            "spawned command reported no pid; refusing to run a command we could not signal",
        ));
    };
    Ok((child, owned::claim(pid)))
}

/// Read one pipe to EOF, forwarding decoded text.
///
/// The decode is per read, and a read boundary is chosen by the kernel, so a
/// multi-byte character can straddle two reads. `carry` holds an incomplete
/// trailing sequence back until the next read rather than emitting a
/// replacement character for a character that is perfectly fine. One carry
/// per pipe, never shared: interleaving two streams' bytes through a single
/// carry would corrupt both.
async fn pump<R: tokio::io::AsyncRead + Unpin>(mut r: R, tx: mpsc::Sender<String>) {
    let mut buf = vec![0u8; READ_BUF];
    let mut carry: Vec<u8> = Vec::new();
    loop {
        let n = match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        carry.extend_from_slice(&buf[..n]);
        let good = match std::str::from_utf8(&carry) {
            Ok(_) => carry.len(),
            Err(e) => e.valid_up_to(),
        };
        if good > 0 {
            let s = String::from_utf8_lossy(&carry[..good]).into_owned();
            carry.drain(..good);
            if tx.send(s).await.is_err() {
                return;
            }
        }
        // Nothing valid and more than one max-length sequence held back: the
        // leading bytes are genuinely not UTF-8, not merely incomplete. Flush
        // lossily so `carry` cannot grow without bound on binary output.
        if good == 0 && carry.len() > 4 {
            let s = String::from_utf8_lossy(&carry).into_owned();
            carry.clear();
            if tx.send(s).await.is_err() {
                return;
            }
        }
    }
    if !carry.is_empty() {
        let _ = tx.send(String::from_utf8_lossy(&carry).into_owned()).await;
    }
}

#[cfg(unix)]
fn end_of(status: std::process::ExitStatus) -> ShellEnd {
    use std::os::unix::process::ExitStatusExt;
    match status.code() {
        Some(c) => ShellEnd::Exited(c),
        None => ShellEnd::Signaled(status.signal()),
    }
}

#[cfg(not(unix))]
fn end_of(status: std::process::ExitStatus) -> ShellEnd {
    match status.code() {
        Some(c) => ShellEnd::Exited(c),
        None => ShellEnd::Signaled(None),
    }
}

/// How long [`refuse_child`] waits in the foreground for a killed child to be
/// reaped before handing the rest of the wait to a background task.
pub const REFUSE_REAP_GRACE: Duration = Duration::from_secs(2);

/// How often a refused child whose `wait` failed is probed for exit before
/// its claim is released.
pub const REFUSE_ALIVE_POLL: Duration = Duration::from_millis(500);

/// Dispose of a child that was spawned but found no shell or job slot (#2870).
///
/// Killing the group is not enough: the child must also be reaped, or it
/// lingers as a zombie, and its claim must be released, or the number stays
/// "owned" after the OS recycles it for an unrelated process — which murmur
/// would then be willing to signal (#2851). [`run`] does both for a child
/// that got a slot; this is the same ending for one that did not.
///
/// The caller is never held longer than [`REFUSE_REAP_GRACE`]: a child that
/// outlives both kills is left to a background task that keeps waiting. The
/// claim is never released because the grace ran out. It is released when:
///
/// - the child is reaped (by `try_wait` or `wait`) — released at once, so the
///   window of #2877 is no wider than [`run`]'s;
/// - `wait` reports `ECHILD` — the child was already reaped elsewhere, so the
///   number is no longer ours to hold;
/// - `wait` fails any other way — only once a liveness probe shows the pid is
///   gone, polled every [`REFUSE_ALIVE_POLL`] in the background. Holding the
///   claim forever would bring #2870 back; releasing blind could disown a
///   live child.
pub async fn refuse_child(mut child: tokio::process::Child, owned: OwnedPid) {
    signal_group(owned, SIGKILL_NUM);
    // Fallback for the direct child: `killpg` reports success when it reaches
    // ANY member and fails outright on EPERM, so the group kill alone does not
    // prove the shell itself got it. The child is not yet reaped, so its pid
    // is still ours and this cannot hit a stranger. Skipped once the child has
    // exited: on Windows, terminating an exited process is an error, and the
    // warning would be noise.
    match child.try_wait() {
        // Already reaped by `try_wait` itself: release now rather than after
        // a further `wait`, which would only widen the #2877 window.
        Ok(Some(_)) => {
            owned::release(owned);
            return;
        }
        Ok(None) => {
            if let Err(e) = child.start_kill() {
                tracing::warn!(pid = owned.pid(), error = %e, "refused child: direct kill failed");
            }
        }
        // Fall through to `wait`, which classifies the failure.
        Err(_) => {}
    }
    match tokio::time::timeout(REFUSE_REAP_GRACE, child.wait()).await {
        Ok(r) => reaped(r, owned),
        Err(_) => {
            tracing::warn!(
                pid = owned.pid(),
                grace = ?REFUSE_REAP_GRACE,
                "refused child not reaped within the grace; waiting in the background"
            );
            tokio::spawn(async move { reaped(child.wait().await, owned) });
        }
    }
}

/// Release `owned` once its wait has returned — see [`refuse_child`] for the
/// three cases.
fn reaped(r: std::io::Result<std::process::ExitStatus>, owned: OwnedPid) {
    let Err(e) = r else {
        owned::release(owned);
        return;
    };
    if already_reaped(&e) {
        tracing::debug!(
            pid = owned.pid(),
            "refused child: already reaped elsewhere (ECHILD)"
        );
        owned::release(owned);
        return;
    }
    tracing::warn!(
        pid = owned.pid(),
        error = %e,
        "refused child: wait failed; holding the claim until the pid is gone"
    );
    tokio::spawn(release_when_gone(owned));
}

/// `ECHILD`: the child was reaped by someone else (e.g. SIGCHLD ignored).
#[cfg(unix)]
fn already_reaped(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::ECHILD)
}

/// No `ECHILD` off unix; every failure goes through the liveness path.
#[cfg(not(unix))]
fn already_reaped(_e: &std::io::Error) -> bool {
    false
}

/// Release `owned` once the pid no longer answers a liveness probe.
#[cfg(unix)]
async fn release_when_gone(owned: OwnedPid) {
    while super::spool::pid_alive(owned.pid()) {
        tokio::time::sleep(REFUSE_ALIVE_POLL).await;
    }
    owned::release(owned);
}

/// Without a liveness probe there is nothing to wait on; release as before
/// rather than hold the claim forever (#2870).
#[cfg(not(unix))]
async fn release_when_gone(owned: OwnedPid) {
    owned::release(owned);
}

/// Drive a spawned `!command` to its end, streaming output as it arrives.
///
/// Not bounded by any clock (D1): it returns when the command finishes or
/// when `cancel` fires, and nothing else. Every chunk the command produced
/// has been forwarded by the time this returns, so the `ShellDone` the caller
/// sends afterwards can never overtake output on the same ordered channel
/// (D9).
///
/// When `spool` is `Some`, every forwarded chunk is mirrored into it first,
/// so the file holds everything the card ever saw — including after the job
/// is backgrounded and nobody is reading `tx`.
pub async fn run(
    child: tokio::process::Child,
    owned: OwnedPid,
    gen_id: u64,
    tx: mpsc::Sender<StreamMsg>,
    cancel: oneshot::Receiver<()>,
    mut spool: Option<Spool>,
) -> ShellEnd {
    let mut child = child;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    // One channel, two readers. Both clones must be moved into the tasks so
    // that EOF on both pipes closes the channel — a stray clone here would
    // make the drain below wait out its whole grace period every time.
    let (out_tx, mut out_rx) = mpsc::channel::<String>(64);
    match (stdout, stderr) {
        (Some(o), Some(e)) => {
            tokio::spawn(pump(o, out_tx.clone()));
            tokio::spawn(pump(e, out_tx));
        }
        (Some(o), None) => {
            tokio::spawn(pump(o, out_tx));
        }
        (None, Some(e)) => {
            tokio::spawn(pump(e, out_tx));
        }
        (None, None) => drop(out_tx),
    }

    let (done_tx, mut done_rx) = oneshot::channel();
    tokio::spawn(async move {
        let status = child.wait().await;
        // Exited: the pid is no longer ours (#2851). Release it here, before
        // anything else can observe the exit, and before `child` (on Windows,
        // the handle that keeps the number from being reused) is dropped.
        owned::release(owned);
        let _ = done_tx.send(status);
    });

    let mut cancel = cancel;
    let mut cancelled = false;
    let mut end: Option<ShellEnd> = None;
    // `Some` only between SIGTERM and its SIGKILL; dropped when the loop ends.
    let mut escalate: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    loop {
        tokio::select! {
            Some(chunk) = out_rx.recv() => {
                if let Some(s) = spool.as_mut() {
                    s.write(&chunk);
                }
                if tx.send(StreamMsg::ShellOutput { gen_id, chunk }).await.is_err() {
                    break; // UI gone
                }
            }
            r = &mut done_rx => {
                end = Some(match r {
                    Ok(Ok(status)) => end_of(status),
                    _ => ShellEnd::Signaled(None),
                });
                break;
            }
            _ = &mut cancel, if !cancelled => {
                cancelled = true;
                signal_group(owned, SIGTERM_NUM);
                // D5: the escalation is OWNED BY THIS LOOP, not detached. A
                // child that exits inside the grace breaks below and drops
                // this timer, so no delayed `killpg` is ever left in flight —
                // which also means we never signal a pgid we have stopped
                // owning, as a recycled pid would make somebody else's.
                escalate = Some(Box::pin(tokio::time::sleep(KILL_GRACE)));
            }
            () = async { escalate.as_mut().expect("guarded by the condition").await },
                 if escalate.is_some() =>
            {
                signal_group(owned, SIGKILL_NUM);
                escalate = None; // fires once
            }
        }
    }

    // D9: the child is gone but a grandchild may still hold the pipes, so the
    // drain is bounded — and when the bound is what stopped it, the card says
    // so instead of losing the tail in silence.
    let deadline = tokio::time::Instant::now() + DRAIN_GRACE;
    if !drain(&mut out_rx, &tx, gen_id, deadline, spool.as_mut()).await {
        // Chunks are joined verbatim; the note owns its line break.
        let chunk = format!("\n{DRAIN_INCOMPLETE_NOTE}");
        if let Some(s) = spool.as_mut() {
            s.write(&chunk);
        }
        let _ = tx.send(StreamMsg::ShellOutput { gen_id, chunk }).await;
    }

    if cancelled {
        ShellEnd::Cancelled
    } else {
        end.unwrap_or(ShellEnd::Signaled(None))
    }
}

/// Forward `out_rx` until EOF (`true`) or `deadline` (`false`). A starved
/// process can pass the deadline before the pumps ever ran (#2427), so they
/// get [`DRAIN_SETTLE_YIELDS`] more turns — turns, not time, so a grandchild
/// holding the pipes still cannot keep this open.
async fn drain(
    out_rx: &mut mpsc::Receiver<String>,
    tx: &mpsc::Sender<StreamMsg>,
    gen_id: u64,
    deadline: tokio::time::Instant,
    mut spool: Option<&mut Spool>,
) -> bool {
    let mut idle_turns = 0;
    loop {
        let next = match tokio::time::timeout_at(deadline, out_rx.recv()).await {
            Ok(next) => next,
            Err(_) => match out_rx.try_recv() {
                Ok(chunk) => Some(chunk),
                Err(mpsc::error::TryRecvError::Disconnected) => None,
                Err(mpsc::error::TryRecvError::Empty) if idle_turns < DRAIN_SETTLE_YIELDS => {
                    idle_turns += 1;
                    tokio::task::yield_now().await;
                    continue;
                }
                Err(mpsc::error::TryRecvError::Empty) => return false,
            },
        };
        let Some(chunk) = next else { return true };
        idle_turns = 0;
        if let Some(s) = spool.as_deref_mut() {
            s.write(&chunk);
        }
        if tx
            .send(StreamMsg::ShellOutput { gen_id, chunk })
            .await
            .is_err()
        {
            return true; // UI gone; nobody left to tell
        }
    }
}

/// Is this pid still alive? Test-only and shared with the sibling module's
/// tests, so it lives here rather than inside one `mod tests`.
#[cfg(all(test, unix))]
pub(super) fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 probes existence only.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(test)]
mod tests;
