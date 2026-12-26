//! `mur pty start/send/capture/wait/list/stop` through the real binary.
//! Tests skip where no PTY can be allocated (an agent sandbox without the
//! grant), except on CI, where `MUR_TEST_REQUIRE_SANDBOX=1` makes that fail.

use mur_common::hitl::tool_tier::pty::SEND_SEEN_ENV;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BUDGET: Duration = Duration::from_secs(20);
const TIMEOUT_EXIT: i32 = 124;

struct Env {
    tmp: TempDir,
}

impl Drop for Env {
    fn drop(&mut self) {
        // A failed assertion must not leave a holder behind.
        let open = self.run(&["list"]);
        for line in String::from_utf8_lossy(&open.stdout).lines() {
            let name = line.split('\t').next().unwrap_or_default();
            let _ = self.cmd(&["stop", name]).output();
        }
    }
}

impl Env {
    fn new() -> Option<Self> {
        if let Err(e) = mur_pty::open_local(24, 80) {
            assert!(
                std::env::var_os("MUR_TEST_REQUIRE_SANDBOX").is_none_or(|v| v != "1"),
                "no PTY can be allocated here: {e}"
            );
            eprintln!("skip: cannot allocate a PTY here: {e}");
            return None;
        }
        // Short: the socket path has to fit in `sun_path`.
        let tmp = tempfile::Builder::new()
            .prefix("p")
            .tempdir_in("/tmp")
            .unwrap();
        Some(Self { tmp })
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mur"));
        c.arg("pty")
            .args(args)
            .env("TMPDIR", self.tmp.path())
            .env("MUR_HOME", self.tmp.path().join("mur"))
            .env_remove(mur_pty::BROKER_FD_ENV)
            .env_remove(mur_pty::LIFELINE_FD_ENV)
            .env_remove(SEND_SEEN_ENV)
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(o.status.success(), "{args:?}: {o:?}");
        String::from_utf8(o.stdout).unwrap()
    }

    /// Start `cmd` in a session called `s`, and return its full name.
    fn start(&self, cmd: &[&str]) -> String {
        started(&self.ok(&[&["start", "s", "--cols", "250", "--"], cmd].concat()))
    }

    /// Type `keys`, and return the session's name from then on.
    fn send(&self, name: &str, keys: &[&str]) -> String {
        let said = self.ok(&[&["send", name], keys].concat());
        match said.split_once(" is now ") {
            None => name.to_owned(),
            Some((old, rest)) => {
                assert_eq!(old, name);
                rest.split(' ').next().unwrap().to_owned()
            }
        }
    }

    /// Run a command that must fail, and return what it says.
    fn fails(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(!o.status.success(), "{args:?}: {o:?}");
        String::from_utf8(o.stderr).unwrap()
    }

    /// An executable shell script at `<tmp>/<name>`.
    fn script(&self, name: &str, body: &str) -> String {
        let path = self.tmp.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_str().unwrap().to_owned()
    }

    /// Names in the session dir that end in `ext`.
    fn files(&self, ext: &str) -> Vec<String> {
        std::fs::read_dir(self.file(""))
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .filter(|f| f.ends_with(ext))
            .collect()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.tmp.path().join(mur_pty::SESSION_DIR).join(name)
    }
}

fn started(said: &str) -> String {
    said.trim().strip_prefix("started ").unwrap().to_owned()
}

