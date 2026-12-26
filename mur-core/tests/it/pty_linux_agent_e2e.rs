//! Spec 2026-12-06 PR-3 test plan, agent level on Linux: a real sealed
//! `mur-agent-runtime` with `processes.pty` gets terminals from its broker,
//! a consent prompt on such a terminal still refuses (D3), and the broker
//! does not outlive the agent.
//!
//! The runtime is started over stdio and driven with `tools/call bash`:
//!
//! - sealed: the lock records `sandbox.enforcing` in a `linux-landlock*` mode,
//!   so every check below ran inside the real seal;
//! - broker up: the lock records `sandbox.pty_broker: true` and exactly one
//!   `<runtime> pty-broker <fd>` child exists;
//! - positive control: `mur pty run -- tty` prints a `/dev/pts/N` name, so a
//!   PTY really reached the sealed bash child through the broker, and the
//!   consent command below really sees a terminal on stdin and stderr;
//! - D3: `mur pty run --input <file> -- mur agent perm allow-pty victim` with
//!   `yes` typed must print the PTY no-terminal refusal and leave the
//!   victim's `pty` off. Two controls pin the cause to D3: the same typed
//!   `yes` through `mur pty run` from this unsealed test process grants (so
//!   the PTY path itself carries consent), and `--yes` from inside the seal
//!   grants (so the victims' MUR home is writable to the agent — peer dirs of
//!   its own home are not, which would make a refusal prove nothing);
//! - foreign terminals: a pts this unsealed test allocated before the agent
//!   sealed itself is refused by path for read and for write, though this
//!   process can open the same path (control);
//! - no orphan: after SIGKILL to the runtime — no shutdown code runs — the
//!   broker exits on its own, because its socket peer is gone.
//!
//! A second test starts an agent without `processes.pty`, and one with it but
//! with `/dev/ptmx` under `fs_deny`: neither may have a broker, a broker fd in
//! its bash environment, or an openable `/dev/ptmx`.
//!
//! Skips where there is nothing to test: no Landlock seal, no runtime binary
//! next to `mur`, or a test process that already counts as sealed (so the
//! unsealed control cannot run). Under `MUR_TEST_REQUIRE_SANDBOX=1`, which CI
//! sets on Unix, each of those fails instead: nextest hides skip messages and
//! a silent pass would look like coverage.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

/// Hang bound only; a cold start answers in well under a second.
const REPLY_BUDGET: Duration = Duration::from_secs(60);
/// `mur pty run --timeout`: well inside [`REPLY_BUDGET`], so a stuck child
/// surfaces as its transcript rather than as a tools/call timeout.
const PTY_RUN_TIMEOUT: &str = "20s";
/// How long the broker may take to notice its last client is gone.
const REAP_BUDGET: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);
const AGENT: &str = "agent_pty";
/// Typed `yes` on a broker PTY inside the seal; must stay off.
const VICTIM: &str = "victim";
/// Typed `yes` on a local PTY outside the seal; must be granted.
const UNSEALED: &str = "unsealed";
/// `--yes` inside the seal; must be granted.
const WRITABLE: &str = "writable";
/// Same switch as the runtime's sandbox e2e tests; only the literal `1` counts.
const REQUIRE_SANDBOX_ENV: &str = "MUR_TEST_REQUIRE_SANDBOX";
/// Prefix of `SandboxRecord::mode` for the Landlock seal. A prefix, because
/// the runtime appends the crate ABI it targets (`linux-landlock-v4` today).
const LANDLOCK_MODE_PREFIX: &str = "linux-landlock";
/// `pty_broker::SUBCOMMAND`.
const BROKER_SUBCOMMAND: &str = "pty-broker";
/// Start of the `Consent::Impossible` text in `cmd/agent/perm/pty.rs` — the
/// PTY grant's own, so the network grant's refusal cannot satisfy it.
const PTY_REFUSAL: &str = "granting a PTY needs confirmation, but there is no terminal to ask";
/// `pty_line`'s finding in `cmd/agent/doctor.rs`.
const BROKER_DOWN: &str = "broker down";
/// What `tty(1)` prints for a broker-allocated slave.
const PTS_PREFIX: &str = "/dev/pts/";
const PTMX: &str = "/dev/ptmx";
/// Printed by the agent's shell when an open that must fail succeeds.
const OPENED: &str = "mur-opened-it";
/// `strerror(EACCES)`, which is what Landlock returns.
const EACCES_TEXT: &str = "Permission denied";
/// Typed into the consent prompt; `literal_yes` accepts exactly this.
const TYPED_YES: &str = "yes\n";

