//! The search-provider keys, handed to the research gateway over a pipe.
//! See `mur_common::research_keys` for why, `supervisor::research_keys` for
//! where they are read, and `state_key` for the pipe's caveats.

use mur_common::agent::McpServerEntry;
use mur_common::research_keys::{
    FD_ENV, HandedKeys, encode, is_gateway_command, is_installed_gateway,
};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::Command;

/// Arm `cmd` with the keys read before the seal when it runs MUR's own
/// gateway. Keep the result until the child is spawned. Every other child
/// only loses an inherited [`FD_ENV`].
pub(super) fn arm(cmd: &mut Command, entry: &McpServerEntry) -> Option<OwnedFd> {
    cmd.env_remove(FD_ENV);
    if !is_gateway_command(&entry.command) {
        return None;
    }
    let keys = crate::supervisor::research_keys::sealed_keys();
    let install_dir = mur_common::mcp_first_party::current_install_dir();
    arm_with(cmd, entry, install_dir.as_deref(), &keys)
}

/// [`arm`] with its process-wide inputs passed in, for tests.
fn arm_with(
    cmd: &mut Command,
    entry: &McpServerEntry,
    install_dir: Option<&Path>,
    keys: &HandedKeys,
) -> Option<OwnedFd> {
    if keys.is_empty() {
        return None;
    }
    let program = Path::new(cmd.get_program());
    if !install_dir.is_some_and(|dir| is_installed_gateway(program, dir)) {
        tracing::warn!(
            server = %entry.name,
            program = %program.display(),
            ?install_dir,
            "not handing over the search keys: this entry does not run the \
             mur-research-gateway from MUR's install dir"
        );
        return None;
    }
    encode(keys)
        .and_then(|line| Ok(super::fd_handoff::arm(cmd, FD_ENV, &line.into())?))
        .inspect_err(|e| {
            tracing::warn!(server = %entry.name, error = %e, "could not hand over the search keys")
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn entry() -> McpServerEntry {
        McpServerEntry {
            name: "research-gateway".into(),
            command: "mur-research-gateway".into(),
            ..Default::default()
        }
    }

    fn keys() -> HandedKeys {
        HandedKeys::from([("keychain:mur/brave".to_string(), "bsa-test".to_string())])
    }

    /// An install dir whose "gateway" prints what it was handed.
    fn fake_install() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let gateway = dir
            .path()
            .canonicalize()
            .unwrap()
            .join("mur-research-gateway");
        let script = format!("#!/bin/sh\nhead -n 1 /dev/fd/${FD_ENV}\n");
        std::fs::write(&gateway, script).unwrap();
        std::fs::set_permissions(&gateway, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, gateway)
    }

    /// The real handover: the exec'd child reads the keys from the named fd,
    /// and the value never appears in its environment.
    #[test]
    fn the_installed_gateway_reads_the_keys() {
        let (_dir, gateway) = fake_install();
        let mut cmd = Command::new(&gateway);
        let armed = arm_with(&mut cmd, &entry(), gateway.parent(), &keys()).expect("armed");
        assert!(
            cmd.get_envs()
                .all(|(_, v)| !v.is_some_and(|v| v.to_string_lossy().contains("bsa-test")))
        );
        let out = cmd.output().unwrap();
        drop(armed);
        let got: HandedKeys = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(got, keys());
    }

    #[test]
    fn a_gateway_outside_the_install_dir_gets_nothing() {
        let (_dir, gateway) = fake_install();
        let elsewhere = tempfile::tempdir().unwrap();
        let mut cmd = Command::new(&gateway);
        assert!(arm_with(&mut cmd, &entry(), Some(elsewhere.path()), &keys()).is_none());
        assert!(arm_with(&mut cmd, &entry(), None, &keys()).is_none());
        assert!(cmd.get_envs().all(|(k, _)| k != FD_ENV));
    }

    /// An fd number inherited from whoever launched the runtime is dropped.
    #[test]
    fn every_child_loses_an_inherited_fd_name() {
        let mut other = entry();
        other.command = "some-server".into();
        let mut cmd = Command::new("true");
        cmd.env(FD_ENV, "7");
        assert!(arm(&mut cmd, &other).is_none());
        assert!(cmd.get_envs().all(|(k, v)| k != FD_ENV || v.is_none()));
    }
}