/// Run `cmd` as an agent's child: it inherits the read end of a lifeline.
/// The session ends when the returned writer is dropped.
fn in_agent(cmd: &mut Command) -> (Output, std::io::PipeWriter) {
    let (read, write) = std::io::pipe().unwrap();
    let fd = read.as_raw_fd();
    cmd.env(mur_pty::LIFELINE_FD_ENV, fd.to_string());
    // SAFETY: fcntl only, on the child's fd table.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    (cmd.output().unwrap(), write)
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < BUDGET, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_session_is_driven_across_separate_commands() {
    let Some(e) = Env::new() else { return };
    let s = &e.start(&["sh"]);
    assert!(e.ok(&["list"]).starts_with(&format!("{s}\trunning\tsh")));
    // The answer is computed, so the echoed command cannot satisfy the wait.
    assert_eq!(&e.send(s, &["echo n=$((40+2)); tty", "Enter"]), s);
    e.ok(&["wait", s, "--for", "^n=42$"]);
    e.ok(&["wait", s, "--for", "^/dev/"]);
    assert!(e.ok(&["capture", s]).contains("n=42"));
    assert!(e.ok(&["capture", s, "--raw"]).contains("n=42\r\n"));

    // C-c reaches the foreground job, and the shell survives it.
    e.send(s, &["sleep 1000", "Enter"]);
    assert_eq!(&e.send(s, &["C-c"]), s);
    e.send(s, &["echo m=$((50+1))", "Enter"]);
    e.ok(&["wait", s, "--for", "^m=51$"]);

    e.ok(&["stop", s]);
    assert_eq!(e.ok(&["list"]), "");
    assert!(e.files(".sock").is_empty() && e.files(".token").is_empty());
    assert_eq!(
        e.files(".lock"),
        [format!("{s}.lock")],
        "the name stays taken"
    );
}

#[test]
fn every_start_gives_a_new_name_and_only_the_full_one_works() {
    let Some(e) = Env::new() else { return };
    let (a, b) = (e.start(&["sh"]), e.start(&["sh"]));
    assert_ne!(a, b);
    for name in [&a, &b] {
        // `l`: not started with ssh.
        assert!(
            name.starts_with("s-l") && name.len() == "s-l".len() + 8,
            "{name}"
        );
    }
    let why = e.fails(&["capture", "s"]);
    assert!(why.contains(&a) && why.contains(&b), "{why}");

    // 21 bytes leave room for everything MUR adds.
    let longest = "n".repeat(21);
    let full = started(&e.ok(&["start", &longest, "--", "sh"]));
    e.ok(&["capture", &full]);
    assert!(
        e.fails(&["start", &"n".repeat(22), "--", "sh"])
            .contains("21")
    );
}

#[test]
fn input_that_may_change_the_user_moves_the_session_to_a_new_name() {
    let Some(e) = Env::new() else { return };
    // `cat` only echoes, so nothing here runs.
    let old = e.start(&["cat"]);
    let said = e.ok(&["send", &old, "sudo -i", "Enter"]);
    assert!(
        said.contains("this input can change its user or host"),
        "{said}"
    );
    let new = said.split(' ').nth(3).unwrap();
    assert!(new.starts_with("s-lx"), "{said}");
    e.ok(&["wait", new, "--for", "^sudo -i\\n(.*\\n)*sudo -i"]);

    // The old name is closed, types nothing, and leads to the new one.
    let why = e.fails(&["send", &old, "typed-late", "Enter"]);
    assert!(why.contains("is not open") && why.contains(new), "{why}");
    assert!(!e.file(&format!("{old}.sock")).exists());
    assert!(!e.file(&format!("{old}.token")).exists());

    // Plain input keeps the name; `exit` may lead back to the first user.
    assert_eq!(e.send(new, &["echo 你好", "Enter"]), new);
    let next = e.send(new, &["exit", "Enter"]);
    assert_ne!(next, new);
    e.ok(&["wait", &next, "--for", "^exit"]);
    assert!(!e.ok(&["capture", &next]).contains("typed-late"));
}

#[test]
fn input_that_moves_the_name_is_not_typed_when_it_cannot_move() {
    let Some(e) = Env::new() else { return };
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skip: root can write to a read-only directory");
        return;
    }
    let s = &e.start(&["cat"]);
    let mode = |m| std::fs::set_permissions(e.file(""), std::fs::Permissions::from_mode(m));
    mode(0o500).unwrap();
    let o = e.run(&["send", s, "sudo -i", "Enter"]);
    mode(0o700).unwrap();
    assert!(!o.status.success(), "{o:?}");
    assert_eq!(&e.send(s, &["still here", "Enter"]), s);
    e.ok(&["wait", s, "--for", "still here"]);
    assert!(!e.ok(&["capture", s]).contains("sudo"));
}

