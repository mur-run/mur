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
    // `: cargo` counts as a build but compiles nothing. The mark is made only
    // if the server was up before the command, and a server that replaced it
    // later has a socket newer than the mark.
    let mark = d.path().join("mark");
    let command = format!(
        ": cargo; [ -S \"$SCCACHE_SERVER_UDS\" ] && touch '{}'; sleep 8",
        mark.display()
    );
    let out = tool
        .execute(serde_json::json!({ "command": command }))
        .await
        .unwrap();
    let up = std::os::unix::net::UnixStream::connect(&socket).is_ok();
    let made_at = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified());
    let (socket_at, mark_at) = (made_at(&socket), made_at(&mark));
    let _ = std::process::Command::new("sccache")
        .arg("--stop-server")
        .env("PATH", &path)
        .env("SCCACHE_SERVER_UDS", &socket)
        .output();
    assert!(up, "the server exited during the command: {}", out.text);
    let mark_at = mark_at.expect("no server before the command");
    assert!(socket_at.unwrap() <= mark_at, "the server was replaced");
}
