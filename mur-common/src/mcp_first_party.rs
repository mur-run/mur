//! Which MCP server entries run a binary MUR shipped itself.
//!
//! One definition, two consumers: the agent runtime re-pins these on every
//! start (`mur-agent-runtime/src/mcp_repin.rs`), and `mur doctor` has to know
//! the same thing to avoid reporting a routine upgrade as a refuse-to-start.
//! It lives here because `mur-agent-runtime` must not depend on `mur-core`.
//!
//! The trust anchor and why both halves of the test are load-bearing are
//! documented in `mcp_repin.rs` and `docs/architecture/mcp-supply-chain.md`.

use std::path::{Path, PathBuf};

/// The name prefix MUR's own shipped binaries carry (`mur-mcp-server`,
/// `mur-research-gateway`, …). Half of the first-party test; matching on the
/// directory alone would exempt unrelated binaries in a crowded `~/.local/bin`.
pub const MUR_BINARY_PREFIX: &str = "mur-";

/// The `mur` CLI itself. Entries like `browser` run `mur browser record …`,
/// and every upgrade replaces `mur` just like its `mur-` siblings (#1944).
/// Matched exactly — not as a prefix — so `murmur`-style strangers stay out.
pub const MUR_CLI_NAMES: &[&str] = &["mur", "mur.exe"];

/// The Hub desktop app's executable. It is a `mur-` sibling but a Tauri GUI,
/// not an MCP server: it never answers `initialize`, so an MCP entry that
/// launches it can only fail (#2533). Exact names, like [`MUR_CLI_NAMES`].
pub const HUB_GUI_NAMES: &[&str] = &["mur-hub-gui", "mur-hub-gui.exe"];

/// Whether `command` is the Hub GUI binary rather than an MCP server.
///
/// `command` is the executable alone, a path or bare name exactly as the spawn
/// receives it (`McpServerEntry::args` carries the arguments, and the spawn
/// execs `command` as one path). So the whole string is the path: a directory
/// containing spaces matches, and an argument named `mur-hub-gui` never does.
pub fn is_hub_gui_command(command: &str) -> bool {
    Path::new(command.trim())
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| HUB_GUI_NAMES.contains(&n))
}

/// Whether a file name is one MUR ships: the `mur` CLI itself, or a
/// `mur-` prefixed sibling.
pub fn is_mur_binary_name(name: &str) -> bool {
    MUR_CLI_NAMES.contains(&name) || name.starts_with(MUR_BINARY_PREFIX)
}

/// The first-party binary `command` resolves to, or `None` when the entry is
/// third-party and rule 6 must keep enforcing its install-time hash.
///
/// `bundled` is MUR's own copy of `mur-mcp-server` under `~/.mur/mcp-servers/`
/// when the caller treats it as current. `install_dir` is the canonical
/// directory MUR's binaries are installed in (the runtime's own directory).
pub fn first_party_target(
    command: &str,
    bundled: Option<&Path>,
    install_dir: &Path,
) -> Option<PathBuf> {
    if let Some(bundled) = bundled {
        let c = Path::new(command);
        if c == bundled || c.file_name() == bundled.file_name() {
            return Some(bundled.to_path_buf());
        }
    }

    // Resolve exactly as the spawn does, so the file judged is the file that
    // will run. Resolution canonicalizes, so a symlinked install (Homebrew's
    // `bin` into its Cellar) compares equal to the canonical install dir.
    let prog = command.split_whitespace().next()?;
    if !is_mur_binary_name(Path::new(prog).file_name()?.to_str()?) {
        return None;
    }
    // A bare name maps into the install dir before PATH, as the spawn does
    // (`exec::install_dir_sibling`, #2673).
    let resolved = match crate::exec::install_dir_sibling(Some(install_dir), prog) {
        Some(sibling) => sibling,
        None => crate::exec::resolve_command_in(&crate::exec::augmented_path_var(), prog).ok()?,
    };
    // Judge the name of the file that will actually run, too: a `mur-x`
    // symlink pointing at some third-party binary in the same dir is not MUR's.
    if !is_mur_binary_name(resolved.file_name()?.to_str()?) {
        return None;
    }
    (resolved.parent()? == install_dir).then_some(resolved)
}