#[test]
fn a_program_that_stops_reading_keeps_its_name() {
    let Some(e) = Env::new() else { return };
    let s = &e.start(&["sh", "-c", "stty raw -echo; echo ready; exec sleep 1000"]);
    e.ok(&["wait", s, "--for", "ready"]);
    // More than any terminal buffers, so the first one never finishes.
    let block = "a".repeat(100_000);
    let refused = (0..40).any(|_| !e.run(&["send", s, &block, "Enter"]).status.success());
    assert!(refused, "the queue never filled");
    assert!(
        e.fails(&["send", s, "sudo -i", "Enter"])
            .contains("not reading")
    );
    let listed = e.run(&["list"]);
    assert!(listed.stdout.starts_with(s.as_bytes()), "{listed:?}");
    assert_eq!(e.files(".sock"), [format!("{s}.sock")]);
    assert_eq!(e.files(".token"), [format!("{s}.token")]);
}

#[test]
fn a_request_for_another_name_is_refused() {
    let Some(e) = Env::new() else { return };
    let s = &e.start(&["cat"]);
    let other = "s-l00000000";
    let swap = |from: &str, to: &str| {
        for ext in ["sock", "token"] {
            let file = |name: &str| e.file(&format!("{name}.{ext}"));
            std::fs::rename(file(from), file(to)).unwrap();
        }
    };
    swap(s, other);
    let why = e.fails(&["send", other, "x", "Enter"]);
    swap(other, s);
    assert!(why.contains("refused"), "{why}");
    e.ok(&["capture", s]);
}

#[test]
fn wait_tells_a_timeout_from_an_exit() {
    let Some(e) = Env::new() else { return };
    let s = &e.start(&["sh", "-c", "read x; exit 7"]);
    let o = e.run(&["wait", s, "--for", "never", "--timeout", "1s"]);
    assert_eq!(o.status.code(), Some(TIMEOUT_EXIT), "{o:?}");
    e.send(s, &["Enter"]);
    let o = e.run(&["wait", s, "--for", "never"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("status 7"));
    // Still readable after the exit, but no longer typeable.
    assert!(e.ok(&["list"]).contains("exited 7"));
    assert!(e.fails(&["send", s, "x", "Enter"]).contains("status 7"));
}

#[test]
fn a_program_that_cannot_start_is_reported_and_leaves_no_session() {
    let Some(e) = Env::new() else { return };
    let why = e.fails(&["start", "s", "--", "/nonexistent/program"]);
    assert!(why.contains("/nonexistent/program"), "{why}");
    assert!(e.files(".sock").is_empty() && e.files(".token").is_empty());
}

#[test]
fn a_request_without_the_token_is_refused() {
    let Some(e) = Env::new() else { return };
    let s = &e.start(&["sh"]);
    let (sock, token) = (format!("{s}.sock"), format!("{s}.token"));
    let mode = |f: &str| std::fs::metadata(e.file(f)).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&token), mode("")), (0o600, 0o700));

    let ask = |token: &str| {
        let mut sock = UnixStream::connect(e.file(&sock)).unwrap();
        write!(sock, r#"{{"name":"{s}","token":"{token}","op":"stop"}}"#).unwrap();
        sock.shutdown(std::net::Shutdown::Write).unwrap();
        let mut out = String::new();
        sock.read_to_string(&mut out).unwrap();
        out
    };
    let token = std::fs::read_to_string(e.file(&token)).unwrap();
    let near = format!("{}{}", &token[1..], &token[..1]);
    for bad in ["", "x", &token[1..], &near] {
        if bad != token {
            assert!(ask(bad).contains("refused"));
        }
    }
    assert!(e.ok(&["list"]).contains("running"), "a refused stop ran");
    // Control: the same bytes with the real token do work.
    assert!(!ask(&token).contains("refused"));
    until("stop", || e.files(".sock").is_empty());
}

