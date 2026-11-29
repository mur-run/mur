# FreeBSD platform audit: `mur-agent-gui`

Part of the [FreeBSD platform compatibility audit](../freebsd-audit.md). Every row here is for a file under `mur-agent-gui/`.

| file | matched source | binary reachability | classification | required change | task |
|---|---|---|---|---|---|
| `mur-agent-gui/src-tauri/src/bootstrap.rs` | `p.join(if cfg!(windows) {` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/main.rs` | `// (kill, launchd shutdown, parent process death), make sure` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/main.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/main.rs` | `` // itself is `#[cfg(any(target_os = "macos", target_os = `` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/main.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/main.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/main.rs` | `#[cfg(target_os = "linux")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/main.rs` | `#[cfg(target_os = "windows")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/multimodal/decode.rs` | `d.join(if cfg!(windows) {` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/multimodal/heic.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/multimodal/heic.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/multimodal/heic.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/multimodal/heic.rs` | `#[cfg(not(target_os = "macos"))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/multimodal/ocr/mod.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/multimodal/ocr/mod.rs` | `#[cfg(not(target_os = "macos"))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/multimodal/ocr/platform.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/multimodal/ocr/platform.rs` | `#[cfg(not(target_os = "macos"))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/multimodal/ocr/tesseract.rs` | `#![cfg(not(target_os = "macos"))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/multimodal/ocr/vision.rs` | `#![cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/self_test.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/self_test.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/self_test.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/self_test.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/self_test.rs` | `#[cfg(not(target_os = "macos"))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/self_test.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/self_test.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/send/dock.rs` | `#![cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/send/mod.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/send/mod.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/send/mod.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/send/services.rs` | `#![cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/send/services_provider.rs` | `#![cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/sidecar.rs` | `if cfg!(target_os = "macos") {` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/sidecar.rs` | `} else if cfg!(target_os = "linux") {` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/sidecar.rs` | `if cfg!(target_os = "windows") {` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/sidecar.rs` | `if cfg!(target_os = "macos") {` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/test_harness.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/test_harness.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/voice/hotkey.rs` | `let mods = if cfg!(target_os = "macos") {` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/src/voice/stt/whisper.rs` | `` //! feature on `cfg(target_os = "macos")`); Linux/Windows fall back to `` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/multimodal_heic.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/multimodal_heic.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/multimodal_heic.rs` | `#[cfg(not(target_os = "macos"))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/multimodal_pipeline_image.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/multimodal_pipeline_image.rs` | `#[cfg(not(target_os = "macos"))]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/multimodal_pipeline_image.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/send_dock.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/send_dock.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/send_dock.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/send_dock.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/send_dock.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/send_dock.rs` | `#[cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/send_services.rs` | `` //! The whole channel is gated `#[cfg(target_os = "macos")]` because it `` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
| `mur-agent-gui/src-tauri/tests/send_services.rs` | `#![cfg(target_os = "macos")]` | not reachable (GUI-only crate) | `unsupported` | No release-binary change; FreeBSD GUI is outside this support scope. | Task 9 |
