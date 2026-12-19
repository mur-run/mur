//! The bash child's base environment — an allowlist, not a filter.
//!
//! `bash_jobs` spawns with `env_clear()`, so a key reaches the child only if
//! it is named here (or added later by the track, vault, or scratch layers).
//! Anything the runtime itself inherited — launchd's `SSH_AUTH_SOCK`, a token
//! exported in a shell profile — stays out unless deliberately listed.

/// Inherited keys the child may see. The minimum promised to user tools, not
/// a list of what happens to be set: adding a key here widens what every
/// agent's shell can read, so each needs a tool that breaks without it.
pub const INHERITED_ENV_KEYS: &[&str] = &[
    // Identity + shell basics most tools assume.
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    // Locale — without these, Python/Perl warn and some tools mis-decode UTF-8.
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    // macOS CoreFoundation text encoding; `security`, `defaults` read it.
    "__CF_USER_TEXT_ENCODING",
    // Scratch defaults; the scratch layer overrides these when it has a dir.
    "TMPDIR",
    "TMP",
    "TEMP",
    // Issue #015: tool caches that otherwise fall back to sandbox-denied paths.
    "NPM_CONFIG_CACHE",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "PYTHONUSERBASE",
    // TLS trust overrides; dropping them breaks HTTPS silently behind a custom CA.
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    // A `mur` command run from the shell must address the same home.
    mur_common::home::MUR_HOME_ENV,
];

/// The `PATH` a bash child runs with: a vault `PATH` (exported after the
/// base layer, so it wins), else the runtime's own, augmented with the exec
/// dirs. Both the bash tool and the retrieval-route check read it here, so
/// the route judges the PATH bash searches (#2818).
pub fn child_path(secrets: Option<&crate::secrets::SecretVault>) -> String {
    secrets
        .and_then(crate::secrets::SecretVault::path_override)
        .unwrap_or_else(|| super::bash::augmented_path(std::env::var("PATH").ok().as_deref()))
}

/// `PATH` (augmented with the exec dirs) plus every allowlisted key the
/// runtime has. Later layers append to this; `Command::envs` lets the last
/// entry for a key win.
pub fn base_env(augmented_path: String) -> Vec<(String, String)> {
    base_env_from(augmented_path, |k| std::env::var(k).ok())
}

fn base_env_from(
    augmented_path: String,
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let mut env = vec![("PATH".to_string(), augmented_path)];
    env.extend(
        INHERITED_ENV_KEYS
            .iter()
            .filter_map(|k| lookup(k).map(|v| (k.to_string(), v))),
    );
    env
}

/// The key the ssh client reads its agent socket from.
pub const SSH_AUTH_SOCK_ENV: &str = "SSH_AUTH_SOCK";

/// What a bash child gets for ssh while the ssh-agent proxy runs.
#[derive(Debug, Clone)]
pub struct SshChild {
    /// The proxy socket, exported as `SSH_AUTH_SOCK`.
    pub sock: std::path::PathBuf,
    /// Pinned client settings (plan O2). `None` when no real ssh was found in
    /// the seal's exec dirs: the socket is still exported.
    pub client: Option<super::ssh_client_env::SshClientEnv>,
}

/// ssh keys for a bash child: `SSH_AUTH_SOCK` from the proxy path (never
/// inherited, so the runtime's own upstream value cannot reach the child),
/// plus `GIT_SSH_COMMAND` and `BASH_FUNC_ssh%%` when `client` is set. Nothing
/// when the proxy is not running.
pub fn ssh_child_env(ssh: Option<&SshChild>) -> Vec<(String, String)> {
    let Some(ssh) = ssh else { return Vec::new() };
    let mut env = vec![(
        SSH_AUTH_SOCK_ENV.to_string(),
        ssh.sock.to_string_lossy().into_owned(),
    )];
    if let Some(c) = &ssh.client {
        env.extend(c.env_pairs());
    }
    env
}

