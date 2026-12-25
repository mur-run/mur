# FreeBSD platform audit: `mur-channel`

Part of the [FreeBSD platform compatibility audit](../freebsd-audit.md). Every row here is for a file under `mur-channel/`.

| file | matched source | binary reachability | classification | required change | task |
|---|---|---|---|---|---|
| `mur-channel/src/turn_lease.rs` | `const PROBE_RETRIES: u32 = if cfg!(windows) { 10 } else { 0 };` | `mur` CLI path | `portable` | No source change needed; FreeBSD does not retry, since only Windows refuses access to a file that is being deleted. | Task 6 |
