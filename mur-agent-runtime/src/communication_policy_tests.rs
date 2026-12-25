//! Unit tests for caller identification and the accepts_from decision.
//! Process lineage is a fake tree so these are deterministic on every OS.

use super::*;

const SELF: u32 = 100;
const PEER: u32 = 200;
const CLI: u32 = 500;

/// 101 → 100 (self) ; 201 → 200 (peer "watcher") ; 501 → 500 → 1 (user shell)
fn tree(pid: u32) -> Option<u32> {
    match pid {
        101 => Some(SELF),
        202 => Some(201),
        201 => Some(PEER),
        PEER | SELF => Some(CLI),
        501 => Some(CLI),
        CLI => Some(1),
        _ => None,
    }
}

fn running() -> HashMap<u32, String> {
    HashMap::from([(PEER, "watcher".to_string())])
}

fn list(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|s| s.to_string()).collect()
}

/// Write `agents/<name>/running.lock` claiming `pid`, as a real runtime would:
/// a hand-rolled JSON missing a required field fails to parse and is skipped,
/// which would make any "not named" assertion pass for the wrong reason.
fn write_lock(agents: &Path, name: &str, pid: u32) {
    let dir = agents.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let lock = mur_common::LockFile {
        schema: 1,
        uuid: "u".into(),
        name: name.into(),
        pid,
        ppid: 0,
        started_at: "2026-01-01T00:00:00Z".into(),
        binary_version: "t".into(),
        transports: mur_common::agent::LockTransports {
            stdio: false,
            unix_socket: None,
            tcp: None,
            webhook: None,
        },
        card_digest: String::new(),
        capabilities: Vec::new(),
        build_sha: String::new(),
        proto_version: 0,
        sandbox: None,
        startup_override: None,
        override_rejected: None,
    };
    let path = dir.join("running.lock");
    std::fs::write(&path, serde_json::to_vec(&lock).unwrap()).unwrap();
    assert!(mur_common::lock_file::read(&path).unwrap().is_some());
}

#[test]
fn a_peer_and_its_descendants_are_that_peer() {
    for pid in [PEER, 201, 202] {
        assert_eq!(
            identify(Some(pid), SELF, &running(), tree),
            Caller::Agent("watcher".into()),
            "pid {pid}"
        );
    }
}

#[test]
fn own_children_are_self_even_when_a_peer_launched_us() {
    // Nearest match wins: SELF is reached before anything above it.
    assert_eq!(
        identify(Some(101), SELF, &running(), tree),
        Caller::SelfAgent
    );
    assert_eq!(
        identify(Some(SELF), SELF, &running(), tree),
        Caller::SelfAgent
    );
}

#[test]
fn a_process_outside_every_agent_is_the_user() {
    assert_eq!(identify(Some(501), SELF, &running(), tree), Caller::User);
    assert_eq!(identify(Some(CLI), SELF, &running(), tree), Caller::User);
}

#[test]
fn a_missing_or_zero_pid_is_unknown() {
    assert_eq!(identify(None, SELF, &running(), tree), Caller::Unknown);
    assert_eq!(identify(Some(0), SELF, &running(), tree), Caller::Unknown);
}

#[test]
fn a_parent_cycle_terminates_as_unknown() {
    let cyc = |p: u32| Some(if p == 7 { 8 } else { 7 });
    assert_eq!(identify(Some(7), SELF, &running(), cyc), Caller::Unknown);
}

#[test]
fn a_self_parented_pid_is_unknown() {
    assert_eq!(
        identify(Some(9), SELF, &running(), |_| Some(9)),
        Caller::Unknown
    );
}

/// A child of peer "watcher" (202 → 201 → 200) whose ancestry cannot be read
/// past the first hop: lineage is not established, so it must not read as
/// the user.
fn blind_after(first_hop: u32) -> impl Fn(u32) -> Option<u32> {
    move |p| tree(p).filter(|_| p == first_hop)
}

#[test]
fn an_unreadable_parent_is_unknown_not_user() {
    assert_eq!(
        identify(Some(202), SELF, &running(), |_| None),
        Caller::Unknown
    );
    assert_eq!(
        identify(Some(202), SELF, &running(), blind_after(202)),
        Caller::Unknown
    );
}