/// The MUR binary an entry pins by absolute path when that file belongs to a
/// MUR install other than `install_dir`, else `None`. Such an entry is
/// first-party only to a runtime from that other install: one started from
/// `install_dir` enforces its pin and refuses to start after that install
/// updates (#2673). `mur doctor` reports it; the fix is the bare name, which
/// every runtime maps into its own install.
///
/// `bundled` is the shared `~/.mur/mcp-servers/mur-mcp-server` copy: it sits
/// outside every install dir by design and is first-party to all of them
/// (see [`first_party_target`]), so it is never foreign.
pub fn foreign_mur_install(
    command: &str,
    bundled: Option<&Path>,
    install_dir: &Path,
) -> Option<PathBuf> {
    let c = Path::new(command.trim());
    if !c.is_absolute() || is_hub_gui_command(command) {
        return None;
    }
    if bundled.is_some_and(|b| is_same_file(c, b)) {
        return None;
    }
    if !is_mur_binary_name(c.file_name()?.to_str()?) {
        return None;
    }
    let resolved = c.canonicalize().ok()?;
    if !is_mur_binary_name(resolved.file_name()?.to_str()?) {
        return None;
    }
    (resolved.parent()? != install_dir).then_some(resolved)
}

fn is_same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
}

/// The canonical directory holding the running executable — the install dir
/// [`first_party_target`] compares against. `None` when it cannot be resolved.
pub fn current_install_dir() -> Option<PathBuf> {
    install_dir_of(&std::env::current_exe().ok()?)
}

