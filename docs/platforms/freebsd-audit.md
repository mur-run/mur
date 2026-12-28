# FreeBSD platform compatibility audit

Reviewed: 2026-09-20

This inventory covers every Rust source line matched by the command below. The five release binaries are `mur`, `mur-mcp-server`, `murmurd`, `mur-agent-runtime`, and `mur-research-gateway`. GUI-only crates are recorded because the scan is repository-wide, but they are not reachable from those five artifacts.

## Verification

```sh
git grep -nE 'target_os|target_family|cfg!\(|std::env::consts::OS|systemd|launchd|notify-send|osascript' -- '*.rs' > /tmp/freebsd-platform-hits.txt
python3 scripts/check-freebsd-audit.py
```

The checker recomputes the same matches and fails for either missing or stale rows. Rows are keyed by file plus the matched source text (whitespace-trimmed), not by line number, so edits that only shift lines do not need an audit update. A file with several identical matched lines needs one row per occurrence. In the source column, `|` is written as `\|`, and code containing backticks uses a longer fence.

## Inventory

The inventory is split by crate, one file per top-level directory, under `docs/platforms/freebsd-audit/`. A row goes in the file named for the first path segment of its `file` column; the checker fails on a row filed under the wrong crate. A crate that gains its first hit needs a new file with the same header as its siblings, plus a line in the list below.

- [`mur-agent-gui`](freebsd-audit/mur-agent-gui.md)
- [`mur-agent-runtime`](freebsd-audit/mur-agent-runtime.md)
- [`mur-browser`](freebsd-audit/mur-browser.md)
- [`mur-channel`](freebsd-audit/mur-channel.md)
- [`mur-common`](freebsd-audit/mur-common.md)
- [`mur-core`](freebsd-audit/mur-core.md)
- [`mur-daemon`](freebsd-audit/mur-daemon.md)
- [`mur-git-broker`](freebsd-audit/mur-git-broker.md)
- [`mur-gui-core`](freebsd-audit/mur-gui-core.md)
- [`mur-hub-gui`](freebsd-audit/mur-hub-gui.md)
- [`mur-pty`](freebsd-audit/mur-pty.md)
- [`mur-research-gateway`](freebsd-audit/mur-research-gateway.md)
- [`mur-track`](freebsd-audit/mur-track.md)
- [`mur-trash`](freebsd-audit/mur-trash.md)
- [`mur-vlc`](freebsd-audit/mur-vlc.md)
