//! The sandbox an agent's VLC runs in.
//!
//! Checking a path before VLC opens it is not enough: VLC detects playlists
//! by content, follows references inside media, and reopens files on replay.
//! So the kernel applies the agent's own limits to every open VLC makes.

use std::path::{Path, PathBuf};

use mur_common::agent::NetworkOutboundMode;
use mur_vlc::Launch;

use super::authorize::{Grants, web_ports};
use crate::sandbox::launch_chain::LaunchChain;
use crate::sandbox::macos::user_tty_read_denies;
use crate::sandbox::policy::expand_entitlement_path;

/// What VLC and the system frameworks it loads need to run. Not all of
/// `/Library` or `/private/var/db`: those also hold other programs' data.
const SYSTEM_READS: &[&str] = &[
    "/System",
    "/usr/lib",
    "/usr/share",
    "/private/etc",
    // Fonts, colour profiles, audio and GPU drivers.
    "/Library/Apple",
    "/Library/Audio",
    "/Library/ColorSync",
    "/Library/Fonts",
    "/Library/GPUBundles",
    // Certificates an administrator added, for https.
    "/Library/Keychains/System.keychain",
    "/Library/Security/Trust Settings",
    "/private/var/db/mds",
    // Compiled shaders, time zones, Rosetta.
    "/private/var/db/CVMS",
    "/private/var/db/oah",
    "/private/var/db/timezone",
    "/dev/autofs_nowait",
    "/dev/dtracehelper",
    "/dev/null",
    "/dev/random",
    "/dev/urandom",
    "/dev/zero",
];

const DEVICE_WRITES: &[&str] = &["/dev/dtracehelper", "/dev/null", "/dev/zero"];

/// VLC modules that record the screen, camera or microphone. A playlist can
/// name them (`screen://`), and a snapshot would hand the result to the agent.
const CAPTURE_MODULES: &str =
    r"/lib(screen|avcapture|avaudiocapture|qtcapture|qtsound)_plugin\.dylib$";

/// The SBPL profile for one VLC, or why it must not start. `readable` is
/// [`readable`] at broker start: recomputed per call, a new git worktree would
/// change the profile and close the video being watched.
pub fn profile(grants: &Grants, readable: &[PathBuf], launch: &Launch) -> Result<String, String> {
    let program = launch
        .program
        .canonicalize()
        .map_err(|e| format!("cannot resolve VLC: {e}"))?;
    let bundle = program
        .ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .ok_or("VLC must be an application bundle to run for an agent")?;
    let home = quote(launch.home)?;
    let chain = LaunchChain::new(&grants.agent_home);

    let mut out = vec![
        "(version 1)".to_string(),
        "(allow default)".into(),
        "(deny file-read-data)".into(),
        r#"(allow file-read-data (literal "/"))"#.into(),
    ];
    for p in SYSTEM_READS {
        out.push(format!("(allow file-read-data (subpath \"{p}\"))"));
    }
    out.push(format!(
        "(allow file-read-data (subpath {}))",
        quote(bundle)?
    ));
    for p in readable {
        out.push(format!("(allow file-read-data (subpath {}))", quote(p)?));
    }

    // Last match wins: from here on only denies, except VLC's own home.
    out.push(r#"(deny file-read-data (subpath "/System/Volumes/Data"))"#.into());
    for raw in &grants.filesystem.deny {
        let written = expand_entitlement_path(raw);
        if let Ok(real) = written.canonicalize() {
            out.push(format!("(deny file-read-data (subpath {}))", quote(&real)?));
        }
        out.push(format!(
            "(deny file-read-data (subpath {}))",
            quote(&written)?
        ));
    }
    for p in chain.credential_paths() {
        out.push(format!("(deny file-read-data (subpath {}))", quote(&p)?));
    }
    out.push(r#"(deny file-read-data (regex #"/identity\.key$"))"#.into());
    out.extend(user_tty_read_denies());
    out.push(format!(
        "(deny file-read-data file-map-executable (regex #\"{CAPTURE_MODULES}\"))"
    ));
    out.push("(deny device-camera)".into());
    out.push("(deny device-microphone)".into());

    out.push(format!("(allow file-read-data (subpath {home}))"));
    out.push("(deny file-write*)".into());
    out.push(format!("(allow file-write* (subpath {home}))"));
    for p in DEVICE_WRITES {
        out.push(format!("(allow file-write* (literal \"{p}\"))"));
    }
    // The unconfined broker works in these folders: neither may be replaced
    // by a link to somewhere else.
    out.push(format!(
        "(deny file-write-unlink (literal {home}) (literal {}))",
        quote(launch.snapshots)?
    ));
    // Rules go by path, so a second name for a private file would open it.
    out.push("(deny file-link file-clone)".into());
    out.push("(deny process-exec*)".into());
    out.push(format!(
        "(allow process-exec* (literal {}))",
        quote(&program)?
    ));
    out.push("(deny appleevent-send)".into());
    out.push("(deny lsopen)".into());
    out.extend(network(grants, launch.port));
    Ok(out.join("\n"))
}

/// The agent's own outbound limits as the kernel can express them: by port.
/// Host names are checked for the URL and its redirects, not for what the
/// media refers to, exactly as for a command the agent runs itself.
fn network(grants: &Grants, control_port: u16) -> Vec<String> {
    let mut out = vec![
        "(deny network*)".to_string(),
        format!("(allow network-bind network-inbound (local ip \"localhost:{control_port}\"))"),
    ];
    let remotes: Vec<String> = match grants.outbound.mode {
        // VLC ignores a configured proxy for https, so proxy-only means none.
        NetworkOutboundMode::Off | NetworkOutboundMode::ProxyOnly => return out,
        NetworkOutboundMode::Unrestricted => vec!["ip \"*:*\"".into()],
        NetworkOutboundMode::Restricted => web_ports(&grants.outbound)
            .iter()
            .map(|p| format!("tcp \"*:{p}\""))
            .collect(),
    };
    out.push(
        r#"(allow network-outbound (remote unix-socket (path-literal "/private/var/run/mDNSResponder")))"#
            .into(),
    );
    for r in remotes {
        out.push(format!("(allow network-outbound (remote {r}))"));
    }
    out.push(r#"(deny network-outbound (remote ip "localhost:*"))"#.into());
    out
}

/// Every path the agent's grants cover, worktrees of granted checkouts
/// included, in the resolved form the kernel compares.
pub fn readable(grants: &Grants) -> Vec<PathBuf> {
    let fs = &grants.filesystem;
    let mut out = Vec::new();
    for raw in fs.read.iter().chain(&fs.write) {
        // Not there yet: nothing to play, and no resolved form to allow.
        let Ok(real) = expand_entitlement_path(raw).canonicalize() else {
            continue;
        };
        for wt in mur_common::worktree::worktrees_of(&real) {
            out.extend(wt.canonicalize());
        }
        out.push(real);
    }
    out.sort();
    out.dedup();
    out
}

/// An SBPL string. A path it cannot carry exactly is refused: a rule for a
/// slightly different path would silently protect nothing.
fn quote(path: &Path) -> Result<String, String> {
    let s = path
        .to_str()
        .filter(|s| !s.chars().any(char::is_control))
        .ok_or_else(|| format!("cannot confine VLC to {}", path.display()))?;
    Ok(format!(
        "\"{}\"",
        s.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

#[cfg(test)]
#[path = "confine_tests.rs"]
mod tests;
