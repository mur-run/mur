use super::{SandboxPolicy, SandboxStatus};
use mur_common::agent::SpawnMode;
use std::ffi::CString;
use std::path::{Path, PathBuf};

pub fn apply_macos(policy: &SandboxPolicy) -> anyhow::Result<SandboxStatus> {
    if let Err(msg) = init_profile(&build_sbpl_profile(policy)) {
        // Report the fact (not enforcing), not a decision this layer does not
        // make: the supervisor consults `fail_closed_on_sandbox_error` and may
        // refuse to start rather than continue advisory-only.
        tracing::warn!(
            error = %msg,
            "macOS sandbox_init failed; sandbox NOT enforcing — \
             fail_closed_on_sandbox_error decides whether startup continues"
        );
        return Ok(SandboxStatus {
            platform: "macos-sbpl-failed".to_string(),
            effective_abi: None,
            enforcing: false,
            dropped: Vec::new(),
        });
    }

    Ok(SandboxStatus {
        platform: "macos-sbpl".to_string(),
        effective_abi: None,
        enforcing: true,
        dropped: Vec::new(),
    })
}

/// Install SBPL `profile` on the current process. The one `sandbox_init` call
/// site: the seal and the ssh-agent bypass probe child both go through it, so
/// the probe cannot install a profile differently from the seal.
pub(crate) fn init_profile(profile: &str) -> Result<(), String> {
    let profile_c = CString::new(profile).map_err(|e| format!("SBPL profile to CString: {e}"))?;

    let mut error_buf: *mut libc::c_char = std::ptr::null_mut();
    // parameters is a null-terminated array of (key, value, ..., NULL) pairs.
    // We pass no template parameters.
    let params: [*const libc::c_char; 1] = [std::ptr::null()];

    let rc = unsafe {
        sandbox_init_with_parameters(
            profile_c.as_ptr(),
            0, // flags — always 0
            params.as_ptr(),
            &mut error_buf,
        )
    };

    if rc != 0 {
        let msg = if error_buf.is_null() {
            "unknown SBPL error".to_string()
        } else {
            let s = unsafe { std::ffi::CStr::from_ptr(error_buf) }
                .to_string_lossy()
                .into_owned();
            unsafe { sandbox_free_error(error_buf) };
            s
        };
        return Err(msg);
    }
    Ok(())
}

/// Standard macOS locations a process must be able to write to in order to
/// function (per-user temp + cache used by dyld, confstr, NSURLSession, etc.).
/// Under the default-deny-write baseline these are re-allowed so confinement
/// blocks user data (Documents, etc.) without breaking the runtime.
const MACOS_SYSTEM_WRITE_PATHS: &[&str] = &[
    "/private/var/folders", // per-user temp + dyld closures + confstr dirs
    "/private/tmp",         // /tmp symlinks here
    "/dev/null",
    "/dev/stdout",
    "/dev/stderr",
];

// Standard macOS binary locations a process must be able to exec in order
// to run the shell interpreter and coreutils (per-agent spawn allowlists
// enumerate arbitrary tool binaries, but the shell itself and basic
// coreutils it relies on live here). Mirrors `system_exec_paths` in
// `sandbox::policy`'s narrower set — this is deliberately the coarse system
// locations only; anything else must be explicitly allowlisted via
// `spawn_allowed_paths`.
//
// **Exemption semantic (intentional, not a bug) — `Allowlist`/`None` only:**
// under `SpawnMode::Allowlist` (and the exec-deny baseline `None` shares),
// every binary under these three roots — `mkdir`, `cat`, `cp`, `git`,
// etc. — is exec'able regardless of `spawn_allowed_paths`, because the
// shell tool (`bash`) needs a working coreutils environment to be usable
// at all (see `hooks/b0.rs`'s coarse spawn gate, which defers per-binary
// enforcement to this layer). That allowlist therefore bounds the real
// threat surface — downloaded, Homebrew-installed, and project-local
// binaries outside the system roots — not an executable already trusted
// enough to ship with the OS.
//
// `SpawnMode::Strict` does NOT get this exemption (see `build_sbpl_profile`):
// it skips this whole path list, so only the resolved shell binary the
// `bash` tool spawns (auto-seeded into `spawn_allowed_paths` by
// `SandboxPolicy::from_entitlements`) plus the profile's own
// `spawn_allowed_paths`/`spawn_allowed_prefixes` remain exec'able — no
// other system binary, including coreutils, is implied.
//
// Defined beside `SandboxPolicy::exec_reach`, which mirrors these clauses.
use super::policy::exec_reach::MACOS_SYSTEM_EXEC_PATHS;

