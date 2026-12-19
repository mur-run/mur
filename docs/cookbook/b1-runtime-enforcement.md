# B1 Runtime Enforcement

OS-level sandboxing for mur agents. B1 upgrades B0's advisory hook layer
to kernel enforcement: write attempts and TCP connections outside the agent's
entitlements are blocked by the operating system, not just logged.

## How it works

`sandbox::apply()` fires once at supervisor startup. It translates
`profile.yaml`'s `entitlements:` block into OS-native rules:

| Platform | Mechanism | What it enforces |
|---|---|---|
| Linux 5.13+ | Landlock ABI v1–v4 | FS read/write/exec + TCP port allowlist |
| Linux (all) | seccomp BPF | `ptrace`, `mount`, `kexec_load`, `bpf`, `unshare` denied |
| macOS | SBPL `sandbox_init` | FS write deny + network host allowlist |
| Windows | Job Object | memory cap + child breakaway disabled |
| All platforms | reqwest HostGuard | hostname-level TCP gate before DNS resolution |

B0 hooks still run first (hooks first, kernel second):

1. `B0SafetyHook::pre_tool_use` → deny with LLM-visible reason.
2. Tool executes anyway? Kernel blocks it → EACCES → `ToolError::Sandboxed`.
3. LLM receives: `"Sandboxed: write to /etc/passwd denied (B1 enforcement)"`.

## Checking sandbox status

```bash
# Tail the agent log and look for B1 lines.
mur agent logs my-agent | grep "B1"
# Expected:
# INFO B1 kernel sandbox: ENFORCING platform=linux-landlock-v4
```

If you see `NOT enforcing`, check:
- Linux: kernel ≥ 5.13, `CONFIG_SECURITY_LANDLOCK=y`, `lsm=landlock,...` boot param.
- macOS: process must not be already sandboxed (nested sandboxes not supported).

## Adjusting entitlements

```yaml
# ~/.mur/agents/my-agent/profile.yaml
entitlements:
  network:
    outbound:
      mode: restricted
      allow_hosts:
        - api.anthropic.com
        - api.openai.com
  filesystem:
    read:
      - ~/Documents/project
    write:
      - ~/Documents/project/output
    deny:
      - ~/.ssh
      - ~/.aws
  limits:
    memory_mb: 1024
```

Changes to `profile.yaml` take effect on next agent restart.

## Process-spawn enforcement

Process spawning (the `bash` tool, MCP server children, any `exec`) is
gated at two layers:

1. **Hook coarse gate (B0)** — `B0SafetyHook`'s bash pre-tool-use check
   (`mur-agent-runtime/src/hooks/b0.rs`) does a coarse allow/deny pass
   before the OS ever sees the exec: it blocks obviously-dangerous command strings and, when
   `spawn_mode: allowlist` is set, rejects tool calls that name a binary
   outside `spawn_allowed_paths` up front. This is advisory only — an LLM
   that shells out via an unanticipated code path bypasses it.
