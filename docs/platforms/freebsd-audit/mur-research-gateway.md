# FreeBSD platform audit: `mur-research-gateway`

Part of the [FreeBSD platform compatibility audit](../freebsd-audit.md). Every row here is for a file under `mur-research-gateway/`.

| file | matched source | binary reachability | classification | required change | task |
|---|---|---|---|---|---|
| `mur-research-gateway/src/server.rs` | `(cfg!(unix) && cfg.chromium_path.is_some()) \|\| browser::agent_browser_available(cfg)` | runtime | `portable` | `cfg!(unix)` is true on FreeBSD, and the Chromium tier uses only inherited pipes and `/bin/sh`; with no Chromium installed it is not selected. No change needed. | #3128 |
| `mur-research-gateway/src/browser/chromium.rs` | `if sealed && cfg!(target_os = "linux") {` | runtime | `portable` | Chromium runs as one process only where Landlock hides the rest of `/proc`; FreeBSD has no Landlock and keeps the normal process model. No change needed. | #3128 |
| `mur-research-gateway/src/browser/chromium_tests.rs` | `cfg!(target_os = "linux"),` | test-only | `portable` | Expects the one-process flags on Linux and none elsewhere, FreeBSD included. No change needed. | #3128 |
| `mur-research-gateway/src/browser/sealed_tests.rs` | `if cfg!(target_os = "linux") {` | test-only | `portable` | Extra assertion for Landlock denying the folder listing; skipped on FreeBSD. No change needed. | #3128 |