/// Would the seal [`build_sbpl_profile`] emits for `policy` let `path` be
/// exec'd? Mirrors its `process-exec*` clauses one for one — keep the two in
/// lockstep — so `mur agent doctor` can predict an MCP launch the kernel
/// would refuse without starting the agent. `path` should be canonical, the
/// form Seatbelt checks.
pub fn exec_permitted(policy: &SandboxPolicy, path: &Path) -> bool {
    if policy.spawn_mode == SpawnMode::Any {
        return true;
    }
    let system = (policy.spawn_mode != SpawnMode::Strict)
        && MACOS_SYSTEM_EXEC_PATHS.iter().any(|p| path.starts_with(p));
    if policy.mur_cli_exec_denies().iter().any(|d| d == path) {
        return false;
    }
    system
        || policy.fs_exec.iter().any(|d| path.starts_with(d))
        || policy.spawn_allowed_paths.iter().any(|p| p == path)
        || policy
            .spawn_allowed_prefixes
            .iter()
            .any(|d| path.starts_with(d))
}

/// Escape a string for safe inclusion in an SBPL double-quoted literal.
///
/// SBPL (a TinyScheme dialect) honors `\\` and `\"` inside string literals.
/// Without escaping, a path or host containing `"` / `)` could break out of
/// the literal and rewrite the policy — and if the resulting profile fails to
/// parse, `apply_macos` falls back to advisory-only (no sandbox). Since paths
/// and hosts originate from `profile.yaml` (attacker-influenced for imported
/// `.muragent` packages), escaping is a trust boundary, not cosmetics.
fn sbpl_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            // Drop control characters that could corrupt the profile text.
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Resolve MUR_HOME the same way the supervisor does (`supervisor/mod.rs`'s
/// startup resolution): the `MUR_HOME` env var if set, else `$HOME/.mur`.
/// Needed so the per-agent `agents/` directory (peer `agent.sock` files,
/// dialed for A2A) can be subpath-allowed for unix-socket network-outbound
/// below — mirrors how `SandboxPolicy::from_entitlements` derives home-based
/// paths, but falls back to `/tmp` instead of panicking (this runs inside
/// the already-sandboxing process, where a hard `.expect` would be fatal).
fn resolved_mur_home() -> PathBuf {
    mur_common::home::mur_home_lossy()
}

/// The only socket MUR creates outside `<mur_home>`: when the canonical
/// `<agent>/agent.sock` path is too long for `sun_path`,
/// `socket_path::resolve_bind_target` binds `/tmp/mur-<uuid>.sock` and
/// symlinks the canonical path to it. SBPL checks the RESOLVED path, so a peer
/// dialing the canonical path reaches `/private/tmp/mur-<uuid>.sock`.
/// Anchored on both ends and shaped as a UUID, so it admits that file name and
/// nothing a third party (ssh-agent, a forwarder, a dev server) would pick.
const MUR_SHORT_SOCKET_REGEX: &str =
    r"^/private/tmp/mur-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.sock$";

/// Directory trees whose unix sockets the restricted network profile
/// re-allows (`subpath`). Unix-socket `connect` is itself a `network-outbound`
/// operation under SBPL, so the `(deny network-outbound)` baseline would
/// otherwise reject every domain socket.
///
/// Only trees MUR itself owns (#1873):
/// - this agent's `<mur_home>/agents` directory (peer `agent.sock` files
///   dialed for A2A);
/// - the per-agent scratch dir when granted: children get it as `TMPDIR`
///   (#1642), so tools that create a socket under `$TMPDIR` and then dial it
///   (Playwright MCP's `browser-*.sock`) land here (`EPERM` without it).
///
/// Deliberately NOT here: `/private/var/folders` and `/private/tmp`. They are
/// shared with every other process of the user, so a `subpath` there let a
/// restricted agent talk to an `ssh-agent` or any other local service listening
/// under them. The one MUR socket that lives in `/private/tmp` is covered by
/// the exact-shape [`MUR_SHORT_SOCKET_REGEX`] instead.
///
/// Each path is also emitted in its resolved form: Seatbelt matches `subpath`
/// against the RESOLVED path, so a `MUR_HOME` or scratch dir reached through a
/// symlink (the e2e scripts put `MUR_HOME` under `$TMPDIR`, i.e. `/var/...` ->
/// `/private/var/...`) would otherwise match nothing now that the shared temp
/// trees are no longer allowed wholesale.
fn unix_socket_allow_paths(mur_home: &Path, policy: &SandboxPolicy) -> Vec<PathBuf> {
    let mut paths = vec![mur_home.join("agents")];
    if let Some(scratch) = &policy.scratch_dir {
        paths.push(scratch.clone());
    }
    crate::sandbox::policy::with_resolved_aliases(paths)
}

/// Push the scoped AF_UNIX allows (see [`unix_socket_allow_paths`] and
/// [`MUR_SHORT_SOCKET_REGEX`]). Shared by both restricted arms so they cannot
/// drift apart.
fn push_unix_socket_allows(lines: &mut Vec<String>, policy: &SandboxPolicy) {
    let (roots, patterns) = unix_socket_allow_rules(policy);
    for p in roots {
        let p = sbpl_escape(&p.to_string_lossy());
        lines.push(format!(
            "(allow network-outbound (remote unix-socket (subpath \"{p}\")))"
        ));
    }
    for re in patterns {
        lines.push(format!(
            "(allow network-outbound (remote unix-socket (path-regex #\"{re}\")))"
        ));
    }
}

/// Every unix-socket allow rule the restricted profile emits: `subpath` roots
/// and `path-regex` patterns. The profile builder and the ssh-agent proxy's
/// bypass classifier both read this one function, so the classifier can never
/// judge against a list the kernel is not actually enforcing.
pub(crate) fn unix_socket_allow_rules(
    policy: &SandboxPolicy,
) -> (Vec<PathBuf>, &'static [&'static str]) {
    (
        unix_socket_allow_paths(&resolved_mur_home(), policy),
        &[MUR_SHORT_SOCKET_REGEX],
    )
}