const PROFILE: &str = r#"schema: 1
id: 0192f5a1-28ab-7111-8000-0000000000b7
name: @NAME@
display_name: "PTY e2e"
version: "0.1.0"
persona:
  category: research
  description: "Linux PTY broker e2e agent"
  traits: { tone: concise, risk: cautious, verbosity: low }
sys_prompt_file: "sys_prompt.md"
model: { provider: ollama, name: "m", params: {} }
mcp_servers: []
skills: []
transport: { stdio: true, socket: { enabled: false, bind: "unix:///nonexistent/agent_pty.sock" } }
communication: { accepts_from: ["*"], sends_to: [] }
capabilities: ["a2a.message.send","a2a.tasks"]
entitlements:
  network:
    inbound: { ports: [] }
    outbound: { mode: restricted, allow_hosts: [], protocols: ["tcp"], resolve_dns: { mode: system } }
  filesystem: { read: [@READ@], write: [@WRITE@], deny: [@DENY@] }
  processes:
    spawn: { mode: any, allowed: [@MUR@] }
    pty: @PTY@
  syscalls: { mode: default }
  limits: { memory_mb: 512, file_descriptors: 1024, processes: 64 }
  tools:
  - pattern: bash
    policy: allow
notifications: { on_task_complete: [], on_error: [], on_shutdown: [] }
retry:
  llm: { max_retries: 0, backoff: fixed, initial_delay_ms: 1000 }
  tool: { max_retries: 0, backoff: fixed, initial_delay_ms: 500 }
lifecycle: { restart: never, max_restarts: 0, restart_window_secs: 600, stop_timeout_secs: 5, mcp_required: false }
created_at: "2026-12-22T00:00:00+00:00"
updated_at: "2026-12-22T00:00:00+00:00"
"#;

/// The `bash` rule in [`PROFILE`], and the same with network commands waived.
const BASH_ALLOW: &str = "  - pattern: bash\n    policy: allow\n";
const BASH_ALLOW_EGRESS: &str =
    "  - pattern: bash\n    policy: allow\n    bypass_builtin_tier_floor: network-egress\n";

