use mur_common::agent::{Entitlements, NetworkOutboundMode, SpawnMode};
#[cfg(not(target_os = "windows"))]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

mod build;
mod deny_carve;
mod elf_interp;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use elf_interp::test_elf64_with_interp;
mod exec_deny;
pub(crate) mod exec_files;
mod link_trust;
mod no_delete;
pub use no_delete::NO_DELETE_SUPPORTED;
#[cfg_attr(not(target_os = "linux"), allow(unused_imports))]
pub(crate) use no_delete::{resolve_no_delete, split_no_delete_grants};
pub mod exec_reach;
#[cfg_attr(not(target_os = "linux"), allow(unused_imports))]
pub(crate) use exec_deny::split_exec_grants;
pub use exec_reach::{ExecBackend, ExecReach};
pub use widen::LoopbackGrant;
mod spawn;
mod symlink_walk;
mod widen;

use deny_carve::{partition_against_denies, record_deny_drops};

/// Whether the kernel backend can close a path inside a grant. macOS SBPL can
/// (a `deny` emitted after the allows wins); Landlock is a pure allow-list and
/// cannot, so on Linux a grant overlapping a user `fs_deny` is dropped whole
/// instead (#2160).
const DENY_CARVES_GRANTS: bool = !cfg!(target_os = "linux");

#[cfg(test)]
mod tests;

/// General TCP ports a `Restricted` profile opens (`*:port`; hostnames still
/// gated by the app-layer HostGuard). Also the set the runtime SELF profile
/// regains under ProxyOnly when it hosts the in-process egress proxy — the
/// proxy's upstream dials are the one legitimate general egress of the
/// runtime process (see `SandboxPolicy::allow_in_process_proxy_upstream`).
pub const RESTRICTED_GENERAL_PORTS: [u16; 4] = [80, 443, 8080, 8443];

/// Files under the agent's own home dir that are ALWAYS denied, regardless
/// of what the entitlements grant (issue #712, fail-closed): `profile.yaml`
/// is the agent's own entitlements source and `identity.key` its signing
/// identity — an agent that can rewrite either and self-restart escalates
/// past every other control (observed live, 2026-07-16).
///
/// `identity.pub` and `rotations.jsonl` are the key other parties verify this
/// agent against (`mur_channel::sign::resolve_writer_pubkey` reads the chain
/// first, then falls back to the pubkey). For the router agent that key is the
/// human's authority: a HITL answer releases a gate only if it verifies against
/// it (`hitl::authority::is_human_authority`). Replacing either file with a
/// key the agent generated itself lets it sign its own approvals, and
/// `verify_chain` has no trust anchor, so a planted chain passes. Nothing in
/// the runtime writes either file after the seal — `mur agent create` and
/// `mur agent rekey` do, from the user's shell.
///
/// `ssh` holds the host keys the user confirmed. An agent that can add one
/// decides for itself which host is the real one. Only `mur agent ssh`, run by
/// the user, writes there.
///
/// The rest of agent_home stays writable (running.lock, running.sentinel,
/// stderr.log). Shared with the tool-level entitlement gate
/// (`tools::fs_policy`) so the kernel profile and the file tools deny the same
/// set. Which of these stay READABLE is [`SELF_PROTECTED_WRITE_ONLY`].
pub const SELF_PROTECTED_AGENT_FILES: [&str; 5] = [
    "profile.yaml",
    "identity.key",
    "identity.pub",
    "rotations.jsonl",
    mur_common::agent::SSH_DIR,
];

/// The subset of [`SELF_PROTECTED_AGENT_FILES`] denied for WRITE only.
///
/// `profile.yaml` (issue #007): reading its own entitlements escalates nothing
/// and is how the agent explains its limits. `identity.pub` and
/// `rotations.jsonl` are public verification material: peers and the runtime
/// itself read them to verify this agent's signed events, and a read deny
/// would fail-close every channel it writes to. `ssh` is read by the agent's
/// own ssh. `identity.key` is absent — it
/// stays read-denied, because holding it is signing authority.
///
/// One list for both enforcement points, so the SBPL profile and the file-tool
/// read gate cannot disagree about what is readable.
pub const SELF_PROTECTED_WRITE_ONLY: [&str; 4] = [
    "profile.yaml",
    "identity.pub",
    "rotations.jsonl",
    mur_common::agent::SSH_DIR,
];

