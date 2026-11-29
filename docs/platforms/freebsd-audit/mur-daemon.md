# FreeBSD platform audit: `mur-daemon`

Part of the [FreeBSD platform compatibility audit](../freebsd-audit.md). Every row here is for a file under `mur-daemon/`.

| file | matched source | binary reachability | classification | required change | task |
|---|---|---|---|---|---|
| `mur-daemon/src/git_push_broker.rs` | `#[cfg(target_os = "linux")]` | not reachable yet (sweeper not started by `murmurd` until plan T12 part 2) | `portable` | Doctor flags an fs grant overlapping the broker dir; Linux CI compiles this branch. | T12 |
| `mur-daemon/src/git_push_broker.rs` | `#[cfg(not(target_os = "linux"))]` | not reachable yet (sweeper not started by `murmurd` until plan T12 part 2) | `portable` | No grant-overlap check off Linux (macOS SBPL denies the broker dir). FreeBSD takes this branch and has no SBPL equivalent: revisit when the sweeper is wired in. | T12 |
| `mur-daemon/src/reindex_requests/exec.rs` | `// Same process group as the daemon on purpose: launchd / systemd` | `murmurd` | `portable` | Comment only; no platform-specific code. The worker stays in the daemon's process group with `kill_on_drop`, the same on every OS. | Reindex T6 |
| `mur-daemon/tests/git_push_sweeper.rs` | `#[cfg(target_os = "linux")]` | test-only | `portable` | Keep compiling/running under the native FreeBSD workspace test lane. | T12 |
| `mur-daemon/tests/git_push_sweeper.rs` | `#[cfg(not(target_os = "linux"))]` | test-only | `portable` | Keep compiling/running under the native FreeBSD workspace test lane. | T12 |
