# FreeBSD platform audit: `mur-trash`

Part of the [FreeBSD platform compatibility audit](../freebsd-audit.md). Every row here is for a file under `mur-trash/`.

| file | matched source | binary reachability | classification | required change | task |
|---|---|---|---|---|---|
| `mur-trash/src/publish.rs` | `#[cfg(any(target_os = "linux", target_os = "android"))]` | `mur` CLI, `mur-agent-runtime`, `murmurd` path | `portable` | No source change; Linux-only `renameat2` path. FreeBSD has no kernel no-replace rename; it takes the portable `claim_then_rename` fallback (hard-link / `create_dir` claim), covered by `publish_tests` on every Unix. | Task 6 |
| `mur-trash/src/publish.rs` | `#[cfg(target_os = "macos")]` | `mur` CLI, `mur-agent-runtime`, `murmurd` path | `portable` | No source change; macOS-only `renamex_np` path. FreeBSD has no kernel no-replace rename; it takes the portable `claim_then_rename` fallback (hard-link / `create_dir` claim), covered by `publish_tests` on every Unix. | Task 6 |
| `mur-trash/src/publish.rs` | `#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]` | `mur` CLI, `mur-agent-runtime`, `murmurd` path | `portable` | No source change; helper for the two native paths. FreeBSD has no kernel no-replace rename; it takes the portable `claim_then_rename` fallback (hard-link / `create_dir` claim), covered by `publish_tests` on every Unix. | Task 6 |
| `mur-trash/src/publish.rs` | `#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]` | `mur` CLI, `mur-agent-runtime`, `murmurd` path | `portable` | No source change; this is the FreeBSD path. FreeBSD has no kernel no-replace rename; it takes the portable `claim_then_rename` fallback (hard-link / `create_dir` claim), covered by `publish_tests` on every Unix. | Task 6 |
| `mur-trash/src/publish_tests.rs` | `#[cfg(any(target_os = "linux", target_os = "macos"))]` | test-only | `portable` | No source change; pins the kernel rename where one exists. FreeBSD runs the fallback tests. | Task 6 |
