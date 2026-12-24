# FreeBSD platform audit: `mur-vlc`

Part of the [FreeBSD platform compatibility audit](../freebsd-audit.md). Every row here is for a file under `mur-vlc/`.

| file | matched source | binary reachability | classification | required change | task |
|---|---|---|---|---|---|
| `mur-vlc/src/control.rs` | `#[cfg(target_os = "macos")]` | `mur-agent-runtime` VLC broker / `mur-mcp-server` | `portable` | Default VLC path inside the macOS app bundle. | Task 6 |
| `mur-vlc/src/control.rs` | `#[cfg(not(target_os = "macos"))]` | `mur-agent-runtime` VLC broker / `mur-mcp-server` | `portable` | Default VLC path elsewhere is `/usr/bin/vlc`; FreeBSD installs to `/usr/local/bin/vlc`, reached with `MUR_VLC_PATH`. | Task 6 |
| `mur-vlc/src/control.rs` | `#[cfg(target_os = "macos")]` | `mur-agent-runtime` VLC broker | `portable` | `Vlc::confined`; only macOS has a verified way to confine VLC, so its only caller is macOS-only too. | #3103 |