/// The canonical directory holding `exe`. `mur update` must capture this
/// BEFORE it swaps the binary (#1944): on Linux `current_exe()` reads
/// `/proc/self/exe`, which after the rename names the replaced inode with a
/// ` (deleted)` suffix, so [`current_install_dir`] stops resolving. A path
/// taken beforehand still names the directory the new binary landed in.
pub fn install_dir_of(exe: &Path) -> Option<PathBuf> {
    exe.canonicalize().ok()?.parent().map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2668 review (a): only the executable's own name counts. `command` is
    /// a single path (arguments live in `args`), so a directory that merely
    /// carries the Hub GUI's name must not condemn the server inside it.
    #[test]
    fn hub_gui_name_in_a_directory_is_not_the_hub() {
        for c in [
            "/srv/mur-hub-gui/server",
            "/opt/mur-hub-gui/mur-mcp-server",
            "/usr/bin/python3",
        ] {
            assert!(!is_hub_gui_command(c), "{c}");
        }
    }

    /// #2668 review (b): a Hub install whose directory contains a space.
    #[test]
    fn hub_gui_in_a_directory_with_spaces_is_recognised() {
        assert!(is_hub_gui_command("/Applications/MUR Hub/mur-hub-gui"));
        assert!(is_hub_gui_command("/Applications/MUR Hub/mur-hub-gui.exe"));
    }

    #[test]
    fn hub_gui_is_recognised_by_basename_only() {
        for c in [
            "mur-hub-gui",
            "/Applications/Hub/mur-hub-gui",
            "/x/mur-hub-gui.exe",
        ] {
            assert!(is_hub_gui_command(c), "{c}");
        }
        for c in [
            "mur",
            "mur-hub-gui-helper",
            "/opt/mur-hub-gui/server",
            "mur-mcp-server",
        ] {
            assert!(!is_hub_gui_command(c), "{c}");
        }
    }

    fn write_exe(p: impl AsRef<std::path::Path>, body: &[u8]) {
        std::fs::write(p.as_ref(), body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(p.as_ref(), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn install_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let canon = dir.path().canonicalize().unwrap();
        (dir, canon)
    }

    #[test]
    fn a_mur_binary_in_the_install_dir_is_first_party() {
        let (_d, dir) = install_dir();
        let gw = dir.join("mur-research-gateway");
        write_exe(&gw, b"gw");
        assert_eq!(
            first_party_target(gw.to_str().unwrap(), None, &dir),
            Some(gw)
        );
    }

    #[test]
    fn a_third_party_binary_in_the_install_dir_is_not() {
        let (_d, dir) = install_dir();
        let other = dir.join("some-mcp");
        write_exe(&other, b"x");
        assert_eq!(
            first_party_target(other.to_str().unwrap(), None, &dir),
            None
        );
    }

    #[test]
    fn a_mur_named_binary_elsewhere_is_not() {
        let (_d, dir) = install_dir();
        let (_e, elsewhere) = install_dir();
        let gw = elsewhere.join("mur-research-gateway");
        write_exe(&gw, b"gw");
        assert_eq!(first_party_target(gw.to_str().unwrap(), None, &dir), None);
    }

    #[test]
    fn the_mur_cli_in_the_install_dir_is_first_party() {
        let (_d, dir) = install_dir();
        let mur = dir.join("mur");
        write_exe(&mur, b"mur");
        assert_eq!(
            first_party_target(mur.to_str().unwrap(), None, &dir),
            Some(mur)
        );
    }

    /// #2673: the Hub's bundled `mur` is a different install from the CLI's.
    #[test]
    fn a_bare_mur_cli_is_first_party_via_the_install_dir_not_path() {
        let (_d, dir) = install_dir();
        write_exe(dir.join("mur"), b"mur");
        assert_eq!(first_party_target("mur", None, &dir), Some(dir.join("mur")));
    }

    #[test]
    fn an_absolute_mur_from_another_install_is_foreign() {
        let (_d, dir) = install_dir();
        let (_e, hub) = install_dir();
        let here = dir.join("mur");
        let there = hub.join("mur");
        write_exe(&here, b"a");
        write_exe(&there, b"b");
        write_exe(hub.join("some-mcp"), b"c");
        assert_eq!(
            foreign_mur_install(there.to_str().unwrap(), None, &dir),
            Some(there.clone())
        );
        assert_eq!(
            foreign_mur_install(here.to_str().unwrap(), None, &dir),
            None
        );
        assert_eq!(foreign_mur_install("mur", None, &dir), None);
        let stranger = hub.join("some-mcp");
        assert_eq!(
            foreign_mur_install(stranger.to_str().unwrap(), None, &dir),
            None
        );
    }

    #[test]
    fn the_bundled_mcp_server_copy_is_never_foreign() {
        let (_d, dir) = install_dir();
        let (_e, mur_home) = install_dir();
        let bundled = mur_home.join("mur-mcp-server");
        write_exe(&bundled, b"server");
        let cmd = bundled.to_str().unwrap();
        // Without the exemption it reads as another install's MUR binary —
        // the false positive `mur doctor` raised for every agent (#2678).
        assert_eq!(
            foreign_mur_install(cmd, None, &dir),
            Some(bundled.canonicalize().unwrap())
        );
        assert_eq!(foreign_mur_install(cmd, Some(&bundled), &dir), None);
    }

    #[test]
    fn the_mur_cli_elsewhere_on_path_is_not() {
        let (_d, dir) = install_dir();
        let (_e, elsewhere) = install_dir();
        let mur = elsewhere.join("mur");
        write_exe(&mur, b"mur");
        assert_eq!(first_party_target(mur.to_str().unwrap(), None, &dir), None);
    }

    #[test]
    fn a_mur_prefixed_lookalike_name_is_not_the_cli() {
        let (_d, dir) = install_dir();
        let other = dir.join("murky");
        write_exe(&other, b"x");
        assert_eq!(
            first_party_target(other.to_str().unwrap(), None, &dir),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_mur_cli_canonicalizes_into_the_install_dir() {
        let (_d, dir) = install_dir();
        let (_l, link_dir) = install_dir();
        let mur = dir.join("mur");
        write_exe(&mur, b"mur");
        let link = link_dir.join("mur");
        std::os::unix::fs::symlink(&mur, &link).unwrap();
        assert_eq!(
            first_party_target(link.to_str().unwrap(), None, &dir),
            Some(mur)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_mur_named_symlink_to_a_third_party_binary_is_not() {
        let (_d, dir) = install_dir();
        let other = dir.join("some-mcp");
        write_exe(&other, b"x");
        let link = dir.join("mur-sneaky");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        assert_eq!(first_party_target(link.to_str().unwrap(), None, &dir), None);
    }

    #[test]
    fn the_bundled_server_matches_by_name() {
        let (_d, dir) = install_dir();
        let bundled = PathBuf::from("/x/.mur/mcp-servers/mur-mcp-server");
        assert_eq!(
            first_party_target("mur-mcp-server", Some(&bundled), &dir),
            Some(bundled)
        );
    }

    #[test]
    fn install_dir_of_survives_replacing_the_binary() {
        let (_g, dir) = install_dir();
        let exe = dir.join("mur");
        write_exe(&exe, b"old");
        let captured = install_dir_of(&exe);
        let staged = dir.join("mur.new");
        write_exe(&staged, b"new");
        std::fs::rename(&staged, &exe).unwrap();
        assert_eq!(captured.as_deref(), Some(dir.as_path()));
        assert_eq!(install_dir_of(&exe).as_deref(), Some(dir.as_path()));
    }

    /// The failure the pre-swap capture exists for (#1944): once a running
    /// executable is replaced by rename, Linux's `/proc/<pid>/exe` — what
    /// `current_exe()` reads — names a deleted inode and stops canonicalizing,
    /// while the path captured before the swap still yields the install dir.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_exe_link_breaks_after_swap_but_captured_dir_does_not() {
        let (_g, dir) = install_dir();
        // A stand-in binary that still runs when renamed to `mur`. Not a
        // coreutils tool like `sleep`: on ubuntu-26.04 those are the uutils
        // multicall binary, which dispatches on argv[0] and exits with
        // "unknown program 'mur'" (#2472). `/bin/sh` stays alive blocked on
        // the piped stdin, which we hold open until the kill below.
        const STAND_IN: &str = "/bin/sh";
        let exe = dir.join("mur");
        std::fs::copy(STAND_IN, &exe).unwrap();
        let captured = install_dir_of(&exe);
        let mut child = std::process::Command::new(&exe)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let proc_exe = PathBuf::from(format!("/proc/{}/exe", child.id()));
        // `spawn()` can return before the child's execve lands, so the link
        // briefly still names the forked test binary; wait for the exec.
        const EXEC_SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        const EXEC_SETTLE_POLL: std::time::Duration = std::time::Duration::from_millis(10);
        let settle_deadline = std::time::Instant::now() + EXEC_SETTLE_TIMEOUT;
        while install_dir_of(&proc_exe).as_deref() != Some(dir.as_path())
            && std::time::Instant::now() < settle_deadline
        {
            std::thread::sleep(EXEC_SETTLE_POLL);
        }
        assert_eq!(install_dir_of(&proc_exe).as_deref(), Some(dir.as_path()));

        let staged = dir.join("mur.new");
        std::fs::copy(STAND_IN, &staged).unwrap();
        std::fs::rename(&staged, &exe).unwrap();

        let after = install_dir_of(&proc_exe);
        assert!(
            child.try_wait().unwrap().is_none(),
            "the stand-in must still be running when the link is read"
        );
        child.kill().ok();
        child.wait().ok();
        assert_eq!(
            after, None,
            "the replaced exe link should no longer resolve"
        );
        assert_eq!(captured.as_deref(), Some(dir.as_path()));
    }
}
