# FreeBSD platform audit: `mur-hub-gui`

Part of the [FreeBSD platform compatibility audit](../freebsd-audit.md). Every row here is for a file under `mur-hub-gui/`.

| file | matched source | binary reachability | classification | required change | task |
|---|---|---|---|---|---|
| `mur-hub-gui/src-tauri/src/chat_window.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/chat_window.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/chatgpt_subscription/app_server.rs` | `/// Hub's own PATH — launchd hands GUI apps a bare` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/chatgpt_subscription/process.rs` | `if cfg!(target_os = "macos") {` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/chatgpt_subscription/process.rs` | `} else if cfg!(target_os = "linux") {` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/chatgpt_subscription/process.rs` | `Some(dirs::config_dir()?.join("systemd/user/mur-model-gateway.service"))` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/chatgpt_subscription/process.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/chatgpt_subscription/process.rs` | `#[cfg(target_os = "linux")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/chatgpt_subscription/process.rs` | `#[cfg(not(any(target_os = "macos", target_os = "linux")))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/cli_tools.rs` | `/// app runs it, because launchd hands GUI apps a bare` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/companion_notify.rs` | `` //! A MUR agent cannot post a macOS notification. Its `osascript` is refused by `` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/companion_notify.rs` | `//! — a launchd-started agent has no bundle identity of its own to be granted.` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/detail_window.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/exec_busy.rs` | `#[cfg(all(test, target_os = "linux"))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/import_muragent.rs` | `#[cfg(target_os = "windows")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/import_muragent.rs` | `#[cfg(not(target_os = "windows"))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/lib.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/lib.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/commands.rs` | `#[cfg(not(target_os = "macos"))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/lib.rs` | `#[cfg(target_os = "windows")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/commands.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/macos_un.rs` | `#[cfg(all(target_os = "macos", feature = "macos-un-notifications"))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/macos_un.rs` | `#[cfg(not(all(target_os = "macos", feature = "macos-un-notifications")))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/mcp_skills.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/mcp_skills.rs` | `#[cfg(target_os = "windows")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/mcp_skills.rs` | `#[cfg(all(unix, not(target_os = "macos")))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/mlx_sidecar.rs` | `//! publishes its base URL via the shared file so launchd-managed agents can` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/onboarding/first_launch.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/onboarding/first_launch.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/onboarding/first_launch.rs` | `#[cfg(not(target_os = "macos"))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/onboarding/first_launch.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/onboarding/first_launch.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/panel/pos.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/panel/pos.rs` | `#[cfg(not(target_os = "macos"))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-hub-gui/src-tauri/src/panel/pos.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