2. **OS fine gate (B1)** — the generated sandbox profile enforces the
   real, kernel-level exec restriction:
   - **macOS**: SBPL denies `process-exec` by default and re-allows only
     `spawn_allowed_paths` plus `sandbox::macos::MACOS_SYSTEM_EXEC_PATHS`
     (`/bin`, `/usr/bin`, `/usr/lib`) — the standard binary roots the shell
     interpreter and coreutils need to keep `bash` usable. **This is a
     deliberate exemption, not a gap**: any binary under those three
     system roots execs regardless of the allowlist; the allowlist instead
     bounds the real threat surface — downloaded, Homebrew-installed, and
     project-local binaries outside the system roots.

     A stricter shell-only `Strict` spawn mode is shipped for callers who
     want the system exec roots fenced too: `process-exec` is denied for
     everything under `/bin`, `/usr/bin`, and `/usr/lib` except the resolved
     shell binary the `bash` tool itself spawns — that shell path is seeded
     into `spawn_allowed_paths` automatically by
     `SandboxPolicy::from_entitlements`, so the `bash` tool keeps working
     with no manual configuration — plus whatever the profile lists in
     `spawn_allowed_paths`/`spawn_allowed_prefixes`. No other system binary
     (coreutils, `git`, etc.) execs unless explicitly allowlisted. Enable it
     with:
     ```
     mur agent perm set-mode <agent> processes.spawn strict
     ```
   - **Linux**: seccomp BPF denies dangerous syscalls (`ptrace`,
     `mount`, `kexec_load`, `bpf`, `unshare`), and Landlock enforces
     `Execute` on every rule it installs. What that bounds depends on the
     spawn mode:
     - `allowlist`: Landlock read and write grants carry `Execute`, so a
       child may exec anything under `fs_read`, `fs_write`, or the system
       exec dirs (`/usr/bin`, `/usr/local/bin`, `/bin`, `~/.local/bin`).
       `spawn_allowed_paths` and `spawn_allowed_prefixes` are exec rules
       too, so a prefix is executable even when it is not also readable
       or writable — matching macOS for these allowlist entries (#2904). Since
       the read and write grants also carry `Execute`, this is a
       directory bound rather than a per-binary allowlist; the B0 hook
       layer still checks each named binary.
     - `strict`: read and write grants carry no `Execute`. The only exec
       rules are the resolved `spawn_allowed_paths` literals (each with
       its ELF interpreter) and `spawn_allowed_prefixes` — a
       kernel-enforced per-binary allowlist, matching the SBPL `Strict`
       arm.

     In both modes each `spawn_allowed_paths` literal is installed as a
     **file** rule together with its ELF interpreter (`PT_INTERP`), so a
     binary with a custom loader outside every read grant still starts. A
     literal that no longer opens as a regular file when the seal is
     applied — say it became a directory, or a symlink to one — is skipped,
     never widened to everything beneath it. Binaries reached only through
     a directory grant get no such help: their loader must sit under a
     grant that carries `Execute`, or they fail to start (fail closed).

     The `mur` CLI files are carved out of every exec reach unless
     `spawn_allowed_paths` names them explicitly (#2317).

     `any` emits no exec clauses on macOS. On Linux Landlock still handles
     `Execute` in `any` mode, so a child's exec there is bounded by the
     same grants as `allowlist`; `mur agent doctor` reports both as
     unrestricted.

     **Replaced binaries (Landlock binds inodes, Seatbelt matches paths).**
     A Landlock rule names the file object opened when the seal was
     applied. If an allowlisted literal is later replaced by rename-over —
     a package manager reinstall or upgrade — the new file is a different
     inode with no literal rule, so the exec is refused until the agent
     restarts and re-seals — unless another grant also reaches the new
     file (an `allowed_dirs` prefix above it, or outside `strict` a read
     or write grant, which carry `Execute` there). Seatbelt matches the
     path and runs the new file. The Linux behaviour is fail closed and
     pinned by `sandbox::linux::literal_exec_probe`; an in-place write
     keeps the inode and its grant on both backends.

     **Literals and their ELF interpreters.** Each literal is opened once
     at seal time and everything about it is decided on that open file:
     it must be a regular file (a directory or a symlink to one is
     skipped, never widened), it must not be a denied `mur` CLI file
     under any name (symlink, hard link, or a path through a symlinked
     directory), and its `PT_INTERP` is read from that same file. The
     interpreter gets a file rule only alongside its literal, only if it
     is a regular file outside the read-protected credential paths —
     checked on the path as written and again on the object actually
     opened, so a swap between check and bind is refused. The check is by
     path, like every other read rule: a key with a second name outside
     the credential paths would pass it, and would pass a plain `fs_read`
     grant just the same. A sandboxed agent cannot make that name —
     Landlock (`Refer`) refuses a `link` or `rename` out of a directory it
     holds no right on, and a Linux kernel probe test pins this (the test
     fails, not skips, on a kernel without Landlock). No inode scan of the
     credential paths is done.
     **Out of scope, by decision:** a second name for a key that already
     exists when the agent seals, or that a process outside the sandbox
     creates. Nothing in the sandbox refuses such a hard link — not this
     check, not `fs_read`. Credential isolation assumes the credential
     paths hold the only names of their files; a same-uid process outside
     the sandbox can read the key directly and is not what this boundary
     contains. `exec_reach` reports interpreters from the same code as the
     install, but it opens the files itself and lists them before the
     `mur` CLI denies, so the install at seal time is what is enforced.
     The rule cannot drop to `Execute` alone: the kernel opens the loader
     for reading, and Landlock asks `ReadFile` for that open. Never granted
     either: an interpreter that is itself a denied `mur` CLI file. A literal that is also some
     other literal's interpreter still brings its own interpreter, so the
     grants do not depend on allowlist order. A literal the agent can
     rewrite — under an `fs_write` grant, as written or through an alias
     that resolves there — keeps its own exec rule but names no
     interpreter (#2921): otherwise rewriting its `PT_INTERP` would turn
     any file the uid can open into a read grant at the next seal. A
     kernel probe test pins this too. Because that check is by path, a
     literal with more than one hard link (`st_nlink > 1`) also names no
     interpreter when the agent's uid could rewrite it through another
     name: its real, effective or saved uid owns the file (at any mode,
     since it may `chmod` it), a group/other write bit applies to one of
     its gids or supplementary groups (any of them puts the file in the
     group class), the file has an extended ACL, or the process has any
     capability in its permitted set. A
     multi-name file it cannot write — root-owned system binaries such as
     the Nix store, busybox or git's libexec — keeps its interpreter.
     Anything that cannot be read refuses. The link count is read at the
     seal: it shows no second name outlives the seal, not that the file
     was never rewritten through one since removed — the same
     "trusted as it stands when the agent seals" boundary every literal
     has. A literal or interpreter whose
     name the agent could redirect (it, or a symlink on its path, sits
     under a write grant) binds only a file the agent can already read
     through a directory grant; and an allowlisted literal inside a
     read-protected path is dropped with a warning. Only read reach is
     compared: in Strict, where read grants carry no `Execute`, such a
     name can still make an already-readable file executable — a known
     limit tracked in #2965.
   - **Windows**: the Job Object only caps memory and disables child
     breakaway; there is no exec-path allowlist enforcement at the OS
     layer — `spawn_allowed_paths` is enforced at the B0 hook layer only.

See `mur-agent-runtime/tests/b1_spawn_allowlist_enforce.rs` for the
macOS `sandbox-exec` end-to-end proof (gated behind `MUR_TEST_SANDBOX=1`)
that the allowlist really is kernel-enforced for non-system binaries, and
that the system-path exemption really does let coreutils like
`/bin/mkdir` keep running.

## MCP server child sandboxing

MCP server processes spawned by the supervisor inherit a tighter
birdcage sandbox: they can only read their own binary + shared libs,
write to their configured working directory, and use the same network
allowlist as the parent.

## Known limitations (v2)

- **Windows**: AppContainer (full isolation) is v3. v2 only provides
  memory cap + child breakaway prevention.
- **Linux < 5.13**: Landlock not available. seccomp BPF still applies.
- **Network host filtering**: advisory at the reqwest layer; native C
  code in MCP servers (not using reqwest) is gated by the kernel port
  rules only (no hostname filtering at kernel level until netns sidecar).
- **Nested sandboxes**: macOS rejects a second `sandbox_init` call.
  If the agent binary was already sandbox-exec'd, B1 SBPL is skipped.
- **Process-spawn exec allowlist**: kernel-enforced on macOS in both
  `allowlist` and `strict` mode (SBPL `process-exec` deny plus the
  allowlist), and on Linux in `strict` mode only (Landlock `Execute`).
  Linux `allowlist` mode bounds exec by directory (readable, writable,
  system exec, and allowlisted dirs) plus the allowlisted files, and applies the per-binary
  allowlist at the B0 hook layer — see "Process-spawn enforcement" above. Windows enforces
  `spawn_allowed_paths` at the B0 hook layer only.

## See also

- `mur-agent-runtime/src/sandbox/` — implementation
- `docs/superpowers/specs/2026-04-30-mur-agent-harness-roadmap-design.md` §6.3 — spec
- `docs/superpowers/plans/2026-05-07-mur-agent-b1-runtime-enforcement.md` — this plan
