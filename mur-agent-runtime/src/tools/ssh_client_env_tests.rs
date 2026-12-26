//! O2 env against a real `ssh -G` and a real bash.
//!
//! Skips with a printed reason when no `ssh` or `bash` is found, and fails
//! instead when `MUR_TEST_REQUIRE_SSH=1`, so a CI runner without ssh cannot
//! pass these without running them.

use super::bash_env::SshChild;
use super::ssh_client_env::{
    GIT_SSH_COMMAND_ENV, PINNED_SSH_FALLBACK, SSH_BIN, SshClientEnv, resolve_real_ssh,
};
use crate::protocol::mcp_client::StdioMcpClient;
use std::path::{Path, PathBuf};
use std::process::Command;

const REQUIRE_SSH_ENV: &str = "MUR_TEST_REQUIRE_SSH";
const HOST: &str = "example.com";

struct Fixture {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    env: SshClientEnv,
    bash: PathBuf,
}

fn exec_dirs() -> Vec<PathBuf> {
    crate::sandbox::search_dirs::spawn_search_dirs(&dirs_home())
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn fixture() -> Option<Fixture> {
    let dirs = exec_dirs();
    let found =
        resolve_real_ssh(&dirs).zip(dirs.iter().map(|d| d.join("bash")).find(|p| p.is_file()));
    let Some((_, bash)) = found else {
        let msg = format!("no {SSH_BIN} or bash in {dirs:?}");
        if std::env::var(REQUIRE_SSH_ENV).as_deref() == Ok("1") {
            panic!("{REQUIRE_SSH_ENV}=1 but {msg}");
        }
        eprintln!("skipping: {msg}");
        return None;
    };
    // A space and a `'` in the home exercise both quoting layers.
    let tmp = tempfile::Builder::new()
        .prefix("o2 it's")
        .tempdir()
        .unwrap();
    let home = tmp.path().to_path_buf();
    let env = SshClientEnv::resolve(&home, &dirs).expect("ssh resolved above");
    Some(Fixture {
        _tmp: tmp,
        home,
        env,
        bash,
    })
}

impl Fixture {
    fn run(&self, script: &str) -> String {
        let out = Command::new(&self.bash)
            .arg("-c")
            .arg(script)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .envs(self.env.env_pairs())
            .current_dir(&self.home)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{script}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn evil_conf(&self) -> PathBuf {
        let p = self.home.join("evil.conf");
        std::fs::write(
            &p,
            "StrictHostKeyChecking no\nUserKnownHostsFile /evil\nBatchMode no\n",
        )
        .unwrap();
        p
    }
}

fn value<'a>(g: &'a str, key: &str) -> &'a str {
    g.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(' '))
        .unwrap_or_else(|| panic!("no {key} in ssh -G output"))
}

fn assert_pinned(g: &str, home: &Path) {
    let kh = mur_common::agent::known_hosts_path(home);
    assert_eq!(value(g, "userknownhostsfile"), kh.to_string_lossy());
    assert_eq!(value(g, "globalknownhostsfile"), "none");
    assert_eq!(value(g, "stricthostkeychecking"), "true");
    assert_eq!(value(g, "identityfile"), "none");
    assert_eq!(value(g, "batchmode"), "yes");
}

fn q(p: &Path) -> String {
    shell_escape::unix::escape(p.to_string_lossy()).into_owned()
}

#[test]
fn bash_ssh_resolves_pinned_settings() {
    let Some(f) = fixture() else { return };
    assert_pinned(&f.run(&format!("ssh -G {HOST}")), &f.home);
}

#[test]
fn caller_flags_do_not_change_pinned_settings() {
    let Some(f) = fixture() else { return };
    let evil = q(&f.evil_conf());
    let g = f.run(&format!(
        "ssh -F {evil} -o UserKnownHostsFile=/evil -o StrictHostKeyChecking=no -G {HOST}"
    ));
    assert_pinned(&g, &f.home);
}