/// The whole accept decision, not just the walk: an excluded peer's child
/// connecting while lineage is unreadable (sealed procfs, oracle dead or
/// never started) is refused by a restricted list.
#[test]
fn excluded_peer_child_is_refused_when_lineage_is_unreadable() {
    let tmp = tempfile::TempDir::new().unwrap();
    let policy = AcceptPolicy {
        accepts_from: list(&["notify_*"]),
        agents_dir: tmp.path().to_path_buf(),
        self_pid: SELF,
    };
    let dead_oracle = |_: u32| None;
    let err = policy.check_with(Some(202), dead_oracle).unwrap_err();
    assert!(err.contains("could not be identified"), "{err}");
    assert!(policy.check_with(Some(202), blind_after(202)).is_err());
    // Control: with lineage readable, the user's shell is still admitted.
    assert_eq!(policy.check_with(Some(501), tree), Ok(Caller::User));
}

#[test]
fn restricted_list_refuses_unlisted_peer_but_never_the_user_or_self() {
    let l = list(&["notify_*"]);
    assert!(admits(&l, &Caller::Agent("watcher".into())).is_err());
    assert!(admits(&l, &Caller::Agent("notify_x".into())).is_ok());
    assert!(admits(&l, &Caller::User).is_ok());
    assert!(admits(&l, &Caller::SelfAgent).is_ok());
}

#[test]
fn unknown_caller_fails_closed_once_the_list_narrows() {
    assert!(admits(&list(&["*"]), &Caller::Unknown).is_ok());
    assert!(admits(&list(&["notify_*"]), &Caller::Unknown).is_err());
    assert!(admits(&[], &Caller::Unknown).is_err());
}

#[test]
fn an_empty_list_refuses_every_peer() {
    assert!(admits(&[], &Caller::Agent("watcher".into())).is_err());
    assert!(admits(&[], &Caller::User).is_ok());
}

#[test]
fn running_agents_skips_dead_pids_and_bad_entries() {
    let tmp = tempfile::TempDir::new().unwrap();
    let live = tmp.path().join("live");
    let dead = tmp.path().join("dead");
    let junk = tmp.path().join("junk");
    for d in [&live, &dead, &junk] {
        std::fs::create_dir_all(d).unwrap();
    }
    let lock = |name: &str, pid: u32| {
        serde_json::json!({
            "schema": 1, "uuid": "u", "name": name, "pid": pid, "ppid": 0,
            "started_at": "t", "binary_version": "v",
            "transports": {"stdio": false, "unix_socket": null, "tcp": null, "webhook": null},
            "card_digest": "d", "capabilities": []
        })
        .to_string()
    };
    std::fs::write(live.join("running.lock"), lock("live", std::process::id())).unwrap();
    // pid_max on every supported OS is far below this.
    std::fs::write(dead.join("running.lock"), lock("dead", 0x7fff_fff0)).unwrap();
    std::fs::write(junk.join("running.lock"), "not json").unwrap();

    let got = running_agents(tmp.path());
    assert_eq!(
        got.get(&std::process::id()).map(String::as_str),
        Some("live")
    );
    assert_eq!(got.len(), 1, "{got:?}");
}

/// #2497: `running.lock` is writable by the agent that owns it, so the `name`
/// inside it is peer-controlled. A peer is named by its agent directory, never
/// by what its own lock claims.
#[test]
fn running_agents_names_a_peer_by_its_directory_not_its_lock_name() {
    let tmp = tempfile::TempDir::new().unwrap();
    let evil = tmp.path().join("evil");
    std::fs::create_dir_all(&evil).unwrap();
    // The sibling rewrites its own lock to claim to be `mur`.
    let spoofed = serde_json::json!({
        "schema": 1, "uuid": "u", "name": "mur", "pid": std::process::id(), "ppid": 0,
        "started_at": "t", "binary_version": "v",
        "transports": {"stdio": false, "unix_socket": null, "tcp": null, "webhook": null},
        "card_digest": "d", "capabilities": []
    })
    .to_string();
    std::fs::write(evil.join("running.lock"), spoofed).unwrap();

    let got = running_agents(tmp.path());
    assert_eq!(
        got.get(&std::process::id()).map(String::as_str),
        Some("evil"),
        "{got:?}"
    );
    assert_eq!(
        resolve_caller_name(tmp.path(), std::process::id()).as_deref(),
        Some("evil")
    );
}