/// Expand a `~`-relative entitlement path the way the sandbox builder does.
///
/// Public because a grant only takes effect if the path exists when the
/// profile is sealed (see the dead-grant drop below). `mur agent perm ...` and
/// `mur agent doctor` must test the *same* path the kernel will, or they end
/// up confidently reporting on a path the sandbox never saw.
pub fn expand_entitlement_path(s: &str) -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    if let Some(rest) = s.strip_prefix("~/") {
        home.join(rest)
    } else if s == "~" {
        home
    } else {
        PathBuf::from(s)
    }
}

/// [`SandboxPolicy::name_unredirectable`] against `writable`, the write
/// grants as configured plus their resolved targets ([`with_resolved_aliases`]).
fn name_unredirectable_under(p: &Path, writable: &[PathBuf]) -> bool {
    let Some(walked) = symlink_walk::walk_symlinks(p) else {
        return false;
    };
    let mut forms = vec![p.to_path_buf(), walked.real];
    forms.extend(walked.crossed);
    !forms
        .iter()
        .any(|f| writable.iter().any(|w| f.starts_with(w)))
}

/// Append the resolved form of every path that differs from it, once.
///
/// Seatbelt evaluates `subpath` against the RESOLVED path, so a grant named by
/// a symlink (a relocated cache, a `/tmp` path) matched nothing and every
/// access under it was denied without a hint. The link path is kept as well:
/// Landlock and the tool-level gate compare the name as written. Paths that do
/// not resolve (a dead deny entry) are left as they are.
///
/// It also feeds the Linux exec judge ([`SandboxPolicy::with_exec_judge`]), which
/// compares the configured write paths and their resolved targets.
pub(crate) fn with_resolved_aliases(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = paths.clone();
    for p in &paths {
        if let Ok(real) = std::fs::canonicalize(p)
            && real != *p
            && !out.contains(&real)
        {
            out.push(real);
        }
    }
    out
}