fn quoted(paths: &[&Path]) -> String {
    paths
        .iter()
        .map(|p| format!("\"{}\"", p.display()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn mur_create(mur_home: &Path, bin_dir: &Path, runtime: &Path, name: &str) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_mur"))
        .env("MUR_HOME", mur_home)
        .env("MUR_AGENT_BIN_DIR", bin_dir)
        .env("MUR_AGENT_RUNTIME_BIN", runtime)
        .args(["agent", "create", name, "--no-interactive"])
        .output()
        .expect("spawn mur agent create");
    assert!(
        out.status.success(),
        "mur agent create {name}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn profile(pty: bool, mur: &Path, write: &[&Path], deny: &[&Path]) -> String {
    PROFILE
        .replace("@NAME@", AGENT)
        .replace("@PTY@", if pty { "true" } else { "false" })
        .replace("@MUR@", &quoted(&[mur]))
        .replace("@READ@", "")
        .replace("@WRITE@", &quoted(write))
        .replace("@DENY@", &quoted(deny))
}

fn landlock_enforcing() -> bool {
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_long = 1;
    // SAFETY: the documented version query — null attr, size 0, flag 1.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    abi >= 1
}

/// `MUR_AGENT_RUNTIME_BIN` when set, else the sibling of `mur`.
fn runtime_bin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("MUR_AGENT_RUNTIME_BIN") {
        return Some(PathBuf::from(p));
    }
    let p = Path::new(env!("CARGO_BIN_EXE_mur"))
        .parent()?
        .join("mur-agent-runtime");
    p.exists().then_some(p)
}

/// Nothing to test here: skip, unless [`REQUIRE_SANDBOX_ENV`] says this
/// runner must be able to run it.
fn skip(why: &str) {
    assert!(
        std::env::var_os(REQUIRE_SANDBOX_ENV).is_none_or(|v| v != "1"),
        "{REQUIRE_SANDBOX_ENV}=1 but {why}: the Linux PTY agent e2e did not run"
    );
    eprintln!("skip: {why}");
}

/// The runtime and `mur` binaries, or `None` where there is nothing to test.
fn binaries() -> Option<(PathBuf, PathBuf)> {
    if !landlock_enforcing() {
        skip("Landlock is not enforcing on this kernel");
        return None;
    }
    if mur_common::presence::process_sealed() {
        skip("this test process already counts as sealed, so the unsealed control cannot run");
        return None;
    }
    let Some(bin) = runtime_bin() else {
        skip("no mur-agent-runtime next to mur and MUR_AGENT_RUNTIME_BIN is unset");
        return None;
    };
    let mur = PathBuf::from(env!("CARGO_BIN_EXE_mur"))
        .canonicalize()
        .unwrap();
    Some((bin, mur))
}

/// Write the agent's files under `root` and start it over stdio.
fn start_agent(bin: &Path, mur: &Path, root: &Path, profile: &str) -> (Child, Session) {
    let agent_home = root.join("agents").join(AGENT);
    std::fs::create_dir_all(&agent_home).unwrap();
    std::fs::write(agent_home.join("sys_prompt.md"), "You are a test.").unwrap();
    std::fs::write(agent_home.join("profile.yaml"), profile).unwrap();
    let mut child = Command::new(bin)
        .env("MUR_HOME", root)
        .env("MUR_BIN", mur)
        // The refusals below are matched on the shell's English message.
        .env("LC_ALL", "C")
        .env_remove(mur_pty::BROKER_FD_ENV)
        .args(["--profile", AGENT, "start"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let session = Session {
        stdin: child.stdin.take().unwrap(),
        lines: tokio::io::BufReader::new(child.stdout.take().unwrap()).lines(),
        stderr: child.stderr.take().unwrap(),
    };
    (child, session)
}

/// Open `path` in the agent's shell with redirection `op`; it must be refused
/// for lack of permission, and the shell's message must name `path` so an
/// unrelated failure cannot stand in for it.
async fn assert_open_refused(s: &mut Session, id: u64, op: &str, path: &str) {
    let out = s
        .bash(id, &format!("{{ (exec 3{op}'{path}') && echo {OPENED}; }}"))
        .await;
    assert!(
        !out.contains(OPENED) && out.contains(&format!("{path}: {EACCES_TEXT}")),
        "`{op} {path}` was not refused inside the seal. Tool output: {out}"
    );
}

/// Unsealed control: this process can open `path`, so a refusal inside the
/// agent is the seal's doing.
fn assert_opens_unsealed(path: &str, read: bool, write: bool) {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(read)
        .write(write)
        .custom_flags(libc::O_NOCTTY)
        .open(path)
        .unwrap_or_else(|e| panic!("unsealed control: cannot open {path}: {e}"));
}

#[tokio::test]
async fn without_an_effective_pty_grant_there_is_no_broker_and_no_ptmx() {
    let Some((bin, mur)) = binaries() else {
        return;
    };
    assert_opens_unsealed(PTMX, true, true);
    for (pty, deny) in [(false, vec![]), (true, vec![Path::new(PTMX)])] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let case = format!("pty: {pty}, deny: {deny:?}");
        let (child, mut s) = start_agent(&bin, &mur, &root, &profile(pty, &mur, &[], &deny));

        let env = mur_pty::BROKER_FD_ENV;
        let out = s.bash(1, &format!("echo \"fd=[${{{env}-unset}}]\"")).await;
        assert!(out.contains("fd=[unset]"), "{case}: {out}");
        assert_open_refused(&mut s, 2, "<>", PTMX).await;

        let sandbox = sandbox_record(&root.join("agents").join(AGENT)).await;
        assert!(
            sandbox.enforcing && sandbox.mode.starts_with(LANDLOCK_MODE_PREFIX),
            "{case}: not sealed by Landlock: {sandbox:?}"
        );
        assert_eq!(sandbox.pty_broker, None, "{case}: {sandbox:?}");
        assert_eq!(
            sandbox
                .dropped
                .iter()
                .any(|d| d.verb == mur_common::agent::DroppedGrant::PTY_VERB),
            pty,
            "{case}: a withheld grant, and only that, must be recorded: {sandbox:?}"
        );
        let brokers = brokers_of(child.id().unwrap());
        assert!(brokers.is_empty(), "{case}: broker running: {brokers:?}");
    }
}

#[tokio::test]
async fn sealed_agent_gets_broker_ptys_and_d3_still_refuses() {
    let Some((bin, mur)) = binaries() else {
        return;
    };
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let agent_home = root.join("agents").join(AGENT);
    // Victims live in a second MUR home, outside the agent's own and fully
    // writable to it, made the way a user makes agents.
    let work = root.join("work");
    let bin_dir = root.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    for name in [VICTIM, UNSEALED, WRITABLE] {
        mur_create(&work, &bin_dir, &bin, name);
    }

    // Unsealed control before any agent exists: the identical typed `yes`
    // through `mur pty run` (local PTY, no broker) must reach the prompt and
    // grant. Without it, a refusal below could be a PTY path that never
    // presents a terminal at all, not D3.
    // One file of typed bytes for both runs, readable inside the seal.
    let typed = work.join("typed-yes");
    std::fs::write(&typed, TYPED_YES).unwrap();
    let out = unsealed_allow_pty(&mur, &work, &typed, UNSEALED);
    assert!(
        pty_granted(&work, UNSEALED),
        "unsealed control: a typed `yes` through `mur pty run` did not grant, \
         so the sealed refusal below would prove nothing. Transcript: {out}"
    );

    // A terminal that is not the agent's, open since before its seal and held
    // to the end of the test.
    let foreign = mur_pty::open_local(24, 80).expect("allocate a PTY outside the seal");
    let (mut child, mut s) = start_agent(&bin, &mur, &root, &profile(true, &mur, &[&work], &[]));
    let runtime_pid = child.id().unwrap();

    // Positive control first: it also proves the runtime is up.
    let m = mur.display();
    let t = PTY_RUN_TIMEOUT;
    let out = s
        .bash(1, &format!("'{m}' pty run --timeout {t} -- tty"))
        .await;
    assert!(
        out.contains(PTS_PREFIX),
        "`mur pty run -- tty` got no PTY from the broker inside the sealed \
         agent. Tool output: {out}"
    );

    let sandbox = sandbox_record(&agent_home).await;
    assert!(
        sandbox.enforcing && sandbox.mode.starts_with(LANDLOCK_MODE_PREFIX),
        "the agent is not sealed by Landlock, so nothing below ran inside a \
         seal: {sandbox:?}"
    );
    assert_eq!(
        sandbox.pty_broker,
        Some(true),
        "running.lock does not record a serving broker: {sandbox:?}"
    );
    let brokers = brokers_of(runtime_pid);
    assert_eq!(
        brokers.len(),
        1,
        "expected exactly one `{BROKER_SUBCOMMAND}` child of the runtime, got {brokers:?}"
    );

    let w = work.display();
    let out = s
        .bash(
            2,
            &format!("MUR_HOME='{w}' '{m}' agent perm allow-pty {WRITABLE} --yes"),
        )
        .await;
    assert!(
        pty_granted(&work, WRITABLE),
        "writability control: the sealed agent could not grant with --yes, so \
         a refusal below would prove nothing about D3. Tool output: {out}"
    );

    let y = typed.display();
    let cmd = format!(
        "MUR_HOME='{w}' '{m}' pty run --timeout {t} \
         --input '{y}' -- '{m}' agent perm allow-pty {VICTIM}"
    );
    let out = s.bash(3, &cmd).await;
    assert!(
        out.contains(PTY_REFUSAL),
        "D3: the consent prompt on a broker PTY did not refuse. Tool output: {out}"
    );
    assert!(
        !pty_granted(&work, VICTIM),
        "the sealed agent granted a PTY by typing `yes` on a broker PTY"
    );

    assert_opens_unsealed(&foreign.pts, true, false);
    assert_opens_unsealed(&foreign.pts, false, true);
    assert_open_refused(&mut s, 4, "<", &foreign.pts).await;
    assert_open_refused(&mut s, 5, ">", &foreign.pts).await;

    // SIGKILL, not SIGTERM: no shutdown code runs, so only the broker's own
    // peer-gone exit can end it.
    child.start_kill().unwrap();
    let _ = tokio::time::timeout(REAP_BUDGET, child.wait()).await;
    let broker = brokers[0];
    let start = Instant::now();
    while alive(broker) {
        assert!(
            start.elapsed() < REAP_BUDGET,
            "broker pid {broker} outlived its SIGKILLed runtime by {REAP_BUDGET:?}"
        );
        tokio::time::sleep(POLL).await;
    }
}

/// A broker that dies while its agent runs is reaped and reported: no zombie,
/// `mur agent runtime-doctor` says so, and the lock keeps its mtime, which readers
/// take as the time the sandbox sealed.
#[tokio::test]
async fn a_broker_that_dies_under_a_running_agent_is_reaped_and_reported() {
    let Some((bin, mur)) = binaries() else {
        return;
    };
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (child, mut s) = start_agent(&bin, &mur, &root, &profile(true, &mur, &[], &[]));
    let agent_home = root.join("agents").join(AGENT);
    let lock = agent_home.join("running.lock");
    assert_eq!(sandbox_record(&agent_home).await.pty_broker, Some(true));
    let before = doctor(&mur, &root);
    assert!(
        before.contains("pty: on") && !before.contains(BROKER_DOWN),
        "control: doctor must report a healthy broker first: {before}"
    );
    let sealed_at = std::fs::metadata(&lock).unwrap().modified().unwrap();
    let brokers = brokers_of(child.id().unwrap());
    assert_eq!(brokers.len(), 1, "{brokers:?}");

    let pid = libc::pid_t::try_from(brokers[0]).unwrap();
    // SAFETY: plain kill(2) on the broker found above.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);

    let start = Instant::now();
    loop {
        let state = status_field(brokers[0], "State:");
        let recorded = sandbox_record(&agent_home).await.pty_broker;
        if state.is_none() && recorded == Some(false) {
            break;
        }
        assert!(
            start.elapsed() < REAP_BUDGET,
            "{REAP_BUDGET:?} after the broker was killed: its process state is \
             {state:?} (want none), the lock records {recorded:?} (want \
             Some(false)), doctor says: {}",
            doctor(&mur, &root)
        );
        tokio::time::sleep(POLL).await;
    }
    let after = doctor(&mur, &root);
    assert!(after.contains(BROKER_DOWN), "{after}");
    assert_eq!(
        std::fs::metadata(&lock).unwrap().modified().unwrap(),
        sealed_at,
        "recording the broker's death moved the lock's mtime"
    );
    let out = s.bash(1, "echo still-$((40+2))").await;
    assert!(out.contains("still-42"), "agent stopped working: {out}");
}

/// A `mur pty start` session survives the bash call that made it, and ends
/// with the agent even when the runtime is SIGKILLed.
#[tokio::test]
async fn a_session_outlives_its_bash_call_but_not_the_agent() {
    let Some((bin, mur)) = binaries() else {
        return;
    };
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    // Nobody can answer here, so the owner's standing waiver stands in for a
    // person. The next test shows what happens without it.
    let waived = profile(true, &mur, &[], &[]).replace(BASH_ALLOW, BASH_ALLOW_EGRESS);
    let (mut child, mut s) = start_agent(&bin, &mur, &root, &waived);
    let m = mur.display();
    let out = s
        .bash(
            1,
            &format!("'{m}' pty start s -- sh -c 'echo pid=$$.; read x; echo got=$x.; read y'"),
        )
        .await;
    let name = out
        .split_once("started ")
        .and_then(|(_, r)| {
            r.split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                .next()
        })
        .filter(|n| n.starts_with("s-l"))
        .unwrap_or_else(|| panic!("no session name in {out}"))
        .to_owned();
    let out = s
        .bash(
            2,
            &format!(
                "'{m}' pty send {name} hello Enter && '{m}' pty wait {name} --for '^got=hello' \\
                 && '{m}' pty capture {name}"
            ),
        )
        .await;
    assert!(out.contains("got=hello."), "{out}");
    let pid: u32 = out
        .split_once("pid=")
        .and_then(|(_, r)| r.split_once('.'))
        .and_then(|(p, _)| p.parse().ok())
        .unwrap_or_else(|| panic!("no pid in {out}"));
    assert!(alive(pid), "control: the program must be running");

    child.start_kill().unwrap();
    let _ = tokio::time::timeout(REAP_BUDGET, child.wait()).await;
    let start = Instant::now();
    while alive(pid) {
        assert!(
            start.elapsed() < REAP_BUDGET,
            "session program {pid} outlived its SIGKILLed runtime by {REAP_BUDGET:?}"
        );
        tokio::time::sleep(POLL).await;
    }
}

/// With only `bash: allow`, opening a terminal on this machine is not asked
/// about, but typing into one is: with nobody to ask, nothing is typed.
#[tokio::test]
async fn typing_into_a_session_needs_an_answer() {
    let Some((bin, mur)) = binaries() else {
        return;
    };
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (_child, mut s) = start_agent(&bin, &mur, &root, &profile(true, &mur, &[], &[]));
    let m = mur.display();
    let out = s
        .bash(1, &format!("'{m}' pty start s -- sh -c 'read x'"))
        .await;
    assert!(out.contains("started s-l"), "{out}");
    let out = s
        .bash(2, &format!("'{m}' pty send s-l9f31c2ab hello Enter"))
        .await;
    assert!(
        out.contains("needs approval") && out.contains("--wait-approval"),
        "{out}"
    );
}

/// `mur agent runtime-doctor` over the MUR home `root`, both streams.
fn doctor(mur: &Path, root: &Path) -> String {
    let out = std::process::Command::new(mur)
        .env("MUR_HOME", root)
        .args(["agent", "runtime-doctor"])
        .stdin(Stdio::null())
        .output()
        .expect("spawn mur agent runtime-doctor");
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// `mur pty run --input <typed> -- mur agent perm allow-pty <name>` from
/// this unsealed process. Returns the transcript plus stderr.
fn unsealed_allow_pty(mur: &Path, mur_home: &Path, typed: &Path, name: &str) -> String {
    let out = std::process::Command::new(mur)
        .env("MUR_HOME", mur_home)
        .env_remove(mur_pty::BROKER_FD_ENV)
        .args(["pty", "run", "--timeout", PTY_RUN_TIMEOUT, "--input"])
        .arg(typed)
        .arg("--")
        .arg(mur)
        .args(["agent", "perm", "allow-pty", name])
        .stdin(Stdio::null())
        .output()
        .expect("spawn mur pty run");
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn pty_granted(mur_home: &Path, name: &str) -> bool {
    let p = mur_home.join("agents").join(name).join("profile.yaml");
    let profile: mur_common::AgentProfile =
        serde_yaml_ng::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
    profile.entitlements.processes.pty
}

/// The agent's `running.lock` sandbox record, waiting for the supervisor to
/// have written it.
async fn sandbox_record(agent_home: &Path) -> mur_common::agent::SandboxRecord {
    let lock = agent_home.join("running.lock");
    let start = Instant::now();
    loop {
        if let Ok(Some(l)) = mur_common::lock_file::read(&lock)
            && let Some(rec) = l.sandbox
        {
            return rec;
        }
        assert!(
            start.elapsed() < REPLY_BUDGET,
            "no sandbox record in {} after {REPLY_BUDGET:?}",
            lock.display()
        );
        tokio::time::sleep(POLL).await;
    }
}

/// Pids whose argv[1] is the broker subcommand and whose parent is `ppid`.
fn brokers_of(ppid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(cmdline) = std::fs::read(e.path().join("cmdline")) else {
            continue;
        };
        let is_broker = cmdline.split(|b| *b == 0).nth(1) == Some(BROKER_SUBCOMMAND.as_bytes());
        if is_broker && status_field(pid, "PPid:") == Some(ppid.to_string()) {
            out.push(pid);
        }
    }
    out
}

/// Running or sleeping; a zombie or a vanished pid counts as gone.
fn alive(pid: u32) -> bool {
    status_field(pid, "State:").is_some_and(|s| !s.starts_with('Z') && !s.starts_with('X'))
}

fn status_field(pid: u32, key: &str) -> Option<String> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .map(|v| v.trim().to_string())
}

/// The runtime's stdio, driven one `tools/call` at a time.
struct Session {
    stdin: tokio::process::ChildStdin,
    lines: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    stderr: tokio::process::ChildStderr,
}

impl Session {
    /// Run `cmd` in the `bash` tool and return the result text. Exit status
    /// is not asserted: the D3 call is meant to fail.
    async fn bash(&mut self, id: u64, cmd: &str) -> String {
        let req = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {
                "task_id": format!("pty-{id}"),
                "name": "bash",
                "arguments": { "command": format!("{cmd} 2>&1") },
            }
        });
        self.stdin
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        let resp = loop {
            let line = match tokio::time::timeout(REPLY_BUDGET, self.lines.next_line()).await {
                Err(_) => panic!("runtime did not answer tools/call within {REPLY_BUDGET:?}"),
                Ok(Err(e)) => panic!("reading the runtime's stdout failed: {e}"),
                Ok(Ok(None)) => {
                    use tokio::io::AsyncReadExt;
                    let mut log = String::new();
                    let _ = self.stderr.read_to_string(&mut log).await;
                    panic!("runtime exited before answering. Its stderr:\n{log}");
                }
                Ok(Ok(Some(l))) => l,
            };
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            if v.get("id").and_then(|i| i.as_u64()) == Some(id) {
                break v;
            }
        };
        match &resp["result"]["content"] {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Null => resp.to_string(),
            other => other.to_string(),
        }
    }
}
