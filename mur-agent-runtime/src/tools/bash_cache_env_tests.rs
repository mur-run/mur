//! #1860: build-tool cache defaults reach the bash child. Lives under `tools/`
//! because only `tools/` may call `ToolExecutor::execute` directly.

use super::bash::BashTool;
use crate::tools::ToolExecutor;

/// #1860, end to end through the real bash tool: with a scratch dir and
/// nothing preset, the child sees the cache defaults.
#[cfg(unix)]
#[tokio::test]
async fn a_bash_child_gets_the_cache_defaults_from_the_scratch_dir() {
    // Held for the whole test: the child inherits this process's environment,
    // so a stray SCCACHE_* from the host would turn "default" into "preset".
    let _env = mur_common::test_env::EnvGuard::unset([
        "SCCACHE_DIR",
        "SCCACHE_SERVER_PORT",
        "SCCACHE_SERVER_UDS",
        "ORT_CACHE_DIR",
    ]);
    let d = tempfile::tempdir().unwrap();
    let base = std::env::temp_dir();
    let tool = BashTool::new(base.clone(), crate::tools::fs_policy::SessionCwd::new(base))
        .with_scratch_dir(Some(d.path().to_path_buf()));
    let out = tool
        .execute(serde_json::json!({
            "command": "printf '%s|%s|%s' \"$SCCACHE_DIR\" \"$SCCACHE_SERVER_UDS\" \"$ORT_CACHE_DIR\""
        }))
        .await
        .unwrap();
    let v = d.path().display();
    assert_eq!(
        out.text.trim(),
        format!("{v}/sccache|{v}/sccache.sock|{v}/ort-cache")
    );
}

/// #3353, end to end through the real bash tool: one sccache server is up
/// from before a build command until it ends, past the idle timeout.
#[cfg(unix)]
#[tokio::test]
async fn a_build_command_runs_with_one_server_up_all_the_time() {
    use std::os::unix::fs::MetadataExt;
    let path = super::bash_env::child_path(None);
    if !std::env::split_paths(&path).any(|d| d.join("sccache").is_file()) {
        eprintln!("sccache not on PATH; skipping");
        return;
    }
    let _env = mur_common::test_env::EnvGuard::unset([
        "SCCACHE_DIR",
        "SCCACHE_SERVER_PORT",
        "SCCACHE_SERVER_UDS",
    ]);
    let d = tempfile::tempdir().unwrap();
    let socket = d.path().join("sccache.sock");
    let vault = std::sync::Arc::new(crate::secrets::SecretVault::new());
    // 4 seconds; the zeros keep the vault from refusing a short value.
    vault.set("SCCACHE_IDLE_TIMEOUT", "0000000004").unwrap();
    let base = std::env::temp_dir();
    let tool = BashTool::new(base.clone(), crate::tools::fs_policy::SessionCwd::new(base))
        .with_scratch_dir(Some(d.path().to_path_buf()))
        .with_secrets(vault);
    // `: cargo` counts as a build but compiles nothing. `ls -i` runs first, so
    // it fails unless the server was up before the command.
    let out = tool
        .execute(serde_json::json!({
            "command": ": cargo; ls -i \"$SCCACHE_SERVER_UDS\"; sleep 8"
        }))
        .await
        .unwrap();
    let up = std::os::unix::net::UnixStream::connect(&socket).is_ok();
    let inode = std::fs::metadata(&socket).map(|m| m.ino());
    let _ = std::process::Command::new("sccache")
        .arg("--stop-server")
        .env("PATH", &path)
        .env("SCCACHE_SERVER_UDS", &socket)
        .output();
    assert!(up, "the server exited during the command: {}", out.text);
    let at_start = out.text.split_whitespace().next().unwrap_or_default();
    assert_eq!(at_start, inode.unwrap().to_string(), "{}", out.text);
}
