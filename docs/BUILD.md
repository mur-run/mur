# Building, testing and linting MUR

Operational build notes for the Rust workspace. `CLAUDE.md` points here; keep
compile/lint/test mechanics in this file, not there. Packaging scripts
(`build.sh`, installers) are documented in [`BUILD-SCRIPTS.md`](BUILD-SCRIPTS.md);
releases in the `mur-release` skill.

## Lint (CI's exact invocation)

```bash
# --all-targets is load-bearing: without it test code is not linted and CI fails.
cargo clippy --all --all-targets --no-deps --locked -- -D warnings
cargo fmt --all -- --check
```

## Tests

```bash
cargo nextest run --workspace            # full suite
cargo nextest run -p mur-core --lib -E 'test(/fleet::review::/)'   # one area
```

- `.cargo/config.toml` sets `RUST_MIN_STACK = 33554432`. `mur-core`'s clap
  CLI-parse tests overflow the default 2 MiB stack in debug builds and
  SIGABRT without it. nextest has no `[env]` of its own, so it lives there.
  It only reaches processes cargo starts; the agent runtime sets its own worker
  stack in `supervisor/boot.rs`, so a debug agent started directly works too.
- nextest settings: `.config/nextest.toml`.
- Prefer `--lib` scoped runs while iterating; `--tests` also builds the
  integration-test binaries and is much slower.
- `mur-core`'s integration tests are ONE binary, `it` (`mur-core/tests/it/`,
  #2884); a test's name is `<file>::<test>`. Run them with nextest, e.g.
  `cargo nextest run -p mur-core --test it -E 'test(/^agent_send::/)'`.
  Plain `cargo test` runs every module as threads of one process, so tests
  that set env vars, change cwd, or fill a `OnceLock` can leak into each
  other; `--test-threads=1` removes the races but not the leftover global
  state. nextest's process-per-test is what isolates them, the same way the
  old one-binary-per-file layout did.
- A new `mur-core` integration test file needs a `mod <name>;` line in
  `mur-core/tests/it/main.rs`, or it is never compiled or run.

## Workspace layout that affects builds

- Rust edition 2024 — `let` chains are stable (`if let … && let …`).
- `mur-agent-gui` and `mur-hub-gui` are Tauri 2 apps **excluded from the
  workspace**. Build them via their own manifests
  (`cargo build --manifest-path mur-hub-gui/src-tauri/Cargo.toml`), so
  `cargo build --workspace` does not pull WebKitGTK / Cocoa / WebView2.
- `mur-agent-runtime` must not depend on `mur-core` (that pulls LanceDB +
  Arrow into every agent process). Shared on-disk state goes in its own small
  crate below both — see the Architecture section of `CLAUDE.md`.

## Per-turn build dirs (turn tracks)

An agent turn that runs in a turn track builds into its own target dir,
`target/turns/<track>/` (`CARGO_TARGET_DIR` is exported only when the track
root has a `Cargo.toml`). The first `cargo` command of the turn clones the
main target's `<profile>/{deps,build,.fingerprint}` dirs into it (APFS
`clonefile`, a plain copy elsewhere), so most crates come up `Fresh`.
Each profile's `incremental` dir and final binaries are skipped: they are path-keyed and
useless in a track. The clone needs no extra build — it only reuses what the
main target already finished, so a build script that never completed there
still runs in the turn.

- The clone is skipped (the build runs cold) when free disk is under
  `min_free_gib`, or on any clone error. Orphan turn dirs are swept first.
- `cargo clean` deletes every turn dir too; a live turn's next build is cold.
- Tune or disable it in `~/.mur/config.yaml`:

```yaml
turn_track:
  warm_build_cache:
    enabled: true             # false = every turn builds cold
    triggers: [cargo]         # first word of a command that triggers the clone
    cache_dirs: [target]      # project-relative build-cache dirs
    skip_subdirs: [incremental]
    min_free_gib: 20
    turn_target_subdir: turns # target/<this>/<track>/
```

### Worktrees created after the agent started (build lanes)

An agent's sandbox fixes which directories may run programs when it starts.
A linked worktree made later (the normal fleet order) has a `target/` the
sandbox will not let build scripts run from. Before every `bash` command the
agent therefore picks a *build lane*, a target dir that was executable when
the sandbox sealed. The first match wins:

1. The checkout's own `target/` was granted. Nothing changes; inside a turn
   track the build goes to `target/turns/<track>/` as above.
2. The checkout is a linked worktree and its main checkout's matching
   `target/` was granted. The build goes to
   `<main>/<workspace>/target/turns/<name>/`, where `<name>` is the track name
   or the worktree's git admin id. It warm-clones from the main checkout's
   target.
3. Neither. Nothing is redirected. A `cargo` command gets a one-line note
   naming the `target/` to add to `processes.spawn.allowed_dirs`, after which
   the agent must be restarted.