/// Resolved, OS-ready sandbox policy derived from agent entitlements.
/// All paths are absolute (tilde expanded). All fields are ready to
/// feed directly to Landlock / SBPL / Job Object APIs.
#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    /// Filesystem grants that were discarded while building this policy, so
    /// the kernel never received them however they read in `profile.yaml`.
    pub dropped: Vec<mur_common::agent::DroppedGrant>,
    /// Paths the process may read (not write).
    pub fs_read: Vec<PathBuf>,
    /// Paths the process may read AND write.
    pub fs_write: Vec<PathBuf>,
    /// The per-agent scratch dir (`<mur_home>/tmp/<agent>`) when it was
    /// granted — children (bash, MCP servers) get it as `TMPDIR`/`TMP`/`TEMP`.
    /// `None` when the path could not be derived (already logged once).
    pub scratch_dir: Option<PathBuf>,
    /// Paths that are explicitly denied (override fs_read/fs_write).
    ///
    /// Per platform: macOS emits these as `deny` clauses after every allow, so
    /// they win over any grant. Linux (Landlock) cannot carve a deny out of a
    /// grant, so a user grant overlapping one is dropped whole at build time;
    /// a deny inside a runtime-owned grant (own home, system paths) is
    /// recorded in `dropped` as not kernel-enforced (#2160).
    pub fs_deny: Vec<PathBuf>,
    /// Paths whose contents may be written but not unlinked or removed
    /// (#2582), from `entitlements.filesystem.no_delete`. macOS emits a
    /// `deny file-write-unlink` after every allow; Linux splits the write
    /// grants that reach one (see `no_delete.rs`). Empty by default.
    pub fs_no_delete: Vec<PathBuf>,
    /// Directories containing executable binaries the process may exec.
    pub fs_exec: Vec<PathBuf>,
    /// The agent's process-spawn policy (allowlist / any / none), from
    /// entitlements.processes.spawn.mode.
    pub spawn_mode: SpawnMode,
    /// LITERAL exec grants (Issue 17): every absolute, canonicalized path
    /// resolved from `entitlements.processes.spawn.allowed` bare binary
    /// names, searched across [`crate::exec_dirs::standard_exec_dirs`],
    /// [`system_exec_paths`], and (existence-checked) the active
    /// Xcode/CommandLineTools developer dirs. An entry may resolve to
    /// MULTIPLE literal paths (e.g. the same binary name present under
    /// both Homebrew and the developer tools). Entries that resolve to
    /// nothing are dropped with a warning — fail-closed for that one
    /// binary, never fail-open for the whole profile.
    pub spawn_allowed_paths: Vec<PathBuf>,
    /// PREFIX exec grants (Issue 17) derived from `spawn_allowed_paths`:
    /// for each literal match, the enclosing package/toolchain directory
    /// (the binary's parent, or grandparent when the parent is literally
    /// named `bin`) — e.g. a Homebrew keg's prefix (covering sibling
    /// `libexec/git-core`, `lib`) or a rustup toolchain directory (covering
    /// sibling `lib`, `libexec`). Never a filesystem root, `/usr`, `/opt`,
    /// `/opt/homebrew`, the home directory, or a top-level `/Volumes/<name>`
    /// mount — those are guarded back down to just the binary's own parent
    /// dir, since granting exec over the whole prefix there would be far
    /// broader than the single allowlisted binary. Consumed by
    /// `macos::build_sbpl_profile` as `subpath` (not `path-literal`) allow
    /// clauses, so a toolchain's helper binaries keep working without each
    /// one being individually allowlisted.
    pub spawn_allowed_prefixes: Vec<PathBuf>,
    /// Outbound TCP ports that are allowed. `None` = allow all; `Some([])` = deny all.
    pub net_allow_ports: Option<Vec<u16>>,
    /// Loopback-only TCP port carve-outs (e.g. the in-runtime egress proxy's
    /// listener). Emitted as `remote tcp "localhost:{port}"` on macOS SBPL;
    /// on Linux Landlock (port-only, no host scoping) as a plain
    /// `NetPort ConnectTcp` rule. Only populated in Restricted mode — see
    /// `allow_loopback_ports`.
    pub net_allow_loopback_ports: Vec<u16>,
    /// The subset of `net_allow_loopback_ports` that must also be reachable
    /// over IPv6. macOS emits these as `tcp` and the rest as `tcp4`; see
    /// [`LoopbackGrant`] for why IPv6 is opt-in. Ignored on Linux.
    pub net_allow_loopback_v6_ports: Vec<u16>,
    /// True when the posture permits loopback carve-outs (Restricted +
    /// ProxyOnly) but NOT Off/Unrestricted. This is the signal that
    /// distinguishes a ProxyOnly `net_allow_ports = Some([])` (deny general TCP,
    /// allow the loopback proxies) from an Off `Some([])` (deny everything) —
    /// the two are identical in `net_allow_ports`. Set by `from_entitlements`;
    /// consulted by `allow_extra_ports` / `allow_loopback_ports`.
    pub net_loopback_allowed: bool,
    /// Outbound hostnames for the reqwest guard layer.
    /// `None` = allow all (Unrestricted). `Some([])` = deny all (Off).
    pub net_allow_hosts: Option<Vec<String>>,
    /// Memory limit in megabytes (for Windows Job Object).
    pub memory_limit_mb: Option<u64>,
    /// MUR's own launch chain: the files that decide what starts next and
    /// with what authority (spec 2026-08-11). macOS emits it as three
    /// ordering tiers in SBPL; Linux drops any overlapping grant fail-closed.
    /// Set from `agent_home` in `from_entitlements`.
    pub launch_chain: crate::sandbox::launch_chain::LaunchChain,
    /// Write grants that overlap the launch chain and were dropped whole,
    /// fail-closed: Landlock cannot carve them (Linux), so they never reached
    /// the kernel. Read by `mur agent runtime-doctor` to report what the
    /// sandbox neutralised (spec 2026-08-11).
    pub dropped_grants: Vec<PathBuf>,
    /// Read grants dropped whole for overlapping the credential store or a
    /// sibling's signing key. Read counterpart of `dropped_grants`; same
    /// fail-closed rule, reported by `mur agent doctor`.
    pub dropped_read_grants: Vec<PathBuf>,
    /// True when this agent is `fleet_run`-enabled, so `<mur_home>/conversations`
    /// in `fs_write` is the fleet runner's own grant. The macOS emitter then
    /// omits its capture-store write-deny; otherwise that deny lands after
    /// every allow and keeps the store closed. Recorded because the grant is a
    /// plain `fs_write` entry, indistinguishable from a hand-written one.
    pub fleet_conversations_grant: bool,
    /// `entitlements.processes.pty`: the agent may allocate pseudo-terminals.
    /// macOS adds the extension-scoped PTY rules; Linux never gets a path
    /// grant and starts a PTY broker instead (`sandbox::pty_broker`).
    pub pty: bool,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        SandboxPolicy {
            fs_read: Vec::new(),
            fs_write: Vec::new(),
            scratch_dir: None,
            fs_deny: Vec::new(),
            fs_no_delete: Vec::new(),
            fs_exec: Vec::new(),
            spawn_mode: SpawnMode::Allowlist,
            spawn_allowed_paths: Vec::new(),
            spawn_allowed_prefixes: Vec::new(),
            net_allow_ports: None,
            net_allow_loopback_ports: Vec::new(),
            net_allow_loopback_v6_ports: Vec::new(),
            net_loopback_allowed: false,
            net_allow_hosts: None,
            memory_limit_mb: None,
            launch_chain: crate::sandbox::launch_chain::LaunchChain::default(),
            dropped: Vec::new(),
            dropped_grants: Vec::new(),
            dropped_read_grants: Vec::new(),
            fleet_conversations_grant: false,
            pty: false,
        }
    }
}