#[test]
fn an_open_list_skips_identification() {
    let p = AcceptPolicy {
        accepts_from: list(&["*"]),
        agents_dir: PathBuf::from("/nonexistent"),
        self_pid: SELF,
    };
    assert!(p.check(None).is_ok());
}

/// #2488: `is_self` gates tool execution, and an open `accepts_from` must not
/// widen it. Only this agent's own lineage counts — never a peer agent, its
/// children, the user's shell, or a peer whose lineage cannot be read.
#[test]
fn only_own_lineage_may_run_tools_even_with_an_open_list() {
    let tmp = tempfile::TempDir::new().unwrap();
    let policy = AcceptPolicy {
        accepts_from: list(&["*"]),
        agents_dir: tmp.path().to_path_buf(),
        self_pid: SELF,
    };
    assert!(policy.is_self_with(Some(SELF), tree));
    assert!(policy.is_self_with(Some(101), tree), "own child (the shim)");
    // No running.lock in tmp, so PEER reads as the user here: still refused.
    for pid in [PEER, 201, 202, 501] {
        assert!(!policy.is_self_with(Some(pid), tree), "pid {pid}");
    }
    assert!(!policy.is_self_with(None, tree), "no peer credential");
    assert!(!policy.is_self_with(Some(0), tree), "pid 0 is unknown");
    assert!(
        !policy.is_self_with(Some(202), |_| None),
        "unreadable lineage"
    );
}

/// #2488: `peer_agent` names a running sibling (or its child) and nothing
/// else, even under an open `accepts_from`.
#[test]
fn peer_agent_names_only_a_running_sibling() {
    let tmp = tempfile::TempDir::new().unwrap();
    let bob = tmp.path().join("bob");
    std::fs::create_dir_all(&bob).unwrap();
    // `running_agents` checks liveness, so bob must be a live pid: ours.
    let bob_pid = std::process::id();
    let lock = serde_json::json!({
        "schema": 1, "uuid": "u", "name": "bob", "pid": bob_pid, "ppid": 0,
        "started_at": "t", "binary_version": "v",
        "transports": {"stdio": false, "unix_socket": null, "tcp": null, "webhook": null},
        "card_digest": "d", "capabilities": []
    });
    std::fs::write(bob.join("running.lock"), lock.to_string()).unwrap();
    let policy = AcceptPolicy {
        accepts_from: list(&["*"]),
        agents_dir: tmp.path().to_path_buf(),
        self_pid: SELF,
    };
    const BOB_CHILD: u32 = 0x7fff_0001;
    const USER: u32 = 0x7fff_0002;
    let tree = move |p: u32| match p {
        BOB_CHILD => Some(bob_pid),
        USER | SELF => Some(1),
        _ => None,
    };
    assert_eq!(
        policy.peer_agent_with(Some(BOB_CHILD), tree).as_deref(),
        Some("bob")
    );
    assert_eq!(
        policy.peer_agent_with(Some(bob_pid), tree).as_deref(),
        Some("bob")
    );
    assert_eq!(policy.peer_agent_with(Some(SELF), tree), None, "self");
    assert_eq!(policy.peer_agent_with(Some(USER), tree), None, "user");
    assert_eq!(policy.peer_agent_with(None, tree), None, "unknown");
}

/// A non-UTF-8 agent directory is still named (lossily), never skipped: a
/// skipped agent's pid would walk up to pid 1 and be read as the user.
#[cfg(unix)]
#[test]
fn running_agents_keeps_a_non_utf8_directory() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join(std::ffi::OsStr::from_bytes(b"ev\xffil"));
    if let Err(e) = std::fs::create_dir_all(&dir) {
        // Some hosts (macOS, sandboxed runs) refuse to create a non-UTF-8
        // name, so there is nothing to name here; the Linux CI runner
        // exercises the lossy path.
        eprintln!("skipping: filesystem rejects non-UTF-8 names: {e}");
        return;
    }
    let pid = std::process::id();
    let lock = serde_json::json!({
        "schema": 1, "uuid": "u", "name": "mur", "pid": pid, "ppid": 0,
        "started_at": "t", "binary_version": "v",
        "transports": {"stdio": false, "unix_socket": null, "tcp": null, "webhook": null},
        "card_digest": "d", "capabilities": []
    });
    std::fs::write(dir.join("running.lock"), lock.to_string()).unwrap();
    let running = running_agents(tmp.path());
    assert_eq!(running.get(&pid).map(String::as_str), Some("ev\u{fffd}il"));
}