/// Build an SBPL profile string from the policy.
///
/// Strategy: default-allow for reads/exec/network (so the process can load
/// system libraries and run), but **default-deny for filesystem writes** —
/// nothing is writable except the agent's own declared write paths plus the
/// standard macOS system-write locations. This matches the Linux Landlock
/// posture for writes without the fragility of a full `(deny default)` that
/// would also block dyld and system access. All interpolated paths/hosts are
/// escaped to prevent s-expression injection via a malicious profile.
/// The write-denies emitted after every allow: the write-protected rows that
/// `deny_paths()` does not already deny before the own-home re-allow, plus
/// the capture stores.
///
/// `deny_paths()` stays where it is (before the own-home allow) because it
/// contains `agents/`; emitting it here would take every agent's own home
/// away. `conversations/` is skipped for a fleet-enabled agent so the fleet
/// runner's ordinary `fs_write` grant opens it — and since no allow follows,
/// a user `fs_deny` under it still wins.
fn credential_write_denies(policy: &SandboxPolicy) -> Vec<PathBuf> {
    let chain = &policy.launch_chain;
    let before_own_home = chain.deny_paths();
    let stores = crate::sandbox::launch_chain::CAPTURE_STORES
        .iter()
        .zip(chain.capture_store_paths())
        .filter(|(name, _)| !(policy.fleet_conversations_grant && **name == "conversations"))
        .map(|(_, p)| p);
    let out: Vec<PathBuf> = chain
        .write_protected_paths()
        .into_iter()
        .filter(|p| !before_own_home.contains(p))
        .chain(stores)
        .collect();
    // R5-1: a row covering the own home (or a parent of it) here would land
    // after the own-home re-allow and lock the agent out of its own tree.
    // Debug builds only; the unit test is the release guarantee.
    debug_assert!(
        out.iter().all(|p| !chain.agent_self_home().starts_with(p)),
        "a post-allow write-deny covers the agent's own home"
    );
    out
}