impl SandboxPolicy {
    /// The `mur` CLI files this policy must refuse to exec even though an
    /// `fs_exec` directory contains them (#2317). See [`exec_deny`]. SBPL
    /// read and write grants never carry exec, so only `fs_exec` reaches.
    pub(crate) fn mur_cli_exec_denies(&self) -> Vec<PathBuf> {
        self.exec_denies_reached_by(&self.fs_exec)
    }

    /// Paths Landlock grants `Execute` (+ read) on, besides `fs_read`/`fs_write`:
    /// [`Self::exec_grant_dirs`] then [`Self::exec_grant_files`].
    ///
    /// The vector is the same shape in every mode (#2912): Strict differs
    /// only in that `fs_exec` is empty and read/write rules lose `Execute`
    /// ([`Self::landlock_read_write_exec`]). `Any` gets these grants too —
    /// Landlock still handles `Execute` there, so on Linux `Any` is bounded
    /// by this list plus the read/write grants, not unrestricted as on macOS.
    pub(crate) fn exec_grants(&self) -> Vec<PathBuf> {
        let mut grants = self.exec_grant_dirs();
        for p in self.exec_grant_files() {
            if !grants.contains(&p) {
                grants.push(p);
            }
        }
        grants
    }

    /// Directory exec rules: `fs_exec` plus the allowlist prefixes — the
    /// `subpath` reach `macos::exec_permitted` grants outside `Any` (#2904),
    /// so an `allowed_dirs` prefix is executable on both backends without
    /// also being a read or write grant.
    pub(crate) fn exec_grant_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = self.fs_exec.clone();
        for p in &self.spawn_allowed_prefixes {
            if !dirs.contains(p) {
                dirs.push(p.clone());
            }
        }
        dirs
    }

    /// File exec rules: each allowlisted literal plus its ELF interpreter,
    /// as [`exec_files::report_exec_files`] predicts them.
    ///
    /// Landlock checks `Execute` on the loader as well as the binary. Strict
    /// read grants carry no `Execute`, so there the interpreter must be named;
    /// outside Strict it is named too (#2912), so a binary with a custom
    /// loader outside every read grant still starts. Binaries reached only
    /// through a directory grant get no such help: their loader must sit
    /// under a grant carrying `Execute` (the read grants, outside Strict),
    /// and one that does not fails closed. `linux::apply_linux` installs
    /// these through [`exec_files::open_exec_files`]: one open per literal,
    /// skipped unless it is a regular file, never widened to a directory
    /// (#2911), and an interpreter only from a literal that was installed.
    ///
    /// Read off the same judgement and the same `mur` CLI deny as the
    /// install (#2924), so a denied file is not reported as reachable.
    pub(crate) fn exec_grant_files(&self) -> Vec<PathBuf> {
        self.exec_grant_files_under(&self.landlock_exec_denies())
    }

    /// [`Self::exec_grant_files`] under an explicit `deny`. The deny itself
    /// is computed from the reach *before* it ([`Self::landlock_exec_denies`]
    /// passes `&[]`), which is what breaks the cycle between the two.
    fn exec_grant_files_under(&self, deny: &[PathBuf]) -> Vec<PathBuf> {
        self.with_exec_judge(|judge| {
            exec_files::report_exec_files(&self.spawn_allowed_paths, deny, judge)
        })
    }

    /// Run `f` with the one [`exec_files::ExecJudge`] this policy answers
    /// with, so the install and the report cannot be handed different ones.
    pub(crate) fn with_exec_judge<R>(&self, f: impl FnOnce(&exec_files::ExecJudge<'_>) -> R) -> R {
        let readable_roots = self.exec_readable_roots();
        let executable_roots = self.exec_executable_roots();
        // Resolved once per judge, not once per name asked (#2931 qa review).
        let writable = with_resolved_aliases(self.fs_write.clone());
        let unredirectable = |p: &Path| name_unredirectable_under(p, &writable);
        let readable = |p: &Path| readable_roots.iter().any(|r| p.starts_with(r));
        let executable = |p: &Path| executable_roots.iter().any(|r| p.starts_with(r));
        let grantable = |p: &Path| self.exec_file_grantable(p);
        f(&exec_files::ExecJudge {
            unredirectable: &unredirectable,
            readable: &readable,
            executable: &executable,
            grantable: &grantable,
        })
    }

    /// Every directory grant the kernel installs with `ReadFile`, in each
    /// spelling: the (already partitioned) read grants, the write grants
    /// Landlock keeps, and the exec directories (`Execute | ReadFile |
    /// ReadDir` — the `mur` CLI carve-out strips only `Execute`). A file
    /// under one of these is readable to the agent without any literal rule,
    /// so binding a redirectable literal to it adds no read reach (#2931).
    /// `fs_write` is partitioned here because, unlike for
    /// [`Self::name_unredirectable`], a superset would wrongly say yes.
    fn exec_readable_roots(&self) -> Vec<PathBuf> {
        let (writable, _) = self.launch_chain.partition_grants(&self.fs_write);
        let roots: Vec<PathBuf> = [self.fs_read.clone(), writable, self.exec_grant_dirs()]
            .into_iter()
            .flatten()
            .collect();
        with_resolved_aliases(roots)
    }

    /// The directory grants the kernel installs with both `ReadFile` and
    /// `Execute`: in Strict the exec directories alone, since read and write
    /// grants lose `Execute` there ([`Self::landlock_read_write_exec`]);
    /// otherwise the same set as [`Self::exec_readable_roots`]. A name that
    /// opens a *different* file than it spells must land under one of these,
    /// or the rule's `Execute` would make a readable file executable (#2965).
    fn exec_executable_roots(&self) -> Vec<PathBuf> {
        if self.landlock_read_write_exec() {
            return self.exec_readable_roots();
        }
        with_resolved_aliases(self.exec_grant_dirs())
    }

    /// Whether the agent cannot redirect `p`: no write grant reaches it. `p` is
    /// compared as written, resolved, and at each symlink it crosses; each
    /// grant as configured and resolved. Asked of an allowlisted literal
    /// (may it name its ELF interpreter?) and of any exec file name (may its
    /// rule bind a file not already readable? — `exec_files::redirected`).
    /// A literal the agent can rewrite would let it choose its `PT_INTERP`, and the
    /// interpreter rule carries `ReadFile` (#2921). `fs_write` here is the
    /// pre-partition list, a superset of what the kernel installs, so this
    /// can only refuse more.
    ///
    /// Every name crossed on the way counts, not just both ends: `literal ->
    /// work/hop -> /usr/tool` is redirectable through `work/hop`, and
    /// `literal -> work/d/../../usr/tool` through `work/d` (#2931 review).
    /// A path that cannot be walked is not trusted.
    pub(crate) fn name_unredirectable(&self, p: &Path) -> bool {
        name_unredirectable_under(p, &with_resolved_aliases(self.fs_write.clone()))
    }

    /// Whether an exec file rule — an allowlisted literal or the ELF
    /// interpreter read from one — may be installed: not inside a
    /// read-protected credential path. The rule carries `ReadFile`, so
    /// neither an allowlist entry nor a doctored `PT_INTERP` may become a
    /// read grant the read partition would have dropped.
    pub(crate) fn exec_file_grantable(&self, p: &Path) -> bool {
        !self
            .launch_chain
            .partition_read_grants(&[p.to_path_buf()])
            .0
            .is_empty()
    }

    /// Whether Landlock's `fs_read` / `fs_write` rules may carry `Execute`.
    /// Not under Strict (#2343): those rights are additive, so a readable
    /// `/usr` or a writable project dir would reopen every binary in it, and
    /// strict exec must come from [`Self::exec_grants`] alone — the same
    /// boundary the SBPL `Strict` arm draws, where read and write grants
    /// never carry exec.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn landlock_read_write_exec(&self) -> bool {
        self.spawn_mode != SpawnMode::Strict
    }

    /// [`Self::mur_cli_exec_denies`] for Landlock, whose read and write
    /// rights include `Execute`: every grant source reaches.
    pub(crate) fn landlock_exec_denies(&self) -> Vec<PathBuf> {
        // The literal files enter as they stand *before* this deny — the
        // report under it is computed from this list (#2924).
        let reach: Vec<PathBuf> = [
            self.exec_grant_dirs(),
            self.exec_grant_files_under(&[]),
            self.fs_read.clone(),
            self.fs_write.clone(),
        ]
        .into_iter()
        .flatten()
        .collect();
        self.exec_denies_reached_by(&reach)
    }

    fn exec_denies_reached_by(&self, reach: &[PathBuf]) -> Vec<PathBuf> {
        exec_deny::mur_cli_exec_denies(
            self.spawn_mode,
            reach,
            &self.spawn_allowed_paths,
            Some(&crate::exec_dirs::mur_cli()),
        )
    }

    /// `network.outbound.mode: off`. The only posture that denies general TCP
    /// (`Some([])`), names no host (`Some([])`) AND refuses loopback carve-outs —
    /// ProxyOnly shares the first two and differs on the third, Restricted
    /// always has ports. No widening step changes this: the in-process-proxy
    /// reopen fires only when loopback is allowed.
    pub fn network_off(&self) -> bool {
        matches!(&self.net_allow_ports, Some(p) if p.is_empty())
            && matches!(&self.net_allow_hosts, Some(h) if h.is_empty())
            && !self.net_loopback_allowed
    }

    /// The agent home this policy was built for, read-only, or `None` for a
    /// policy not built from one (`Default`, some tests). Taken from the
    /// launch chain, which `from_entitlements` already roots there, so no
    /// second copy can drift. Serena's spawn gate needs it (code-nav 2.5).
    pub fn agent_home(&self) -> Option<&std::path::Path> {
        let chain = &self.launch_chain;
        let home = chain.agent_self_home();
        (!chain.is_inert() && home.is_absolute()).then_some(home)
    }
}