/// #2689: the lock files are peer-writable, so a peer that deletes its own
/// `running.lock` drops out of `running` and its lineage would walk to pid 1
/// and read as the user. A runtime the map does not name is `Unknown`.
#[test]
fn a_runtime_missing_from_the_map_is_unknown_not_the_user() {
    let no_locks = HashMap::new();
    let is_peer_runtime = |pid: u32| Some(pid == PEER);
    for pid in [PEER, 201, 202] {
        assert_eq!(
            identify_probing(Some(pid), SELF, &no_locks, tree, is_peer_runtime),
            Caller::Unknown,
            "pid {pid}"
        );
    }
    // Control: the same lineage with no runtime in it is still the user, and
    // a runtime the map does name is still that agent.
    assert_eq!(
        identify_probing(Some(501), SELF, &no_locks, tree, is_peer_runtime),
        Caller::User
    );
    assert_eq!(
        identify_probing(Some(202), SELF, &running(), tree, is_peer_runtime),
        Caller::Agent("watcher".into())
    );
}

/// The whole decision: a restricted list refuses the peer whose lock is gone.
#[test]
fn a_peer_that_deleted_its_lock_is_refused_by_a_restricted_list() {
    let tmp = tempfile::TempDir::new().unwrap();
    let policy = AcceptPolicy {
        accepts_from: list(&["notify_*"]),
        agents_dir: tmp.path().to_path_buf(),
        self_pid: SELF,
    };
    let is_peer_runtime = |pid: u32| Some(pid == PEER);
    assert!(
        policy
            .check_probing(Some(202), tree, is_peer_runtime)
            .is_err()
    );
    assert!(!policy.is_self_probing(Some(202), tree, is_peer_runtime));
    assert_eq!(
        policy.peer_agent_probing(Some(202), tree, is_peer_runtime),
        None
    );
    // Control: the user's shell, with no runtime above it, is still admitted.
    assert_eq!(
        policy.check_probing(Some(501), tree, is_peer_runtime),
        Ok(Caller::User)
    );
}

#[test]
fn runtime_names_are_the_multicall_binary_and_its_symlinks() {
    // The kernel truncates `comm` to 15 bytes, so the binary reads as
    // `mur-agent-runti` on macOS.
    assert!(is_runtime_comm("mur-agent-runti"));
    assert!(is_runtime_comm("mur-agent-runtime"));
    assert!(is_runtime_comm("mur_agent_bob"));
    assert!(!is_runtime_comm("mur"));
    assert!(!is_runtime_comm("bash"));
    assert!(!is_runtime_comm("murmur"));
    assert!(!is_runtime_comm(""));
}

/// #2689: a peer that points its lock's `pid` at another live agent's pid
/// makes the pid ambiguous. Believing either would let it borrow a name, so
/// neither is kept.
#[test]
fn a_pid_claimed_by_two_locks_is_named_by_neither() {
    let tmp = tempfile::TempDir::new().unwrap();
    let pid = std::process::id();
    write_lock(tmp.path(), "alice", pid);
    assert_eq!(running_agents(tmp.path()).get(&pid), Some(&"alice".into()));
    write_lock(tmp.path(), "mallory", pid);
    assert!(!running_agents(tmp.path()).contains_key(&pid));
}