/// Read and write denies on the CCR stores this agent does not own: the
/// shared store and `compress-agents/`, minus the agent's own store.
///
/// A `require-not` carve-out rather than a deny followed by a re-allow: these
/// land with the credential denies, after every allow, and an allow here
/// would beat a user `fs_deny` (R7-1). The own store's read+write comes from
/// its ordinary `fs_write` grant earlier in the profile, which nothing below
/// it denies.
fn compress_store_denies(chain: &crate::sandbox::launch_chain::LaunchChain) -> Vec<String> {
    let own = chain.own_compress_store().map(|o| {
        format!(
            " (require-not (subpath \"{}\"))",
            sbpl_escape(&o.to_string_lossy())
        )
    });
    chain
        .compress_store_paths()
        .iter()
        .flat_map(|root| {
            let root = sbpl_escape(&root.to_string_lossy());
            let filter = match &own {
                Some(own) => format!("(require-all (subpath \"{root}\"){own})"),
                None => format!("(subpath \"{root}\")"),
            };
            ["file-read*", "file-write*"].map(|op| format!("(deny {op} {filter})"))
        })
        .collect()
}

/// Read and write denies on every other agent's `mur pty` session dir
/// (`<mur_home>/tmp/<agent>/mur-pty`). Reads are allowed by default and all
/// agents share one uid, so mode 0600 alone does not protect the token that
/// guards a session. Same `require-not` carve-out, and the same reason for
/// it, as [`compress_store_denies`].
fn pty_session_denies(chain: &crate::sandbox::launch_chain::LaunchChain) -> Vec<String> {
    let aliases = |p: PathBuf| crate::sandbox::policy::with_resolved_aliases(vec![p]);
    let own: String = chain
        .own_scratch_dir()
        .into_iter()
        .flat_map(aliases)
        .map(|o| {
            format!(
                " (require-not (subpath \"{}\"))",
                sbpl_escape(&o.to_string_lossy())
            )
        })
        .collect();
    let dir = mur_pty::SESSION_DIR;
    aliases(chain.scratch_root())
        .iter()
        .flat_map(|root| {
            let root = root.to_string_lossy();
            // The regex only pins the depth; `subpath` pins the tree. So a
            // character that could mean something to the regex (or close the
            // literal) may safely become a wildcard.
            let pattern: String = root
                .chars()
                .map(|c| match c {
                    '/' | '-' | '_' => c.to_string(),
                    c if c.is_ascii_alphanumeric() => c.to_string(),
                    c if c.is_ascii() => ".".to_string(),
                    _ => ".+".to_string(),
                })
                .collect();
            let root = sbpl_escape(&root);
            ["file-read*", "file-write*"].map(|op| {
                format!(
                    "(deny {op} (require-all (subpath \"{root}\") (regex #\"^{pattern}/[^/]+/{dir}(/|$)\"){own}))"
                )
            })
        })
        .collect()
}

