# FreeBSD platform audit: `mur-git-broker`

Part of the [FreeBSD platform compatibility audit](../freebsd-audit.md). Every row here is for a file under `mur-git-broker/`.

| file | matched source | binary reachability | classification | required change | task |
|---|---|---|---|---|---|
| `mur-git-broker/src/constants.rs` | `#[cfg(target_os = "linux")]` | not reachable yet (crate not wired into a release binary) | `portable` | Linux-only `RLIMIT_AS` constant; non-Linux (incl. FreeBSD) skips the address-space cap and keeps the CPU cap. Revisit when the crate is wired in. | Task 6 |
| `mur-git-broker/src/import.rs` | `#[cfg(target_os = "linux")]` | not reachable yet (crate not wired into a release binary) | `portable` | Sets `RLIMIT_AS` plus CPU in `pre_exec`; Linux CI compiles this branch. | Task 6 |
| `mur-git-broker/src/import.rs` | `#[cfg(not(target_os = "linux"))]` | not reachable yet (crate not wired into a release binary) | `portable` | CPU cap only (Darwin returns EINVAL for `RLIMIT_AS`); FreeBSD takes this branch. | Task 6 |
| `mur-git-broker/src/credential_source.rs` | `#[cfg(any(target_os = "linux", target_os = "android"))]` | not reachable yet (crate not wired into a release binary) | `portable` | Reads the open descriptor's real path from `/proc/self/fd`; Linux CI compiles this branch. | Task 6 |
| `mur-git-broker/src/credential_source.rs` | `#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]` | not reachable yet (crate not wired into a release binary) | `unsupported` | No descriptor-to-path lookup wired for FreeBSD, so it returns `None` and the secret is refused (fails closed). FreeBSD would need `F_KINFO`/`kinfo_getfile` before HTTPS credentials work there. | Task 6 |
| `mur-git-broker/src/credential_source.rs` | `#[cfg(target_os = "macos")]` | not reachable yet (crate not wired into a release binary) | `portable` | Reads the open descriptor's real path with `F_GETPATH`; not taken on FreeBSD. | Task 6 |