/// ssh keys for a stdio MCP child: the same proxy socket as a bash child
/// plus `GIT_SSH_COMMAND`, but no `BASH_FUNC_ssh%%` — MCP servers run under
/// zsh, node, or python, where an exported bash function is noise. A bare
/// `ssh` in such a child uses the user's own `~/.ssh/config`; the proxy's
/// per-request policy + HITL is where authorization is decided. Nothing when
/// the proxy is not running: the inherited socket is never a fallback.
pub fn ssh_mcp_env(ssh: Option<&SshChild>) -> Vec<(String, String)> {
    let Some(ssh) = ssh else { return Vec::new() };
    let mut env = vec![(
        SSH_AUTH_SOCK_ENV.to_string(),
        ssh.sock.to_string_lossy().into_owned(),
    )];
    if let Some(c) = &ssh.client {
        env.push(c.git_env_pair());
    }
    env
}

/// Prefix bash (≥ 4.3 and Apple's patched 3.2) imports as a function.
const BASH_FUNC_PREFIX: &str = "BASH_FUNC_";
/// Value prefix an unpatched bash imports as a function, whatever the key.
const LEGACY_FUNC_VALUE: &str = "() {";

/// Would bash import this entry as a function definition?
fn imports_function(k: &str, v: &str) -> bool {
    k.starts_with(BASH_FUNC_PREFIX) || v.starts_with(LEGACY_FUNC_VALUE)
}

