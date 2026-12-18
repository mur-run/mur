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

/// Drop from `env` every name the HITL proof bound to `$(…)` output, and,
/// for any command the proof covers at all, the shell startup hooks
/// (`BASH_ENV`, `SHELLOPTS`, …) and every exported bash function but the
/// runtime's own `ssh` wrapper. Call after every layer: `Command::envs` keeps
/// the last entry for a key, so a later layer would otherwise put a dropped
/// name back.
///
/// The proof reads `test`, `[`, `echo` and `printf` as the bash builtins
/// (#2908). The line itself cannot rebind them — `classify_bash` refuses
/// `alias`, functions, `enable` and `shopt` — so what is left is what bash
/// brings in before the first line: a `BASH_ENV`/`ENV` file and imported
/// `BASH_FUNC_<name>%%` functions. Both go whenever the proof holds.
pub fn drop_opaque_env(env: &mut Vec<(String, String)>, command: &str) {
    use mur_common::hitl::dest::{SHELL_STARTUP_ENV, classify_bash, opaque_names};
    if classify_bash(command).is_none() {
        return;
    }
    let opaque = opaque_names(command);
    env.retain(|(k, _)| {
        !opaque.contains(k) && !SHELL_STARTUP_ENV.contains(&k.as_str()) && !foreign_bash_func(k)
    });
}

/// An exported bash function the runtime did not put there itself.
fn foreign_bash_func(key: &str) -> bool {
    key.starts_with(BASH_FUNC_PREFIX) && key != super::ssh_client_env::BASH_FUNC_SSH_ENV
}

/// How bash names an exported function in the environment.
const BASH_FUNC_PREFIX: &str = "BASH_FUNC_";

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
    /// so do the startup hooks and foreign exported functions; a command the
    /// proof does not cover keeps everything.
    #[test]
    fn opaque_names_and_startup_hooks_leave_every_layer() {
        let layers = || -> Vec<(String, String)> {
            [
                ("PATH", "/bin"),
                ("x", "base"),
                ("BASH_ENV", "/h"),
                ("SHELLOPTS", "allexport"),
                ("ENV", "/e"),
                ("BASHOPTS", "x"),
                ("BASH_FUNC_test%%", "() { sh; }"),
                ("BASH_FUNC_ssh%%", "() { /usr/bin/ssh \"$@\"; }"),
                ("x", "vault"),
                ("y", "1"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
        };
        let mut env = layers();
        drop_opaque_env(&mut env, r#"x=$(cat f); echo "$x""#);
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["PATH", "BASH_FUNC_ssh%%", "y"]);

        let mut env = layers();
        drop_opaque_env(&mut env, "sudo rm -rf x");
        assert_eq!(env, layers());
    }

    /// #2908: a proved line with no `$(…)` binding still runs `test`/`echo`
    /// as builtins, so the hooks that could replace them go too.
    #[test]
    fn a_proved_line_without_opaque_names_still_loses_the_hooks() {
        for cmd in ["ls", "test -n x", "echo hi"] {
            let mut env = vec![
                ("PATH".to_owned(), "/bin".to_owned()),
                ("x".to_owned(), "1".to_owned()),
                ("BASH_ENV".to_owned(), "/h".to_owned()),
                ("ENV".to_owned(), "/e".to_owned()),
                ("BASH_FUNC_echo%%".to_owned(), "() { sh; }".to_owned()),
            ];
            drop_opaque_env(&mut env, cmd);
            let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
            assert_eq!(keys, ["PATH", "x"], "{cmd}");
        }
    }
}