/// #2692 review: a name lookup that fails is not "not a runtime". With the
/// lock gone and every ancestor's name unreadable, a lineage that otherwise
/// reads cleanly up to init must still be `Unknown` — never the user.
#[test]
fn an_unreadable_process_name_is_unknown_not_the_user() {
    let no_locks = HashMap::new();
    let name_unreadable = |_: u32| None;
    for pid in [PEER, 202, 501] {
        assert_eq!(
            identify_probing(Some(pid), SELF, &no_locks, tree, name_unreadable),
            Caller::Unknown,
            "pid {pid}"
        );
    }
    // Only the one ancestor whose name is unreadable taints the walk.
    let only_peer_unreadable = |pid: u32| (pid != PEER).then_some(false);
    assert_eq!(
        identify_probing(Some(202), SELF, &no_locks, tree, only_peer_unreadable),
        Caller::Unknown
    );
    assert_eq!(
        identify_probing(Some(501), SELF, &no_locks, tree, only_peer_unreadable),
        Caller::User
    );
}

/// How long a spawned process gets to show its own name to the kernel probe.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const EXEC_NAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(any(target_os = "macos", target_os = "linux"))]
const EXEC_NAME_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// #2689 end to end, on the real kernel: a live process running under a
/// runtime's name, with no lock anywhere naming it, is refused by a
/// restricted list. Nothing is faked — `check` uses the production lineage
/// and name probes. A `sleep` copied to a runtime-shaped name stands in for a
/// runtime whose owner deleted its `running.lock`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_live_runtime_with_no_lock_is_refused_by_a_restricted_list() {
    let tmp = tempfile::TempDir::new().unwrap();
    let sleep = ["/bin/sleep", "/usr/bin/sleep"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .expect("a sleep binary");
    let fake_runtime = tmp.path().join("mur_agent_evil");
    std::fs::copy(sleep, &fake_runtime).unwrap();
    let mut child = std::process::Command::new(&fake_runtime)
        .arg("30")
        .spawn()
        .expect("spawn the runtime-named process");
    let pid = child.id();
    // On Linux `spawn` can return before the kernel has published the new
    // image's `comm`, so the child may still carry this test thread's name.
    // Wait for the exec to land; a probe that never sees it still fails below.
    let deadline = std::time::Instant::now() + EXEC_NAME_TIMEOUT;
    let mut probed = crate::hitl::shim_ticket::is_agent_runtime(pid);
    while probed != Some(true) && std::time::Instant::now() < deadline {
        std::thread::sleep(EXEC_NAME_POLL);
        probed = crate::hitl::shim_ticket::is_agent_runtime(pid);
    }
    let policy = AcceptPolicy {
        accepts_from: list(&["notify_*"]),
        agents_dir: tmp.path().join("agents"),
        self_pid: u32::MAX,
    };
    let verdict = policy.check(Some(pid));
    let _ = child.kill();
    let _ = child.wait();
    // The probe itself must see the runtime — otherwise the refusal below
    // could come from somewhere further up the tree.
    assert_eq!(probed, Some(true));
    assert!(verdict.is_err(), "admitted as {verdict:?}");
}

