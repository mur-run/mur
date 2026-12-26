# FreeBSD platform audit: `mur-research-gateway`

Part of the [FreeBSD platform compatibility audit](../freebsd-audit.md). Every row here is for a file under `mur-research-gateway/`.

| file | matched source | binary reachability | classification | required change | task |
|---|---|---|---|---|---|
| `mur-research-gateway/src/server.rs` | `(cfg!(unix) && cfg.chromium_path.is_some()) \|\| browser::agent_browser_available(cfg)` | runtime | `portable` | `cfg!(unix)` is true on FreeBSD, and the Chromium tier uses only inherited pipes and `/bin/sh`; with no Chromium installed it is not selected. No change needed. | #3128 |