/// The set of TCP ports that should receive a Landlock `ConnectTcp` rule:
/// the general allow-list (when outbound is restricted) plus the loopback
/// carve-outs. Returns empty for Unrestricted (`None`, Landlock installs no
/// net rules at all) and for Off (empty general + empty loopback). This is
/// the single source of truth the Linux builder iterates; macOS keeps the two
/// lists separate (it distinguishes `*:port` from `localhost:port`).
pub(crate) fn connect_tcp_ports(policy: &SandboxPolicy) -> Vec<u16> {
    match &policy.net_allow_ports {
        Some(ports) => ports
            .iter()
            .chain(policy.net_allow_loopback_ports.iter())
            .copied()
            .collect(),
        None => Vec::new(),
    }
}

/// Resolve a bare binary name (e.g. `"jq"`) to an absolute path by
/// searching `PATH` env dirs followed by the sandbox's own `fs_exec`
/// directories, returning the first candidate that exists and has at
/// least one executable bit set.
///
/// If `name` is already absolute, it is checked directly (and only
/// returned if it resolves to an executable file). Returns `None` if no
/// candidate resolves — callers must treat that as "drop this entry",
/// never as "allow anyway".
fn resolve_binary_path(name: &str, fs_exec: &[PathBuf]) -> Option<PathBuf> {
    let candidate_path = Path::new(name);
    if candidate_path.is_absolute() {
        return is_executable_file(candidate_path).then(|| candidate_path.to_path_buf());
    }

    let path_dirs = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default();

    path_dirs
        .iter()
        .chain(fs_exec.iter())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

/// True if `path` exists, is a regular file, and has at least one
/// executable permission bit set (owner/group/other).
#[cfg(not(target_os = "windows"))]
fn is_executable_file(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// Windows has no POSIX executable bit; treat any existing regular file
/// as a resolvable candidate (mirrors PATH lookup semantics on Windows).
#[cfg(target_os = "windows")]
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
}

/// Derive the PREFIX exec grant (Issue 17) for a resolved literal binary
/// path: the enclosing package/toolchain directory, so sibling binaries
/// under the same Homebrew keg or rustup toolchain (e.g. `libexec/git-core`,
/// `lib`) are exec-permitted without listing each one individually.
///
/// Rule: the binary's parent directory, or its GRANDPARENT when the parent
/// is literally named `bin` (covers `<prefix>/bin/<tool>` layouts — Homebrew
/// kegs, rustup toolchains, CommandLineTools). Falls back to the parent
/// itself when that would otherwise resolve to a filesystem root, `/usr`,
/// `/opt`, `/opt/homebrew`, the user's home directory, or a top-level
/// `/Volumes/<name>` mount (depth <= 2) — granting exec over any of those
/// wholesale would be far broader than the "one toolchain" intent.
///
/// A direct child of home (`~/.local`, `~/.cargo`) is also refused as a
/// DERIVED prefix: it is a shared tree, not one toolchain — `~/.local/bin/mur`
/// widening to `~/.local` made uv-managed Pythons under `~/.local/share`
/// executable. Explicit `allowed_dirs` grants are not affected.
fn compute_spawn_prefix(literal: &Path, home: &Path) -> PathBuf {
    let parent = literal.parent().unwrap_or(literal);
    let candidate = if parent.file_name().is_some_and(|n| n == "bin") {
        parent.parent().unwrap_or(parent)
    } else {
        parent
    };

    if is_guarded_prefix(candidate, home) || candidate.parent() == Some(home) {
        parent.to_path_buf()
    } else {
        candidate.to_path_buf()
    }
}

/// True if `path` is too broad to grant as an exec prefix: a filesystem
/// root, `/usr`, `/opt`, `/opt/homebrew`, the home directory, or a
/// top-level `/Volumes/<name>` mount (depth <= 2, i.e. `/Volumes` or
/// `/Volumes/<name>` itself).
fn is_guarded_prefix(path: &Path, home: &Path) -> bool {
    if path == Path::new("/")
        || path == Path::new("/usr")
        || path == Path::new("/opt")
        || path == Path::new("/opt/homebrew")
        || path == home
    {
        return true;
    }
    if let Ok(rest) = path.strip_prefix("/Volumes") {
        let depth = rest.components().count();
        return depth <= 1;
    }
    false
}
/// What a build-lane candidate resolves to at seal time.
enum BuildLaneDir {
    /// The directory exists: its canonical path.
    Live(PathBuf),
    /// The directory does not exist yet but its parent does: the canonical
    /// parent joined with the literal leaf (#2058).
    Pending(PathBuf),
}

const REASON_NOT_A_DIR: &str = "not a directory";
const REASON_TOO_BROAD: &str =
    "too broad to be a build lane (it would allow every binary under it)";
const REASON_MISSING: &str = "did not exist when the agent started, and neither did its parent \
     directory; create the directory, then restart the agent to apply";
const REASON_UNSAFE_LEAF: &str = "does not exist and its last component is not a plain name \
     (`..`, `.`, a root, or a dangling symlink), so it cannot be granted ahead of time";

/// Resolve one `allowed_dirs` candidate for the seal.
///
/// An existing directory is granted by its canonical path. A missing one is
/// granted as the canonical PARENT plus the literal leaf, so a worktree or
/// target directory created after the agent started works without a restart
/// (#2058). Only the one level: a missing parent still drops the grant.
///
/// The guarded-prefix check runs on the JOINED path, never on the parent: a
/// trusted parent must not imply a safe child (`/Volumes` + `X` is a bare mount,
/// `/` + `usr` is `/usr`). The leaf must be a single plain name, and a path that
/// already exists as a dangling symlink is refused, because whatever it points
/// at once it resolves is not something the operator named.
fn resolve_build_lane_dir(candidate: &Path, home: &Path) -> Result<BuildLaneDir, &'static str> {
    if let Ok(canon) = std::fs::canonicalize(candidate) {
        if !canon.is_dir() {
            return Err(REASON_NOT_A_DIR);
        }
        if is_guarded_prefix(&canon, home) {
            return Err(REASON_TOO_BROAD);
        }
        return Ok(BuildLaneDir::Live(canon));
    }
    // canonicalize failed. A dangling symlink is still "something there".
    if std::fs::symlink_metadata(candidate).is_ok() {
        return Err(REASON_UNSAFE_LEAF);
    }
    let (Some(parent), Some(leaf)) = (candidate.parent(), candidate.file_name()) else {
        return Err(REASON_UNSAFE_LEAF);
    };
    // `file_name()` already returns None for `..`, but be explicit: the leaf
    // must be exactly one Normal component, and no `..` may hide earlier.
    let mut leaf_parts = Path::new(leaf).components();
    let single_name = matches!(leaf_parts.next(), Some(std::path::Component::Normal(_)))
        && leaf_parts.next().is_none();
    let has_parent_dir = candidate
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir));
    if !single_name || has_parent_dir {
        return Err(REASON_UNSAFE_LEAF);
    }
    let Ok(canon_parent) = std::fs::canonicalize(parent) else {
        return Err(REASON_MISSING);
    };
    if !canon_parent.is_dir() {
        return Err(REASON_MISSING);
    }
    let joined = canon_parent.join(leaf);
    if is_guarded_prefix(&joined, home) {
        return Err(REASON_TOO_BROAD);
    }
    Ok(BuildLaneDir::Pending(joined))
}