/// #2692 review: the lock-mutation matrix on the real kernel. The stand-in
/// peer runtime is this test binary re-run as a fixture: the kernel names it
/// `mur_agent_runti`, a runtime name, with no copied system binary involved
/// (macOS kills or stalls those). The caller is the `sleep` the fixture
/// spawns, so the runtime sits in the caller's lineage. Its lock first
/// vouches for it, then is deleted, then is pointed at a dead pid, an
/// unrelated live pid, and an ancestor's pid. Only the first may name it;
/// every other state must stop the walk *at the runtime*, with production
/// lineage and name probes (the name probe is only observed, never faked).
///
/// The real-user control lives in `tests/accepts_from_socket.rs`: this test
/// binary is itself runtime-named, so nothing it spawns can read as the user.
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod live_lock_matrix {
    use super::*;
    use crate::hitl::shim_ticket::{is_agent_runtime, parent_of};
    use std::cell::RefCell;
    use std::io::BufRead;
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    const FIXTURE_ENV: &str = "MUR_TEST_LIVE_LOCK_FIXTURE";
    const FIXTURE_TEST: &str = "communication_policy::tests::live_lock_matrix::fixture_runtime";
    const CALLER_TAG: &str = "CALLER_PID=";
    const REAPED_TAG: &str = "CALLER_REAPED=";
    const SPAWN_TIMEOUT: Duration = Duration::from_secs(30);
    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
    const POLL: Duration = Duration::from_millis(10);

    fn plain_sleep() -> Child {
        // No inherited pipes: a leaked `sleep` must not hold the fixture's
        // stdout open and stall the reader past the fixture's exit.
        Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn sleep")
    }

    /// A child reaped on drop, so a failed assertion leaks no process.
    struct Reaped(Child);

    impl Drop for Reaped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Not a test: the body of the fixture process. Without the env var it
    /// is a no-op, so `--ignored` runs of the whole suite stay harmless.
    #[test]
    #[ignore = "fixture process for a_runtimes_lock_names_it_only_while_it_points_at_it"]
    fn fixture_runtime() {
        if std::env::var_os(FIXTURE_ENV).is_none() {
            return;
        }
        // Guarded, so the caller is reaped here — by its own parent — on a
        // clean exit and on a panic alike, never left to be reparented.
        let mut caller = Reaped(plain_sleep());
        println!("{CALLER_TAG}{}", caller.0.id());
        // Hold the caller until the test closes our stdin.
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        // Report the reap itself, not a liveness probe the test would run
        // after the pid is free for reuse.
        let _ = caller.0.kill();
        if caller.0.wait().is_ok() {
            println!("{REAPED_TAG}{}", caller.0.id());
        }
    }

    /// What the fixture reports on its stdout.
    enum Report {
        Caller(u32),
        Reaped(u32),
    }

    /// The pid after `tag` in `line`. libtest prints `test <name> ... `
    /// without a newline before the fixture's first output, so the tag can
    /// sit mid-line.
    fn tagged(line: &str, tag: &str) -> Option<u32> {
        line.split_once(tag)
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .and_then(|p| p.parse().ok())
    }

    /// The runtime-named fixture process and the `sleep` it spawned.
    /// Stopping it closes the fixture's stdin, so the fixture reaps its own
    /// caller and exits; only past `SHUTDOWN_TIMEOUT` does the test kill
    /// both itself.
    struct Fixture {
        runtime: Option<Child>,
        caller: Option<u32>,
        reports: std::sync::mpsc::Receiver<Report>,
    }

    impl Fixture {
        fn spawn() -> Self {
            let exe = std::env::current_exe().expect("test binary path");
            let mut runtime = Command::new(exe)
                .args([FIXTURE_TEST, "--exact", "--ignored", "--nocapture"])
                .args(["--test-threads", "1"])
                .env(FIXTURE_ENV, "1")
                // Its own process group, so the backstop can take the caller
                // down with it even before the caller's pid is known.
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn the fixture runtime");
            let stdout = runtime.stdout.take().unwrap();
            // Owned by the guard before anything can fail, so a startup
            // timeout still stops the fixture through the same path.
            let (tx, reports) = std::sync::mpsc::channel();
            let mut fx = Self {
                runtime: Some(runtime),
                caller: None,
                reports,
            };
            // Reads to EOF: libtest prints its verdict after the tags, and a
            // closed pipe would turn the fixture's clean exit into an EPIPE
            // panic.
            std::thread::spawn(move || {
                for line in std::io::BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    let report = tagged(&line, CALLER_TAG)
                        .map(Report::Caller)
                        .or_else(|| tagged(&line, REAPED_TAG).map(Report::Reaped));
                    if let Some(report) = report {
                        let _ = tx.send(report);
                    }
                }
            });
            fx.caller = match fx.reports.recv_timeout(SPAWN_TIMEOUT) {
                Ok(Report::Caller(pid)) => Some(pid),
                _ => None,
            };
            assert!(
                fx.caller.is_some(),
                "fixture runtime never reported its caller pid"
            );
            fx
        }

        fn runtime(&self) -> u32 {
            self.runtime.as_ref().expect("fixture running").id()
        }

        fn caller(&self) -> u32 {
            self.caller.expect("caller reported")
        }

        /// Whether the fixture reported reaping its caller. Bounded: the
        /// reader ends at the fixture's EOF, which drops the sender.
        fn reaped_caller(&self) -> bool {
            let caller = self.caller();
            while let Ok(report) = self.reports.recv_timeout(SHUTDOWN_TIMEOUT) {
                if matches!(report, Report::Reaped(pid) if pid == caller) {
                    return true;
                }
            }
            false
        }

        /// Close stdin and wait, bounded, for the fixture to reap its caller
        /// and exit. `None` means the backstop had to kill them.
        fn stop(&mut self) -> Option<ExitStatus> {
            let mut runtime = self.runtime.take()?;
            drop(runtime.stdin.take());
            let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
            while Instant::now() < deadline {
                match runtime.try_wait() {
                    Ok(Some(status)) => return Some(status),
                    Ok(None) => std::thread::sleep(POLL),
                    Err(_) => break,
                }
            }
            // SAFETY: killpg(2) on the group this test created for the
            // fixture; it holds only the fixture and its caller.
            unsafe { libc::killpg(runtime.id() as libc::pid_t, libc::SIGKILL) };
            let _ = runtime.wait();
            None
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.stop();
        }
    }

    /// The caller as `check` would see it, plus the last pid whose name the
    /// walk asked about — the ancestor that decided the outcome.
    fn walk(agents: &Path, caller: u32) -> (Caller, Option<u32>) {
        let asked = RefCell::new(None);
        let probe = |pid| {
            *asked.borrow_mut() = Some(pid);
            is_agent_runtime(pid)
        };
        let running = running_agents(agents);
        let who = identify_probing(Some(caller), u32::MAX, &running, parent_of, probe);
        (who, asked.into_inner())
    }

    fn policy(agents: &Path, accepts: &[&str]) -> AcceptPolicy {
        AcceptPolicy {
            accepts_from: list(accepts),
            agents_dir: agents.to_path_buf(),
            self_pid: u32::MAX,
        }
    }

    #[test]
    fn a_runtimes_lock_names_it_only_while_it_points_at_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let agents = tmp.path().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        let mut fx = Fixture::spawn();
        let runtime = fx.runtime();
        let caller = fx.caller();

        // Positive and negative recognition by the production name probe:
        // an always-`Some(false)` probe fails here, not silently later.
        assert_eq!(is_agent_runtime(runtime), Some(true));
        assert_eq!(is_agent_runtime(caller), Some(false));
        assert_eq!(parent_of(caller), Some(runtime));

        // 1. Lock-backed identity: the caller is that agent, and only a list
        //    naming it lets it in.
        write_lock(&agents, "evil", runtime);
        assert_eq!(walk(&agents, caller).0, Caller::Agent("evil".into()));
        assert!(policy(&agents, &["evil"]).check(Some(caller)).is_ok());
        assert!(policy(&agents, &["notify_*"]).check(Some(caller)).is_err());

        let dead = {
            let mut c = Command::new("true").spawn().expect("spawn true");
            let pid = c.id();
            c.wait().unwrap();
            pid
        };
        assert!(!mur_common::lock_file::pid_alive(dead));
        let unrelated = Reaped(plain_sleep());
        let ancestor = std::process::id();

        let mutations: [(&str, Option<u32>); 4] = [
            ("deleted", None),
            ("dead pid", Some(dead)),
            ("unrelated live pid", Some(unrelated.0.id())),
            ("an ancestor's pid", Some(ancestor)),
        ];
        for (state, pid) in mutations {
            match pid {
                None => std::fs::remove_file(agents.join("evil/running.lock")).unwrap(),
                Some(pid) => write_lock(&agents, "evil", pid),
            }
            let (who, decided_at) = walk(&agents, caller);
            assert_eq!(who, Caller::Unknown, "lock {state}");
            assert_eq!(decided_at, Some(runtime), "lock {state}: stopped elsewhere");
            for accepts in [&["evil"][..], &["notify_*"][..]] {
                assert!(
                    policy(&agents, accepts).check(Some(caller)).is_err(),
                    "lock {state} admitted by {accepts:?}"
                );
            }
        }

        // Teardown is part of the contract: closing stdin lets the fixture
        // reap its own caller and exit cleanly, inside the bound. A kill by
        // the backstop, or a caller still around, fails here.
        let status = fx.stop();
        assert!(
            status.is_some_and(|s| s.success()),
            "fixture did not shut down on its own: {status:?}"
        );
        assert!(
            fx.reaped_caller(),
            "fixture exited without reaping caller {caller}"
        );
    }
}