pub fn build_sbpl_profile(policy: &SandboxPolicy) -> String {
    let mut lines = vec![
        "(version 1)".to_string(),
        "(allow default)".to_string(),
        // Baseline: deny ALL writes. Specific paths are re-allowed below.
        "(deny file-write* (subpath \"/\"))".to_string(),
    ];

    // Re-allow writes for the standard macOS system-write locations so the
    // runtime (dyld, temp, stdio) keeps working under the deny baseline.
    for p in MACOS_SYSTEM_WRITE_PATHS {
        lines.push(format!("(allow file-write* (subpath \"{p}\"))"));
    }

    // Re-allow writes to the policy's explicitly allowed write paths. These
    // come after the baseline so they win the last-match-wins evaluation.
    for path in &policy.fs_write {
        let p = sbpl_escape(&path.to_string_lossy());
        lines.push(format!("(allow file-write* (subpath \"{p}\"))"));
    }

    // Deny reads (and keep an explicit write-deny) on sensitive paths.
    // Emitted AFTER the write allows: SBPL is last-match-wins, so a denied
    // path nested inside a granted write subtree (e.g. the agent's own
    // profile.yaml under agent_home — issue #712) only stays denied if the
    // deny comes later. fs_deny overriding fs_read/fs_write is the field's
    // documented contract (see `SandboxPolicy::fs_deny`).
    //
    // Issue #007: the write-only self-protected files (`profile.yaml`, and the
    // public verification material) are write-denied only, so the read deny is
    // skipped for them. The kernel must agree with the tool gate here — if SBPL
    // still denied the read, `read_file` would allow it and the agent would
    // get a bare EPERM with no explanation, which is the failure mode the tool
    // gate exists to prevent.
    let write_only: Vec<PathBuf> = crate::sandbox::policy::SELF_PROTECTED_WRITE_ONLY
        .iter()
        .map(|f| policy.launch_chain.agent_self_home().join(f))
        .collect();
    for path in &policy.fs_deny {
        let p = sbpl_escape(&path.to_string_lossy());
        if !write_only.contains(path) {
            lines.push(format!("(deny file-read* (subpath \"{p}\"))"));
        }
        lines.push(format!("(deny file-write* (subpath \"{p}\"))"));
    }

    // Launch chain, in three tiers (spec 2026-08-11). SBPL is last-match-wins,
    // so ordering is the mechanism: deny the whole agents tree (siblings'
    // profiles + signing keys, and names not created yet — the regression a
    // path list cannot catch), re-allow this agent's own home, then re-assert
    // the SELF_PROTECTED_AGENT_FILES denies — the fs_deny
    // emission above is overridden by the re-allow and must land last. The
    // same holds for user fs_deny paths inside the own home (#2156), which
    // are re-asserted right after.
    for path in policy.launch_chain.deny_paths() {
        let p = sbpl_escape(&path.to_string_lossy());
        lines.push(format!("(deny file-write* (subpath \"{p}\"))"));
    }
    let own = sbpl_escape(&policy.launch_chain.agent_self_home().to_string_lossy());
    lines.push(format!("(allow file-write* (subpath \"{own}\"))"));
    for f in crate::sandbox::policy::SELF_PROTECTED_AGENT_FILES {
        let p = sbpl_escape(
            &policy
                .launch_chain
                .agent_self_home()
                .join(f)
                .to_string_lossy(),
        );
        // #007: reads are re-asserted only for `identity.key` — holding it is
        // signing authority. The write-only set (own profile, own public key
        // material) is readable: reading escalates nothing, and peers must
        // read the public half to verify this agent at all.
        if !crate::sandbox::policy::SELF_PROTECTED_WRITE_ONLY.contains(&f) {
            lines.push(format!("(deny file-read* (subpath \"{p}\"))"));
        }
        lines.push(format!("(deny file-write* (subpath \"{p}\"))"));
    }

    // User fs_deny under this agent's own home (#2156). The fs_deny block
    // above lands before the own-home re-allow, so last-match-wins undid the
    // write deny for any path inside the home. Re-assert it here. Writes only:
    // nothing between here and the fs_deny block re-allows reads. The home
    // itself and its ancestors are excluded — sealing them would stop the
    // runtime writing its own home, which is why the re-allow exists. The
    // self-protected files were re-denied by the loop just above.
    let own_home = policy.launch_chain.agent_self_home();
    for path in &policy.fs_deny {
        let self_protected = crate::sandbox::policy::SELF_PROTECTED_AGENT_FILES
            .iter()
            .any(|f| own_home.join(f) == *path);
        if path.starts_with(own_home) && path != own_home && !self_protected {
            let p = sbpl_escape(&path.to_string_lossy());
            lines.push(format!("(deny file-write* (subpath \"{p}\"))"));
        }
    }

    // Sibling signing keys (#850). The launch chain denies WRITES on the agents
    // tree and re-allows this agent's own home; neither is a read deny, so
    // until this loop existed any agent could read any other agent's
    // `identity.key` — enough to forge that agent's signed channel events with
    // no write at all. `protects_read` had encoded the rule since the launch
    // chain landed; nothing emitted it into a profile.
    //
    // Emitted LAST, so last-match-wins cannot let the own-home re-allow above
    // reopen them. Deliberately NOT a subtree deny on `agents`: verifying a
    // peer's events reads `identity.pub` and `rotations.jsonl` from that peer's
    // home, and denying those fail-closes every multi-agent channel.
    // The user's credential store (#850). Fixed subtrees, so unlike the
    // sibling keys below there is no enumeration and no after-seal gap.
    // Emitted with the same last-match-wins reasoning: after every allow.
    // Nothing after this block may emit an `allow file-write*`: it would beat
    // these denies and a user `fs_deny` alike (spec R7-1). The one exception
    // is the PTY block below, and it re-asserts every user `fs_deny` it could
    // reach right after itself.
    for p in policy.launch_chain.credential_paths() {
        let p = sbpl_escape(&p.to_string_lossy());
        lines.push(format!("(deny file-read* (subpath \"{p}\"))"));
    }
    for p in credential_write_denies(policy) {
        let p = sbpl_escape(&p.to_string_lossy());
        lines.push(format!("(deny file-write* (subpath \"{p}\"))"));
    }
    lines.extend(compress_store_denies(&policy.launch_chain));
    lines.extend(pty_session_denies(&policy.launch_chain));
    lines.extend(user_tty_read_denies());

    // Agent-owned PTYs: after the user-tty read deny, or last-match-wins
    // refuses the agent's own slave and `openpty` fails with EPERM. Safe
    // there because the slave grant requires the PTY extension, which only
    // a slave this process allocated carries; the user's ttys stay denied.
    if policy.pty {
        lines.extend(pty_allow_rules());
        lines.extend(user_dev_denies(policy));
    }

    // No-delete paths (#2582): writable, but unlink/rmdir is refused whatever
    // spelling the agent uses. Last-match-wins, so this must follow every
    // `allow file-write*` above — including the own-home re-allow — or that
    // allow would hand the unlink right back.
    for p in &policy.fs_no_delete {
        let p = sbpl_escape(&p.to_string_lossy());
        lines.push(format!("(deny file-write-unlink (subpath \"{p}\"))"));
    }

    // Process-exec restrictions. Under `(allow default)` any binary is
    // spawnable unless explicitly denied. When spawn_mode is not `Any`
    // (i.e. Allowlist, None, or Strict), deny all exec by default and
    // re-allow: the policy's own fs_exec dirs, each individually-resolved
    // spawn_allowed_paths binary by exact path-literal, and
    // spawn_allowed_prefixes subpaths. `Allowlist` and `None` additionally
    // re-allow the standard system exec locations (shell interpreter +
    // coreutils, needed for MCP spawn / shell tools to keep functioning) --
    // `Strict` deliberately skips that exemption (see the
    // `MACOS_SYSTEM_EXEC_PATHS` doc comment): only the shell binary
    // auto-seeded into `spawn_allowed_paths` by
    // `SandboxPolicy::from_entitlements` plus the profile's own allowlist
    // remain exec'able. `Any` emits no exec clauses at all, falling through
    // to the top-level `(allow default)`.
    if policy.spawn_mode != SpawnMode::Any {
        lines.push("(deny process-exec* (subpath \"/\"))".to_string());

        if policy.spawn_mode != SpawnMode::Strict {
            for p in MACOS_SYSTEM_EXEC_PATHS {
                lines.push(format!("(allow process-exec* (subpath \"{p}\"))"));
            }
        }

        for path in &policy.fs_exec {
            let p = sbpl_escape(&path.to_string_lossy());
            lines.push(format!("(allow process-exec* (subpath \"{p}\"))"));
        }

        for path in &policy.spawn_allowed_paths {
            let p = sbpl_escape(&path.to_string_lossy());
            lines.push(format!("(allow process-exec* (path-literal \"{p}\"))"));
        }

        // Issue 17: a resolved spawn_allowed_paths literal is often just one
        // entry point into a directory tree of siblings the tool needs at
        // runtime (rustup toolchain `bin/` siblings like `cargo`/`rustc`
        // invoked via shims, a Homebrew keg's `libexec/git-core` helpers, or
        // the Xcode Command Line Tools `usr/bin` tree). spawn_allowed_prefixes
        // grants exec on the whole containing directory (package/toolchain
        // root, or immediate parent when that root would be too broad) so
        // those siblings work without allowlisting every binary individually.
        for path in &policy.spawn_allowed_prefixes {
            let p = sbpl_escape(&path.to_string_lossy());
            lines.push(format!("(allow process-exec* (subpath \"{p}\"))"));
        }

        // #2317: the `mur` CLI sits in an exec directory granted above, but a
        // directory grant is not consent to run it. Last match wins, so these
        // literals close it again; an explicit allowlist entry is never here.
        for path in policy.mur_cli_exec_denies() {
            let p = sbpl_escape(&path.to_string_lossy());
            lines.push(format!("(deny process-exec* (path-literal \"{p}\"))"));
        }
    }

    // Network restrictions. NOTE: macOS SBPL `remote tcp` only accepts `*` or
    // `localhost` as the host — a hostname like "api.anthropic.com:443" is a
    // hard parse error that fails sandbox_init for the WHOLE profile (silent
    // fail-open). So we restrict by PORT here (host `*`) and delegate hostname
    // allowlisting to the HostGuard reqwest layer.
    //
    // macOS resolves hostnames by talking to mDNSResponder over this UNIX
    // socket, which is itself a `network-outbound` op. Under a blanket deny it
    // must be re-allowed or ALL name resolution fails — every external host
    // errors with "Could not resolve host", so only loopback IPs (which need
    // no DNS) are reachable. HostGuard still gates which hostnames the
    // runtime client resolves; this restores resolution only, not arbitrary
    // egress (TCP stays port-gated). Hoisted so both the empty-ports
    // (ProxyOnly/Off) and non-empty arms below can reference it.
    const MDNSRESPONDER_SOCKET: &str = "/private/var/run/mDNSResponder";
    match &policy.net_allow_ports {
        None => { /* Unrestricted: (allow default) covers outbound. */ }
        Some(ports) if ports.is_empty() => {
            lines.push("(deny network-outbound)".to_string());
            // ProxyOnly / loopback-only: no general `*:port`, but still allow
            // name resolution + the loopback carve-outs (cc-proxy LLM + egress
            // proxy) so the worker can reach its proxies. Mirrors the loopback
            // part of the `Some(non-empty)` arm below. When there are no
            // loopback ports either, this is true Off: deny all outbound TCP.
            if !policy.net_allow_loopback_ports.is_empty() {
                lines.push(format!(
                    "(allow network-outbound (remote unix-socket (path-literal \"{MDNSRESPONDER_SOCKET}\")))"
                ));
                push_unix_socket_allows(&mut lines, policy);
                // Family per port; see `loopback_tcp_rule`.
                for port in &policy.net_allow_loopback_ports {
                    lines.push(loopback_tcp_rule(policy, *port));
                }
            }
        }
        Some(ports) => {
            lines.push("(deny network-outbound)".to_string());
            lines.push(format!(
                "(allow network-outbound (remote unix-socket (path-literal \"{MDNSRESPONDER_SOCKET}\")))"
            ));
            // Scoped AF_UNIX carve-out (see unix_socket_allow_paths doc): peer
            // agent.sock dialing under <mur_home>/agents, the scratch dir, and
            // MUR's own /tmp/mur-<uuid>.sock fallback. Does NOT widen general network-outbound access —
            // TCP stays port-gated by the loop below.
            push_unix_socket_allows(&mut lines, policy);
            for port in ports {
                lines.push(format!(
                    "(allow network-outbound (remote tcp \"*:{port}\"))"
                ));
            }
            for port in &policy.net_allow_loopback_ports {
                lines.push(loopback_tcp_rule(policy, *port));
            }
        }
    }

    lines.join("\n")
}

