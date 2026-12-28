//! VLC broker: how a sealed agent with `processes.vlc` controls VLC (#3103).
//!
//! VLC's HTTP password is worth more than playback: the interface also lists
//! directories and runs stream-output commands, outside every sandbox. So the
//! password stays with a helper started before the seal, and the agent can
//! only ask it for the fixed operations in [`mur_vlc::Request`].
//!
//! The helper is this binary re-exec'd as `vlc-broker <fd>`. It is not
//! sandboxed: a sealed process could not start VLC in a sandbox of its own.
//! Each agent gets its own VLC, limited to what that agent may reach; see
//! [`confine`]. The helper reads the agent's grants from stdin
//! once, so a later profile edit needs a restart, like every other grant.
//! Only MUR's own MCP server is handed the client end; the runtime keeps one
//! for co-watching ([`client`]).

pub mod authorize;
#[cfg(target_os = "macos")]
mod confine;
#[cfg(unix)]
mod serve;
mod web;

#[cfg(unix)]
pub use install::{arm_child, client, install_before_seal, watch};
#[cfg(unix)]
pub use serve::exit_if_broker;

/// `<runtime> vlc-broker <fd>` runs the helper.
#[cfg(unix)]
const SUBCOMMAND: &str = "vlc-broker";
/// Printed once the helper is about to serve.
#[cfg(unix)]
const READY: &str = "mur-vlc-broker-ready";

#[cfg(unix)]
mod install {
    use std::io::{self, Seek};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Mutex, OnceLock, PoisonError};

    use mur_vlc::{BROKER_DENIED, BROKER_DOWN, BROKER_FD_ENV, Client, VlcError};

    use super::authorize::Grants;
    use super::{READY, SUBCOMMAND};
    use crate::sandbox::pty_broker::{Helper, clear_cloexec};

    /// What VLC needs to find its display and the user's settings. Everything
    /// else is withheld: the runtime's environment may hold API keys.
    const PASSED_ENV: &[&str] = &[
        "HOME",
        "USER",
        "PATH",
        "LANG",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XAUTHORITY",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "MUR_VLC_PATH",
    ];

    struct Installed {
        client: OwnedFd,
        /// Taken by [`watch`].
        child: Mutex<Option<Child>>,
    }

    /// Unset without the grant; `None` inside when the helper did not start.
    static BROKER: OnceLock<Option<Installed>> = OnceLock::new();

    /// Start the broker. Call only for an agent with `processes.vlc`, before
    /// the seal. A failure never blocks startup.
    pub fn install_before_seal(grants: &Grants) {
        let started = start(grants)
            .inspect_err(|e| tracing::warn!(error = %e, "VLC broker failed to start"))
            .ok();
        let _ = BROKER.set(started);
    }

    fn start(grants: &Grants) -> io::Result<Installed> {
        // A file, not a pipe: nothing to deadlock on, however long the grants.
        let mut stdin = tempfile::tempfile()?;
        serde_json::to_writer(&stdin, grants)?;
        stdin.rewind()?;
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.env_clear().envs(
            PASSED_ENV
                .iter()
                .filter_map(|k| Some((k, std::env::var_os(k)?))),
        );
        let (broker_end, client) = mur_pty::socket::message_pair()?;
        let helper = Helper {
            subcommand: SUBCOMMAND,
            ready: READY,
            stdin: Stdio::from(stdin),
        };
        Ok(Installed {
            client,
            child: Mutex::new(Some(helper.spawn(cmd, broker_end)?)),
        })
    }

    /// Reap the broker when it exits. Call after the seal, so the thread is
    /// confined like the rest of the runtime.
    pub fn watch() {
        let child = BROKER.get().and_then(Option::as_ref).and_then(|b| {
            b.child
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        });
        let Some(mut child) = child else { return };
        let spawned = std::thread::Builder::new()
            .name("vlc-broker-reap".into())
            .spawn(move || {
                let status = child.wait();
                tracing::warn!(?status, "VLC broker exited; restart this agent to use VLC");
            });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "cannot watch the VLC broker");
        }
    }

    /// The runtime's own way to VLC, for co-watching. It goes through the same
    /// checks as the MCP server, and the password stays with the broker.
    pub fn client() -> Result<Client, VlcError> {
        match BROKER.get() {
            None => Err(VlcError::NotGranted),
            Some(None) => Err(VlcError::BrokerDown),
            Some(Some(broker)) => Ok(Client::from_fd(broker.client.try_clone()?)),
        }
    }

    /// Tell one MCP child how to reach VLC. Every child loses an inherited
    /// locator; only MUR's own server gets the socket, or the reason it has
    /// none, so it can tell "not granted" from "not running".
    pub fn arm_child(cmd: &mut Command) {
        cmd.env_remove(BROKER_FD_ENV);
        if !is_own_server(Path::new(cmd.get_program())) {
            return;
        }
        match BROKER.get() {
            None => cmd.env(BROKER_FD_ENV, BROKER_DENIED),
            Some(None) => cmd.env(BROKER_FD_ENV, BROKER_DOWN),
            Some(Some(broker)) => {
                let fd = broker.client.as_raw_fd();
                // SAFETY: async-signal-safe, on the forked child's fd table.
                unsafe {
                    use std::os::unix::process::CommandExt;
                    cmd.pre_exec(move || clear_cloexec(fd));
                }
                cmd.env(BROKER_FD_ENV, fd.to_string())
            }
        };
    }

    fn is_own_server(program: &Path) -> bool {
        let bundled = mur_common::exec::bundled_mcp_server_path();
        let installed: Option<PathBuf> = mur_common::mcp_first_party::current_install_dir()
            .zip(bundled.file_name())
            .map(|(dir, name)| dir.join(name));
        program == bundled || Some(program) == installed.as_deref()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn locator(program: &Path) -> Option<Option<std::ffi::OsString>> {
            let mut cmd = Command::new(program);
            arm_child(&mut cmd);
            cmd.get_envs()
                .find(|(k, _)| *k == BROKER_FD_ENV)
                .map(|(_, v)| v.map(Into::into))
        }

        #[test]
        fn without_the_grant_the_runtime_has_no_client_either() {
            assert!(matches!(client(), Err(VlcError::NotGranted)));
        }

        #[test]
        fn without_the_grant_our_server_is_told_so_and_others_get_nothing() {
            let own = mur_common::exec::bundled_mcp_server_path();
            assert_eq!(locator(&own), Some(Some(BROKER_DENIED.into())));
            // `Some(None)`: removed from the child's environment.
            assert_eq!(locator(Path::new("/tmp/mur-mcp-server")), Some(None));
        }
    }
}
