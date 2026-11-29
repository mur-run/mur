# FreeBSD platform audit: `mur-browser`

Part of the [FreeBSD platform compatibility audit](../freebsd-audit.md). Every row here is for a file under `mur-browser/`.

| file | matched source | binary reachability | classification | required change | task |
|---|---|---|---|---|---|
| `mur-browser/src/server.rs` | `const NODE_BIN: &str = if cfg!(windows) { "node.exe" } else { "node" };` | shared by release binaries | `portable` | Only selects the `node` filename; FreeBSD uses the same bare `node` as the other Unix targets, so no source change. | Task 6 |
| `mur-browser/src/chromium.rs` | `if cfg!(target_os = "macos") {` | `mur` CLI path | `portable` | No source change identified; FreeBSD falls through to the generic Unix `XDG_CACHE_HOME`/`~/.cache/ms-playwright` default, matching Linux. | Task 6 |
| `mur-browser/src/chromium.rs` | `if cfg!(windows) {` | `mur` CLI path | `portable` | No source change identified; FreeBSD falls through to the generic Unix `XDG_CACHE_HOME`/`~/.cache/ms-playwright` default, matching Linux. | Task 6 |
| `mur-browser/src/chromium.rs` | `let base = if cfg!(target_os = "macos") {` | `mur` CLI path | `portable` | No source change identified; FreeBSD falls through to the generic Unix `XDG_CACHE_HOME`/`~/.cache` base for the Playwright server registry, matching Linux. | Task 6 |
| `mur-browser/src/chromium.rs` | `} else if cfg!(windows) {` | `mur` CLI path | `portable` | No source change identified; FreeBSD falls through to the generic Unix `XDG_CACHE_HOME`/`~/.cache` base for the Playwright server registry, matching Linux. | Task 6 |
| `mur-browser/src/chromium.rs` | `#[cfg(target_os = "macos")]` | test-only | `portable` | Keep compiling/running under the native FreeBSD workspace test lane. | Task 6 |
| `mur-browser/src/user_agent.rs` | `if cfg!(target_os = "macos") {` | `mur` CLI path | `portable` | No source change identified; FreeBSD falls through to the generic Unix `X11; Linux x86_64` reduced Chrome UA platform token, which is what Chrome itself sends on other unixes. | Task 6 |
| `mur-browser/src/user_agent.rs` | `} else if cfg!(windows) {` | `mur` CLI path | `portable` | No source change identified; FreeBSD falls through to the generic Unix `X11; Linux x86_64` reduced Chrome UA platform token, which is what Chrome itself sends on other unixes. | Task 6 |