/// Spec 2026-12-06 D4 (macOS part): no path open of a pseudo-terminal slave.
/// Without this an agent can `open("/dev/ttys000", O_RDONLY)` and race the
/// user's shell for keystrokes (write is already refused by the baseline).
/// Emitted for every agent, after every read allow.
///
/// Scope, exactly: this refuses opening `/dev/ttysN` by path. It does not
/// touch a tty fd the agent already holds — its own inherited stdio, or the
/// controlling terminal of a runtime started in the foreground of a shell —
/// because SBPL checks path opens, not existing fds. The aliases that reach a
/// terminal under another name are in [`USER_TTY_ALIASES`].
pub(crate) const USER_TTY_REGEX: &str = r"^/dev/ttys[0-9]+$";

/// Paths that reach a terminal without naming its slave (#3037). `/dev/tty` is
/// the caller's controlling terminal, which for a runtime started in the
/// foreground is the user's shell; `/dev/console` is the system console.
///
/// Denied under `processes.pty` too: the path does not say whose terminal is
/// behind it. A program on an agent-owned PTY uses its stdio or the slave path.
pub(crate) const USER_TTY_ALIASES: [&str; 2] = ["/dev/tty", "/dev/console"];

fn user_tty_read_denies() -> Vec<String> {
    let slaves = format!("(deny file-read* (regex #\"{USER_TTY_REGEX}\"))");
    let aliases = USER_TTY_ALIASES
        .iter()
        .map(|p| format!("(deny file-read* (literal \"{p}\"))"));
    std::iter::once(slaves).chain(aliases).collect()
}