A command that sets `CARGO_TARGET_DIR` or passes `--target-dir` is never
rerouted. Each lane has an owner marker in `target/turns/.owners/`. A sweep
keeps a lane while its owner's process is alive or its worktree still
exists. A lane without a marker is kept for 24 hours. Running `cargo clean`
in the main checkout also deletes the lanes of its worktrees.

## Build profiles

- `Cargo.toml` `[profile.dev]` is CI-tuned: `debug = 0`, `incremental = false`.
- `.cargo/config.toml` overrides it locally: `debug = 2`, `incremental = true`.
  CI forces them back off with `CARGO_INCREMENTAL=0` and
  `CARGO_PROFILE_DEV_DEBUG=0` (env vars beat config files).
- Setting `CARGO_PROFILE_DEV_INCREMENTAL` under `[env]` does **not** work:
  `[env]` only reaches processes cargo spawns, not cargo's own config.

## Troubleshooting

### `whisper-rs-sys` build script fails inside a sandbox (sccache cache dir)

> **MUR agents need no manual exports.** The agent's bash tool defaults
> `SCCACHE_DIR`, `SCCACHE_SERVER_UDS` and `ORT_CACHE_DIR` into its scratch dir
> (`$TMPDIR`) for every command, only for variables that are not already set
> (#1860). The socket gives the agent its own sccache server: a server already
> running on the machine ignores a new `SCCACHE_DIR`, which is why a cache dir
> alone is not always enough. To use your own server, set `SCCACHE_SERVER_PORT`
> or `SCCACHE_SERVER_UDS` yourself and the socket default is skipped. The rest
> of this section applies to other sandboxed shells.

> **Sandboxed agents (MUR, Claude Code, any seatbelt/sandbox-exec shell):
> point sccache at a directory you can write before building.**

**Symptom** — `cargo build` / `clippy` / `nextest` fails with:

```text
error: failed to run custom build command for `whisper-rs-sys v0.15.0`
  sccache: error: failed to create directory `~/Library/Caches/Mozilla.sccache/preprocessor`: Operation not permitted (os error 1)
  make[2]: *** [ggml/src/CMakeFiles/ggml-base.dir/ggml.c.o] Error 254
```

**Cause** — `whisper-rs-sys` (pulled in by `mur-agent-runtime`'s `whisper-rs`)
builds the vendored whisper.cpp/ggml with CMake. ggml's
`option(GGML_CCACHE … ON)` makes CMake use `ccache` or `sccache` automatically
whenever one is on `PATH`, even though the repo never configures it locally.
sccache's default cache on macOS is `~/Library/Caches/Mozilla.sccache`, which a
sandboxed shell may not write.

**Fix** — give sccache a writable cache directory (any path inside your write
entitlement; MUR agents should use `$TMPDIR`):

```bash
mkdir -p "$TMPDIR/sccache"
SCCACHE_DIR="$TMPDIR/sccache" cargo clippy --all --all-targets --no-deps --locked -- -D warnings
```

Alternatives: take sccache off `PATH` for the build, or pass
`GGML_CCACHE=OFF` through the CMake environment. Outside a sandbox nothing
needs changing.

### `whisper-rs-sys` build script fails with `Server startup failed: File exists`

**Symptom** — the cache dir is writable (see above), yet the build still fails:

```text
error: failed to run custom build command for `whisper-rs-sys v0.15.0`
  sccache: error: Server startup failed: File exists (os error 17)
```

**Cause** — no sccache server is listening on `SCCACHE_SERVER_UDS` yet, so
the parallel CMake compiles of ggml each try to start one and the losers fail.
MUR agents get a socket of their own (#1860), so the first build in a fresh
agent or worktree always starts from no server. Reproduced with sccache 0.14:
16 parallel `sccache cc -c` with no server fail 1 in 16 every round; with the
server started first, 0 in 16. A socket file left behind by a killed server is
not the cause — `--start-server` succeeds over it.

**Fix** — the agent bash tool starts the server on the agent's socket before
any command that names `cargo` or `sccache`, and keeps it up until the command
ends. This is best effort: when the server does not start within 15 seconds, the
command runs anyway. It looks only at the command line: a script or `make` that
calls `cargo` inside is not covered, and neither is a build that goes on in the
background after the shell of the command has ended. For those, outside an
agent, or with an older runtime, start it once yourself with the same
environment the build will use:

```bash
sccache --start-server
cargo nextest run --workspace --no-fail-fast
```

`sccache --show-stats` does not tell you whether a server is up: without one
it prints zeros and still exits 0.

### Build stops at `whisper-rs-sys` for 10 minutes or more (sccache before 0.18)

**Symptom** — no output and no CPU use while `whisper-rs-sys` builds. The build
goes on by itself 10 minutes or more later. Seen on macOS.

**Cause** — no sccache server was running when ggml's first C file was
compiled, so that compile started one from inside `make`. Such a server keeps
the pipe of make's jobserver open, and `make` waits until the server exits,
600 s after its last request (#3353; fixed in mozilla/sccache#2841). A server
started before the build is not always enough: it also exits after 600 s
without a request, and a local `rustc` does not go through sccache.

**Fix** — update to sccache 0.18 or newer. With an older version, the agent
bash tool avoids the stall for commands that name `cargo` or `sccache`, because
it keeps the server up while they run. If that server could not be started, the
stall can still happen. For a script or `make` that calls
`cargo` inside, and outside an agent, start the server with a timeout longer
than the build. In an agent, run both lines as one command. Do not stop the
server in the same command as a build: the next check can be 3 minutes away.

```bash
sccache --stop-server   # an error here means none was running
SCCACHE_IDLE_TIMEOUT=7200 sccache --start-server
```

### `ort-sys` build script fails inside a sandbox (ONNX Runtime cache dir)

**Symptom** — `cargo build` / `clippy` fails in `ort-sys`'s build script while
extracting the prebuilt ONNX Runtime archive. A half-written leftover from an
earlier interrupted download can make a retry fail the same way.

**Cause** — `ort-sys` unpacks the download into `~/Library/Caches/ort.pyke.io`
on macOS, which a sandboxed shell may not write.

**Fix** — point it at a writable directory (MUR agents should use `$TMPDIR`):

```bash
mkdir -p "$TMPDIR/ort-cache"
ORT_CACHE_DIR="$TMPDIR/ort-cache" cargo clippy --all --all-targets --no-deps --locked -- -D warnings
```

`ORT_CACHE_DIR` is read first by `ort-sys` (`src/internal/dirs.rs`), ahead of
the platform default. If a previous run was interrupted, delete the partial
directory it left under that cache before retrying. Outside a sandbox nothing
needs changing.

### Build scripts fail inside a sandbox in a `.worktrees/` checkout

**Symptom** — in a worktree under `.worktrees/`, the very first build script
fails before any code compiles:

```text
error: failed to run custom build command for `quote v1.0.46`
  could not execute process `…/.worktrees/<name>/target/debug/build/quote-…/build-script-build` (never executed)
  Operation not permitted (os error 1)
```

**Cause** — the sandbox profile lets the shell write the worktree's own
`target/` but not execute binaries from it, so every compiled build script is
refused. This is unrelated to the sccache / ort cache dirs above; setting those
does not help.

**Fix** — point the worktree at a target dir the sandbox allows executing from,
e.g. the main checkout's `target/`, and remove the worktree's partial
`target/`:

```bash
rm -rf target
CARGO_TARGET_DIR=<main-checkout>/target cargo check --workspace --tests --locked
```

Sharing one target dir between checkouts means their builds serialize on its
lock and invalidate each other's incremental state when the branches differ;
for a long-lived worktree use a dedicated subdirectory such as
`<main-checkout>/target/wt-<name>`. Outside a sandbox nothing needs changing.

### Stale crate after switching branches (`cannot find function … in module`)

An `E0425` on a symbol that plainly exists in the source usually means stale
incremental artifacts. Clean only that crate, not the whole target dir:

```bash
cargo clean -p <crate>      # e.g. cargo clean -p mur-browser
```

### `target/debug` grows to tens of GB

The bulk is not third-party dependencies. It is stale hash variants of the
workspace's own artifacts in `target/debug/deps/`: every feature set, profile
tweak, or branch switch leaves another `libmur_core-<hash>.rlib` and another
copy of each integration-test binary behind, and cargo never removes the old
ones. With the local `debug = 2` profile a single integration-test binary can
reach a few GB.

Before reaching for `cargo clean`, drop only artifacts that no build has
touched recently (the same rule `cargo sweep --time 2` applies):

```bash
find target/debug -type f -mtime +2 -delete
find target/debug -type d -empty -delete
```

The next build recompiles whatever it still needs. Each worktree under
`.worktrees/` has its own `target/`; deleting the `target/` of an idle
worktree is safe and does not touch its source.

### `serena_install` `with_fake_uv` tests fail inside a sandbox

`cmd::code_nav::serena_install::tests::with_fake_uv::*` write a fake `uv`
script to a temp dir and execute it. A sandbox that denies exec from the temp
dir fails them with `Operation not permitted (os error 1)`. This is the
environment, not the code; run those four outside the sandbox (or in CI).

### Real-runtime tests time out on a loaded machine

Tests that boot a real `mur-agent-runtime` (`skill_install_agent_wire`,
`browser_slash_live_tests`) wait for its `running.lock` and socket through
`mur-core/tests/support/runtime_startup.rs`.

**Symptom** — `runtime did not come up within 15s: … (still running but slow …)`
while other builds compete for the CPU.

**Fix** — raise the ceiling, in whole seconds (default 15; `0` or a non-number
falls back to the default):

```bash
MUR_TEST_RUNTIME_STARTUP_SECS=60 cargo nextest run -p mur-core --test it -E 'test(/^skill_install_agent_wire::/)'
```

The ceiling is not a sleep: a healthy runtime is picked up within one 50 ms
poll, so raising it costs nothing when the runtime is fine.

If the message says `runtime exited during startup` instead, the runtime died
(usually killed by the macOS sandbox or a fail-closed startup check). A higher
ceiling will not help; look at the exit status and the runtime's own log.