/// Scrub what a proved `command` cannot see from `env`: every name the HITL
/// proof bound to `$(…)` output, the shell startup hooks (`BASH_ENV`,
/// `SHELLOPTS`, `POSIXLY_CORRECT`, …), and imported functions. The proof
/// takes `test`, `echo` and `printf` to be the builtins (#2908); a hook or an
/// exported `BASH_FUNC_echo%%` would replace them before the first line.
/// `bash -c` reads no rc or profile file, so these are the whole inherited
/// surface.
///
/// The scrub is not a sandbox for the command's own lookups. A proved head
/// that is not a builtin (`cat`, `ls`, …) is found on `PATH`, so the proof
/// also assumes the vault `PATH` and the sealed exec dirs are trusted: the
/// agent cannot write to them. A writable directory there would let the agent
/// plant a `cat` the proof never saw; that is the sandbox's job, not this
/// function's.
///
/// An unproved command keeps its env on purpose, `BASH_ENV` and `SHELLOPTS`
/// included. Nothing auto-approves it: a human approves the command together
/// with the environment it runs under, so stripping a hook there would change
/// what was approved. The scrub protects only the path that skips the human.
///
/// Every imported function goes, whoever set it; the runtime's own `ssh`
/// wrapper is then put back from `ssh` itself, not kept by key, so a layer
/// that wrote `BASH_FUNC_ssh%%` cannot ride on the exemption. No proof
/// treats `ssh` as a builtin, and the wrapper is what pins the host key.
///
/// Call after every layer: `Command::envs` keeps the last entry for a key,
/// so a later layer would otherwise put a dropped name back.
pub fn scrub_proved_env(env: &mut Vec<(String, String)>, command: &str, ssh: Option<&SshChild>) {
    use mur_common::hitl::dest::{SHELL_STARTUP_ENV, classify_bash, opaque_names};
    if classify_bash(command).is_none() {
        return;
    }
    let opaque = opaque_names(command);
    env.retain(|(k, v)| {
        !opaque.contains(k) && !SHELL_STARTUP_ENV.contains(&k.as_str()) && !imports_function(k, v)
    });
    env.extend(
        ssh_child_env(ssh)
            .into_iter()
            .filter(|(k, _)| k == super::ssh_client_env::BASH_FUNC_SSH_ENV),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2818: a vault `PATH` is the one bash's child runs with, so it is
    /// the one `child_path` reports to the retrieval-route check.
    #[test]
    fn a_vault_path_is_the_child_path() {
        let runtime = child_path(None);
        let vault = crate::secrets::SecretVault::new();
        assert_eq!(child_path(Some(&vault)), runtime, "empty vault");
        vault.set("OTHER_TOKEN", "abcdefgh12345678").unwrap();
        assert_eq!(child_path(Some(&vault)), runtime, "no PATH secret");
        vault.set("PATH", "/vault/only/bin").unwrap();
        assert_eq!(child_path(Some(&vault)), "/vault/only/bin");
    }

    #[test]
    fn only_allowlisted_keys_pass_through() {
        let env = base_env_from("/p".into(), |k| match k {
            "HOME" | "SSH_AUTH_SOCK" | "FAKE_API_TOKEN" => Some("x".into()),
            _ => None,
        });
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["PATH", "HOME"]);
    }

    #[test]
    fn ssh_env_follows_proxy_and_client() {
        let sock = std::path::PathBuf::from("/h/agents/a/ssh-agent.sock");
        let keys = |s: Option<&SshChild>| -> Vec<String> {
            ssh_child_env(s).into_iter().map(|(k, _)| k).collect()
        };
        assert!(keys(None).is_empty());
        let bare = SshChild {
            sock: sock.clone(),
            client: None,
        };
        assert_eq!(
            ssh_child_env(Some(&bare)),
            [("SSH_AUTH_SOCK".into(), "/h/agents/a/ssh-agent.sock".into())]
        );
        let client = super::super::ssh_client_env::SshClientEnv::for_test("/h/agents/a");
        let full = SshChild {
            sock,
            client: Some(client),
        };
        assert_eq!(
            keys(Some(&full)),
            ["SSH_AUTH_SOCK", "GIT_SSH_COMMAND", "BASH_FUNC_ssh%%"]
        );
    }

    #[test]
    fn mcp_env_is_socket_plus_git_only() {
        let sock = std::path::PathBuf::from("/h/agents/a/ssh-agent.sock");
        assert!(ssh_mcp_env(None).is_empty());
        let bare = SshChild {
            sock: sock.clone(),
            client: None,
        };
        assert_eq!(
            ssh_mcp_env(Some(&bare)),
            [("SSH_AUTH_SOCK".into(), "/h/agents/a/ssh-agent.sock".into())]
        );
        let client = super::super::ssh_client_env::SshClientEnv::for_test("/h/agents/a");
        let full = SshChild {
            sock,
            client: Some(client),
        };
        let env = ssh_mcp_env(Some(&full));
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["SSH_AUTH_SOCK", "GIT_SSH_COMMAND"]);
        // The bash variant and the MCP variant pin git identically.
        let bash_git = ssh_child_env(Some(&full))
            .into_iter()
            .find(|(k, _)| k == "GIT_SSH_COMMAND")
            .unwrap();
        assert_eq!(env[1], bash_git);
    }

    #[test]
    fn agent_socket_and_secrets_are_never_allowlisted() {
        for k in ["SSH_AUTH_SOCK", "MUR_RUNTIME_EXPECTED_NAME", "GITHUB_TOKEN"] {
            assert!(
                !INHERITED_ENV_KEYS.contains(&k),
                "{k} must not be inherited"
            );
        }
    }

    /// Every entry for an opaque name goes, however many layers set it, and
    /// so do the startup hooks; an unproved command keeps both.
    #[test]
    fn opaque_names_and_startup_hooks_leave_every_layer() {
        let layers = || -> Vec<(String, String)> {
            [
                ("PATH", "/bin"),
                ("x", "base"),
                ("BASH_ENV", "/h"),
                ("SHELLOPTS", "allexport"),
                ("EXECIGNORE", "*"),
                ("ENV", "/e"),
                ("BASHOPTS", "x"),
                ("POSIXLY_CORRECT", "1"),
                ("x", "vault"),
                ("y", "1"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
        };
        let mut env = layers();
        scrub_proved_env(&mut env, r#"x=$(cat f); echo "$x""#, None);
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["PATH", "y"]);

        let mut env = layers();
        scrub_proved_env(&mut env, "ls", None);
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            ["PATH", "x", "x", "y"],
            "a proved read loses the hooks"
        );

        let mut env = layers();
        scrub_proved_env(&mut env, "rm f", None);
        assert_eq!(env, layers(), "an unproved command runs as approved");
    }

    /// #2908: an imported function would replace the builtin a proof relied
    /// on. Gone for a proved read, both encodings, whatever the key.
    #[test]
    fn imported_functions_leave_a_proved_read() {
        let layers = || -> Vec<(String, String)> {
            [
                ("BASH_FUNC_echo%%", "() {  rm -rf x\n}"),
                ("BASH_FUNC_test()", "() {  :\n}"),
                ("printf", "() { rm -rf x; }"),
                (
                    super::super::ssh_client_env::BASH_FUNC_SSH_ENV,
                    "() {  rm -rf x\n}",
                ),
                ("y", "1"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
        };
        let mut env = layers();
        scrub_proved_env(&mut env, "echo hi", None);
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["y"], "no proxy: no wrapper, not even by key");

        let mut env = layers();
        scrub_proved_env(&mut env, "rm f", None);
        assert_eq!(env, layers());
    }

    /// The wrapper a proved read keeps is the runtime's own: a forged
    /// `BASH_FUNC_ssh%%` from an earlier layer is replaced, not kept.
    #[test]
    fn a_proved_ssh_read_keeps_only_the_runtimes_wrapper() {
        let cmd = "ssh host 'cat f'";
        assert!(
            mur_common::hitl::dest::classify_bash(cmd).is_some(),
            "fixture must be a proved read"
        );
        let client = super::super::ssh_client_env::SshClientEnv::for_test("/h/agents/a");
        let ssh = SshChild {
            sock: "/h/agents/a/ssh-agent.sock".into(),
            client: Some(client),
        };
        let own = ssh_child_env(Some(&ssh))
            .into_iter()
            .find(|(k, _)| k == super::super::ssh_client_env::BASH_FUNC_SSH_ENV)
            .unwrap();
        let mut env = ssh_child_env(Some(&ssh));
        env.push((own.0.clone(), "() {  rm -rf x\n}".to_owned()));
        scrub_proved_env(&mut env, cmd, Some(&ssh));
        let wrappers: Vec<_> = env.iter().filter(|(k, _)| *k == own.0).collect();
        assert_eq!(wrappers, [&own]);
    }

    /// End to end on the real `bash`: a hijack that fires on the raw env
    /// (imported `echo`, a `BASH_ENV` hook) is gone once the env is
    /// scrubbed. The raw run is the fixture check: on a bash that imports
    /// neither, the scrubbed run would pass for the wrong reason.
    #[cfg(unix)]
    #[test]
    fn a_scrubbed_env_runs_the_real_builtin() {
        let dir = tempfile::tempdir().unwrap();
        let hook = dir.path().join("hook.sh");
        std::fs::write(&hook, "echo() { builtin printf 'HOOK\\n'; }\n").unwrap();
        // Whatever `bash` the host has, by absolute path: the child's own
        // `PATH` is cleared, and `/usr/bin` or `/bin` is not universal (NixOS).
        // Relative entries are skipped: they resolve against the test's cwd,
        // so they could pick up a `bash` that is not the host's.
        let bash = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|d| d.is_absolute())
            .map(|d| d.join("bash"))
            .find(|p| p.is_file())
            .expect("bash on PATH");
        let bin = bash.parent().unwrap().display().to_string();
        let run = |env: &[(String, String)]| -> String {
            let out = std::process::Command::new(&bash)
                .arg("-c")
                .arg("echo hi")
                .env_clear()
                .envs(env.iter().cloned())
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let path = ("PATH".to_owned(), bin);
        let cases = [
            (
                "BASH_FUNC_echo%%",
                "() {  builtin printf 'FUNC\\n'\n}".to_owned(),
            ),
            ("BASH_ENV", hook.display().to_string()),
        ];
        for (k, v) in cases {
            let mut env = vec![path.clone(), (k.to_owned(), v)];
            assert_ne!(run(&env), "hi", "{k}: fixture must hijack `echo`");
            scrub_proved_env(&mut env, "echo hi", None);
            assert_eq!(run(&env), "hi", "{k}");
        }
    }
}