/// Sandbox extension the kernel attaches to a slave the process itself
/// allocated through `/dev/ptmx`. Requiring it is what keeps the slave grant
/// off terminals this agent did not open (Apple's `application.sb` shape).
pub(crate) const PTY_EXTENSION: &str = "com.apple.sandbox.pty";

/// Rules for `processes.pty`. No bare `ttys` grant: without the extension
/// any slave, including the user's terminal, would be writable.
pub(crate) fn pty_allow_rules() -> [String; 3] {
    [
        "(allow pseudo-tty)".to_string(),
        "(allow file-read* file-write* file-ioctl (literal \"/dev/ptmx\"))".to_string(),
        format!(
            "(allow file-read* file-write* file-ioctl (require-all (regex #\"{USER_TTY_REGEX}\") (extension \"{PTY_EXTENSION}\")))"
        ),
    ]
}

/// Device root every PTY allow lives under (`/dev/ptmx`, `/dev/ttysN`).
const PTY_DEV_ROOT: &str = "/dev";

/// User `fs_deny` paths the PTY allows could override, re-asserted after
/// them so an explicit deny still wins (last-match-wins). Only `/dev` and
/// paths inside it: re-asserting anything else here would also undo the
/// own-home re-allow above.
fn user_dev_denies(policy: &SandboxPolicy) -> Vec<String> {
    let dev = Path::new(PTY_DEV_ROOT);
    policy
        .fs_deny
        .iter()
        .filter(|p| p.starts_with(dev))
        .flat_map(|path| {
            let p = sbpl_escape(&path.to_string_lossy());
            [
                format!("(deny file-read* (subpath \"{p}\"))"),
                format!("(deny file-write* (subpath \"{p}\"))"),
            ]
        })
        .collect()
}