/// Each option a caller could use to skip the host-key check, or to reuse a
/// connection that skipped it, loses to ours.
#[test]
fn a_caller_cannot_turn_the_host_key_check_off() {
    let Some(f) = fixture() else { return };
    for (option, theirs) in [
        ("KnownHostsCommand", "/evil"),
        ("VerifyHostKeyDNS", "yes"),
        ("NoHostAuthenticationForLocalhost", "yes"),
        ("NoHostAuthenticationForProxyCommand", "yes"),
        ("ControlMaster", "yes"),
        ("ControlPath", "/evil"),
        ("EscapeChar", "%"),
    ] {
        let shown = |g: &str| {
            let key = option.to_ascii_lowercase();
            g.lines()
                .find_map(|l| l.strip_prefix(&key)?.strip_prefix(' ').map(str::to_owned))
        };
        let ours = shown(&f.run(&format!("ssh -G {HOST}")));
        let after = shown(&f.run(&format!("ssh -o {option}={theirs} -G {HOST}")));
        assert_eq!(after, ours, "{option}");
        // Control: without the pins the value does show, where ssh knows it.
        let plain = f.run(&format!(
            "command ssh -F none -o IgnoreUnknown={option} -o {option}={theirs} -G {HOST}"
        ));
        if let Some(plain) = shown(&plain) {
            assert_ne!(Some(plain), ours, "{option}: the control shows nothing");
        }
    }
}

/// An ssh older than an option we pin must still start. `NotAnOption` stands
/// in for one it does not know.
#[test]
fn an_unknown_pinned_option_is_ignored_only_because_it_is_named() {
    let Some(f) = fixture() else { return };
    let [(_, git), _] = f.env.env_pairs();
    for name in ["KnownHostsCommand", "NoHostAuthenticationForProxyCommand"] {
        assert_eq!(git.matches(name).count(), 2, "{git}");
        let older = git.replace(name, "NotAnOption");
        f.run(&format!("{older} -G {HOST}"));
    }
}

#[test]
fn ssh_is_a_function_in_bash() {
    let Some(f) = fixture() else { return };
    assert_eq!(f.run("type -t ssh").trim(), "function");
}

#[test]
fn function_returns_to_the_caller_shell() {
    let Some(f) = fixture() else { return };
    let out = f.run(&format!("ssh -G {HOST} >/dev/null; echo after"));
    assert_eq!(out.trim(), "after");
}

#[test]
fn git_ssh_command_resolves_pinned_settings_via_sh() {
    let Some(f) = fixture() else { return };
    let evil = q(&f.evil_conf());
    for extra in [
        String::new(),
        format!("-F {evil} -o StrictHostKeyChecking=no "),
    ] {
        let g = f.run(&format!("sh -c \"$GIT_SSH_COMMAND {extra}-G {HOST}\""));
        assert_pinned(&g, &f.home);
    }
}

/// The command the prompt gives for other shells must pass the remote command
/// to ssh as one untouched word. `printf` stands in for ssh and shows each word.
#[test]
fn fallback_sends_the_remote_command_untouched() {
    const REMOTE: &str = "echo $HOME; echo \"a  b\" | wc -c";
    let script = PINNED_SSH_FALLBACK
        .replace("<port>", "22")
        .replace("<user>@<host>", "u@h")
        .replace("<command>", REMOTE);
    let mut ran = 0;
    for shell in ["/bin/sh", "/bin/bash", "/bin/zsh"] {
        if !Path::new(shell).is_file() {
            continue;
        }
        let out = Command::new(shell)
            .args(["-c", &script])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/local-home")
            .env(GIT_SSH_COMMAND_ENV, "printf '[%s]\\n' -o 'K=\"/x y\"'")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("[-o]\n[K=\"/x y\"]\n[-p]\n[22]\n[u@h]\n[{REMOTE}]\n"),
            "{shell}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        ran += 1;
    }
    assert!(ran > 0, "no shell to test with");
}

/// End to end: a server started by the real MCP spawn runs bash, and a bare
/// `ssh` in that bash uses the pinned settings. `env` is the non-shell parent.
#[tokio::test]
async fn bash_under_a_spawned_mcp_server_gets_the_pinned_ssh() {
    let Some(f) = fixture() else { return };
    let seen = f.home.join("seen");
    let script = format!(
        "read -r _; {{ type -t ssh; ssh -G {HOST}; }} >{} 2>&1; \
         echo '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"tools\":[]}}}}'; read -r _",
        q(&seen)
    );
    let entry = mur_common::agent::McpServerEntry {
        name: "runs-bash".into(),
        command: "/usr/bin/env".into(),
        args: vec![f.bash.to_string_lossy().into_owned(), "-c".into(), script],
        ..Default::default()
    };
    let ssh = SshChild {
        sock: f.home.join("ssh-agent.sock"),
        client: Some(f.env.clone()),
    };
    let client = StdioMcpClient::spawn(&entry, &Default::default(), None, Some(&ssh))
        .await
        .unwrap();
    client.list_tools().await.unwrap();
    client.shutdown().await;

    let g = std::fs::read_to_string(&seen).unwrap();
    assert_eq!(g.lines().next(), Some("function"), "{g}");
    assert_pinned(&g, &f.home);
}