/// The agent going away closes its lifeline; the program, a job it put in
/// its own process group, and the session's files must all go with it.
#[test]
fn a_session_ends_when_its_lifeline_closes() {
    let Some(e) = Env::new() else { return };
    // Wide, so the typed line is not wrapped in the middle of a match.
    let (o, write) = in_agent(&mut e.cmd(&["start", "s", "--cols", "250", "--", "sh"]));
    assert!(o.status.success(), "{o:?}");
    let s = started(&String::from_utf8(o.stdout).unwrap());
    // `set -m` gives the job its own group; `trap` makes it ignore SIGHUP.
    let pids = e.tmp.path().join("pids");
    let line = format!(
        "set -m; (trap '' HUP; sleep 1000) & echo $$ $! > {}",
        pids.display()
    );
    // `$!` has a `!` in it, so the session gets a new name here.
    let s = e.send(&s, &[&line, "Enter", "fg", "Enter"]);
    let mut found = Vec::new();
    until("pids", || {
        let text = std::fs::read_to_string(&pids).unwrap_or_default();
        found = text
            .split_whitespace()
            .filter_map(|p| p.parse().ok())
            .collect();
        found.len() == 2
    });
    assert!(found.iter().all(|p| alive(*p)) && !e.files(".sock").is_empty());
    // `fg` needs a moment to make the job the foreground one.
    e.ok(&[
        "wait",
        &s,
        "--for",
        "sleep 1000[^\\n]*\\n(.*\\n)*.*sleep 1000",
    ]);

    drop(write);
    until("the session to end", || {
        found.iter().all(|p| !alive(*p)) && e.files(".sock").is_empty()
    });
    assert!(e.files(".token").is_empty());
}

#[test]
fn a_lifeline_that_did_not_reach_us_is_an_error() {
    let Some(e) = Env::new() else { return };
    let o = e
        .cmd(&["start", "s", "--", "sh"])
        .env(mur_pty::LIFELINE_FD_ENV, "250")
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("outlive"));
}

#[test]
fn a_killed_holder_is_not_listed_and_does_not_block_a_new_session() {
    let Some(e) = Env::new() else { return };
    let s = &e.start(&["sh", "-c", "echo ppid=$PPID; read x"]);
    e.ok(&["wait", s, "--for", "ppid=\\d+"]);
    let text = e.ok(&["capture", s]);
    let holder: i32 = text.trim().strip_prefix("ppid=").unwrap().parse().unwrap();
    // SAFETY: the holder this test started.
    assert_eq!(unsafe { libc::kill(holder, libc::SIGKILL) }, 0);
    until("the holder to die", || !alive(holder));
    assert_eq!(e.ok(&["list"]), "");
    e.start(&["sh"]);
    assert!(e.ok(&["list"]).contains("running"));
}

#[test]
fn bad_names_and_sizes_never_reach_the_filesystem() {
    let Some(e) = Env::new() else { return };
    for name in ["../x", "a/b", "", "a.b", &"n".repeat(33)] {
        e.fails(&["start", name, "--", "sh"]);
    }
    for size in [["--cols", "39"], ["--rows", "4"]] {
        let why = e.fails(&["start", "s", size[0], size[1], "--", "sh"]);
        assert!(why.contains("40 columns and 5 rows"), "{why}");
    }
    assert!(!e.file("").exists());
}

/// In an agent `ssh` is the pinned one or nothing. A `.env` file must not
/// supply the pins, nor reach the program in the terminal.
#[test]
fn ssh_in_an_agent_runs_only_with_the_pins_the_runtime_gave() {
    let Some(e) = Env::new() else { return };
    let home = e.tmp.path().join("mur");
    let line = |ssh: &str, known_hosts: PathBuf| {
        let pins = mur_common::pinned_ssh::pinned_args(&known_hosts).unwrap();
        shell_words::join(std::iter::once(ssh).chain(pins.iter().map(String::as_str)))
    };
    let known_hosts = mur_common::agent::known_hosts_path(&home.join("agents/bot"));
    let ours = line("/usr/bin/ssh", known_hosts.clone());
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join(".env"),
        format!("GIT_SSH_COMMAND=\"{ours}\"\nLEAK=1\n"),
    )
    .unwrap();

    // `-G` prints the settings ssh would use, and connects to nothing.
    let start = ["start", "s", "--rows", "200", "--", "ssh", "-G", "u@h"];
    let refused = |cmd: &mut Command| {
        let (o, _w) = in_agent(cmd);
        assert!(!o.status.success(), "{o:?}");
        String::from_utf8_lossy(&o.stderr).into_owned()
    };
    let why = refused(e.cmd(&start).env_remove("GIT_SSH_COMMAND"));
    assert!(why.contains("no approved ssh setup"), "{why}");
    let own_ssh = e.script("ssh", "echo mine");
    for bad in [
        line(&own_ssh, known_hosts),
        line("/usr/bin/ssh", e.tmp.path().join("known_hosts")),
    ] {
        let why = refused(e.cmd(&start).env("GIT_SSH_COMMAND", &bad));
        assert!(why.contains("not the ssh setup MUR gave"), "{why}");
    }

    if std::path::Path::new("/usr/bin/ssh").exists() {
        let (o, _w) = in_agent(e.cmd(&start).env("GIT_SSH_COMMAND", &ours));
        assert!(o.status.success(), "{o:?}");
        let s = started(&String::from_utf8(o.stdout).unwrap());
        e.ok(&["wait", &s, "--for", "userknownhostsfile .*agents/bot/ssh"]);
        let screen = e.ok(&["capture", &s]);
        assert!(screen.contains("user u"), "{screen}");
    }

    let (o, _w) = in_agent(&mut e.cmd(&["start", "s", "--", "sh", "-c", "echo leak=[$LEAK]; cat"]));
    assert!(o.status.success(), "{o:?}");
    let s = started(&String::from_utf8(o.stdout).unwrap());
    e.ok(&["wait", &s, "--for", r"leak=\[\]"]);
}