/// SBPL's `localhost` host means "any address of THIS machine", not just
/// 127.0.0.1. Measured on macOS with `sandbox-exec` (#2541):
///
/// - IPv4: the host's own LAN address on the port is let through; the LAN
///   gateway and public IPs are denied with `EPERM`. No other host is
///   reachable.
/// - IPv6: the match drops the scope id. `fe80::1%<any interface>` matches
///   as if it were lo0's own `fe80::1%lo0`, so a LAN peer holding the
///   link-local address `fe80::1` is reachable on the port. Other link-local
///   addresses, ULA (`fd00::/8`) and global IPv6 are denied with `EPERM`.
///
/// So a port is emitted as `tcp4` unless its client may dial `::1` (a base
/// URL naming `localhost` or `[::1]`, recorded in
/// `net_allow_loopback_v6_ports`). Only those ports keep `tcp` and accept the
/// `fe80::1` peer.
///
/// The SBPL allow for one loopback carve-out port.
fn loopback_tcp_rule(policy: &SandboxPolicy, port: u16) -> String {
    let family = if policy.net_allow_loopback_v6_ports.contains(&port) {
        "tcp"
    } else {
        "tcp4"
    };
    format!("(allow network-outbound (remote {family} \"localhost:{port}\"))")
}

/// See [`super::current_process_sealed`]. The kernel query lives in
/// `mur_common::presence` so consent gates in `mur-core` share it.
pub(super) fn current_process_sealed() -> bool {
    mur_common::presence::process_sealed()
}

unsafe extern "C" {
    fn sandbox_init_with_parameters(
        profile: *const libc::c_char,
        flags: u64,
        parameters: *const *const libc::c_char,
        errorbuf: *mut *mut libc::c_char,
    ) -> libc::c_int;

    fn sandbox_free_error(errorbuf: *mut libc::c_char);
}
#[cfg(test)]
mod exec_deny_tests;
#[cfg(test)]
mod loopback_family_tests;
#[cfg(test)]
mod no_delete_tests;
#[cfg(test)]
mod own_home_deny_tests;
#[cfg(test)]
mod pty_session_tests;
#[cfg(test)]
mod pty_tests;
#[cfg(test)]
mod strict_e2e_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tty_deny_tests;
#[cfg(test)]
mod write_deny_tests;