/// Record a build-lane (`processes.spawn.allowed_dirs`) grant the seal refused,
/// and warn once with the path and the reason (#2030).
///
/// Both, not either: `running.lock` is what `mur agent` can show the operator,
/// the log line is what a person grepping `stderr.log` finds.
fn drop_build_lane_grant(
    dropped: &mut Vec<mur_common::agent::DroppedGrant>,
    path: &Path,
    reason: &str,
) {
    tracing::warn!(
        path = %path.display(),
        reason,
        "build-lane grant (processes.spawn.allowed_dirs) is inactive"
    );
    dropped.push(mur_common::agent::DroppedGrant {
        path: path.display().to_string(),
        verb: "spawn".into(),
        reason: reason.into(),
    });
}

pub(super) fn system_exec_paths(home: &Path) -> Vec<PathBuf> {
    #[cfg(not(target_os = "windows"))]
    {
        vec![
            PathBuf::from("/usr/bin"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/bin"),
            home.join(".local/bin"),
        ]
    }
    #[cfg(target_os = "windows")]
    {
        let _ = home;
        vec![
            PathBuf::from(r"C:\Windows\System32"),
            PathBuf::from(r"C:\Windows"),
        ]
    }
}

/// Directories the `fleet_run` child must be able to write, under `mur_home`.
///
/// Every [`mur_common::paths::RUN_STATE_DIRS`] entry whole, EXCEPT
/// `fleet-state/`, which is carved per fleet: only `fleet-state/<name>/` for
/// each name in `fleet_run.fleets`. A whole-tree grant would let the agent's
/// own bash tool queue a job for ANY fleet — including a cron fleet the
/// operator never allowlisted, which the daemon then runs unattended. Names
/// that fail `valid_fleet_name` are skipped rather than joined, so a
/// hand-edited `../x` in config.yaml cannot become a write grant outside it.
///
/// `fleets/` (definitions, `.stopped`) is never here: a run that can rewrite
/// its fleet's members, limits or HITL pre-approvals, or clear its own
/// kill-switch, is a run that governs itself.
fn fleet_run_write_dirs(mur_home: &Path) -> Vec<PathBuf> {
    let allowed = mur_common::config::Config::load_or_default(&mur_home.join("config.yaml"))
        .fleet_run
        .fleets;
    let mut out = Vec::new();
    for dir in mur_common::paths::RUN_STATE_DIRS {
        if dir == mur_common::paths::FLEET_STATE {
            out.extend(
                allowed
                    .iter()
                    .filter(|f| mur_common::fleet::valid_fleet_name(f))
                    .map(|f| mur_common::paths::fleet_state_dir(mur_home, f)),
            );
        } else {
            out.push(mur_home.join(dir));
        }
    }
    out
}

/// The cross-router dispatch pair (#2116): the request inbox a
/// `fleet_run`-enabled agent writes, and the daemon heartbeat directory it
/// reads before writing. One place, so the grant and its test cannot drift.
pub(crate) fn fleet_dispatch_dirs(mur_home: &Path) -> (PathBuf, PathBuf) {
    (
        mur_home.join(mur_track::fleet_dispatch_request::FLEET_DISPATCH_REQUEST_DIR),
        mur_home.join(mur_common::paths::DAEMON_HEARTBEAT_DIR),
    )
}

/// `<mur_home>/jobs-dispatch/`: the daemon's `parallel_jobs` run tree.
pub(crate) fn jobs_dispatch_state_dir(mur_home: &Path) -> PathBuf {
    mur_home.join(mur_track::jobs_dispatch_request::JOBS_DISPATCH_STATE_DIR)
}

pub(crate) fn jobs_dispatch_dirs(mur_home: &Path) -> (PathBuf, PathBuf) {
    (
        mur_home.join(mur_track::jobs_dispatch_request::JOBS_DISPATCH_REQUEST_DIR),
        mur_home.join(mur_common::paths::DAEMON_HEARTBEAT_DIR),
    )
}

/// Device files every shell process writes to. Landlock is default-deny for
/// writes, so without this `cmd >/dev/null` fails with EACCES inside the
/// sandbox, and `ssh` aborts at startup ("Couldn't open /dev/null"). The
/// macOS profile allows the same file in `MACOS_SYSTEM_WRITE_PATHS`.
pub(crate) const SYSTEM_WRITE_PATHS: &[&str] = &["/dev/null"];

fn system_read_paths() -> Vec<PathBuf> {
    // `mut` is only used inside the #[cfg(target_os = "macos")] block below;
    // allow the lint rather than restructure the initialization.
    #[allow(unused_mut)]
    let mut paths = vec![
        PathBuf::from("/etc"),
        PathBuf::from("/usr/lib"),
        PathBuf::from("/usr/share"),
        PathBuf::from("/lib"),
        PathBuf::from("/lib64"),
        PathBuf::from("/proc/self"),
        PathBuf::from("/dev/urandom"),
        PathBuf::from("/dev/null"),
    ];
    #[cfg(target_os = "macos")]
    {
        paths.push(PathBuf::from("/System/Library"));
        paths.push(PathBuf::from("/private/var/folders"));
        paths.push(PathBuf::from("/private/tmp"));
    }
    paths
}