/// A `send` the runtime did not recognise fails instead of running unasked.
#[test]
fn a_send_in_an_agent_needs_the_gate_to_have_seen_it() {
    let Some(e) = Env::new() else { return };
    let mut start = e.cmd(&[
        "start",
        "s",
        "--",
        "sh",
        "-c",
        "echo seen=[$MUR_PTY_SEND_SEEN]; cat",
    ]);
    let (o, _w) = in_agent(start.env(SEND_SEEN_ENV, "1"));
    assert!(o.status.success(), "{o:?}");
    let s = started(&String::from_utf8(o.stdout).unwrap());
    // Not passed on to the program, which could otherwise send by itself.
    e.ok(&["wait", &s, "--for", r"seen=\[\]"]);

    let (o, _w2) = in_agent(&mut e.cmd(&["send", &s, "hidden", "Enter"]));
    assert!(!o.status.success());
    let why = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(why.contains("Nothing was typed"), "{why}");

    let mut send = e.cmd(&["send", &s, "plain", "Enter"]);
    let (o, _w3) = in_agent(send.env(SEND_SEEN_ENV, "1"));
    assert!(o.status.success(), "{o:?}");
    e.ok(&["wait", &s, "--for", "plain"]);
    assert!(!e.ok(&["capture", &s]).contains("hidden"));
}

#[test]
fn only_the_user_may_answer_a_question_about_a_host() {
    let Some(e) = Env::new() else { return };
    let ssh = e.script(
        "ssh",
        "printf 'Are you sure you want to continue connecting (yes/no/[fingerprint])? '\n\
         (sleep 1; echo; echo later) &\nread x\necho \"got=$x.\"",
    );
    let s = e.start(&["sh"]);
    let s = &e.send(&s, &[&ssh, "Space", "h", "Enter"]);
    e.ok(&["wait", s, "--for", "continue connecting"]);
    assert!(
        e.fails(&["send", s, "yes", "Enter"])
            .contains("trust a host")
    );
    // Still refused once other output has moved the cursor away.
    e.ok(&["wait", s, "--for", "^later"]);
    assert!(
        e.fails(&["send", s, "yes", "Enter"])
            .contains("trust a host")
    );
    e.ok(&["send", s, "C-c"]);
    until("the shell to answer again", || {
        e.run(&["send", s, "echo n=$((40+2))", "Enter"])
            .status
            .success()
    });
    e.ok(&["wait", s, "--for", "^n=42$"]);
    assert!(!e.ok(&["capture", s]).contains("got="));
}

#[test]
fn only_the_user_may_type_a_password() {
    let Some(e) = Env::new() else { return };
    for echo in ["echo", "-echo"] {
        let ask = format!("stty {echo}; printf '[sudo] password for x: '; read p; echo got=$p.");
        let s = &e.start(&["sh", "-c", &ask]);
        e.ok(&["wait", s, "--for", "password for x: "]);
        assert!(
            e.fails(&["send", s, "hunter2", "Enter"])
                .contains("password or code")
        );
        assert!(!e.ok(&["capture", s]).contains("got="));
        e.ok(&["send", s, "C-c"]);
        until("C-c", || e.ok(&["list"]).contains(&format!("{s}\texited")));
    }
}
