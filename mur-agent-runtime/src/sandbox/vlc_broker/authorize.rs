//! What the broker lets an agent ask VLC to open. This gives clear refusals;
//! what VLC then reads or connects to is limited by [`super::confine`].

use std::path::{Path, PathBuf};

use mur_common::agent::{FilesystemEntitlement, NetworkOutboundMode, OutboundNetwork};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::sandbox::launch_chain::LaunchChain;
use crate::sandbox::policy::RESTRICTED_GENERAL_PORTS;

/// The agent's grants, captured before the seal and sent to the broker once.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Grants {
    pub mur_home: PathBuf,
    pub agent_home: PathBuf,
    pub filesystem: FilesystemEntitlement,
    pub outbound: OutboundNetwork,
}

/// Containers and codecs only. This is a hint, not a boundary: VLC detects a
/// playlist by content whatever its name.
const MEDIA_EXTENSIONS: &[&str] = &[
    "aac", "aiff", "avi", "flac", "flv", "m2ts", "m4a", "m4v", "mkv", "mov", "mp3", "mp4", "mpeg",
    "mpg", "mts", "oga", "ogg", "ogv", "opus", "ts", "wav", "webm", "wma", "wmv",
];

/// The MRL to hand VLC for `source`, or why this agent may not open it.
pub fn authorize(grants: &Grants, source: &str) -> Result<String, String> {
    match Url::parse(source) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => {
            authorize_url(&grants.outbound, &url)?;
            Ok(url.into())
        }
        // `vlc://`, `file://`, `screen://`, `v4l2://`, `smb://`, ...
        Ok(url) => Err(format!(
            "VLC may only open http(s) URLs or media file paths, not `{}:`",
            url.scheme()
        )),
        Err(_) => authorize_file(grants, Path::new(source)),
    }
}

pub(super) fn authorize_url(net: &OutboundNetwork, url: &Url) -> Result<(), String> {
    let host = url.host_str().ok_or("the URL names no host")?;
    let port = url.port_or_known_default().ok_or("the URL names no port")?;
    let allowed = match net.mode {
        // VLC cannot be made to use the agent's proxy for https.
        NetworkOutboundMode::Off | NetworkOutboundMode::ProxyOnly => false,
        NetworkOutboundMode::Unrestricted => true,
        NetworkOutboundMode::Restricted => {
            mur_common::net::host_allowed(host, &net.allow_hosts) && web_ports(net).contains(&port)
        }
    };
    if allowed {
        Ok(())
    } else {
        Err(format!(
            "this agent's network policy does not allow {host}:{port}"
        ))
    }
}

/// The ports a restricted agent may reach; the same set as its own sandbox.
pub(super) fn web_ports(net: &OutboundNetwork) -> Vec<u16> {
    let mut ports = RESTRICTED_GENERAL_PORTS.to_vec();
    ports.extend(&net.allow_ports);
    ports.sort_unstable();
    ports.dedup();
    ports
}

fn authorize_file(grants: &Grants, path: &Path) -> Result<String, String> {
    if !path.is_absolute() {
        return Err("the media path must be absolute".into());
    }
    // One message for missing and unreadable: the broker sees files the agent
    // cannot, and must not tell it which of them exist.
    let refused = || format!("no media file this agent may read at {}", path.display());
    let real = path.canonicalize().map_err(|_| refused())?;
    let chain = LaunchChain::new(&grants.agent_home);
    if !crate::tools::fs_policy::can_read(&grants.filesystem, &real, &chain) || !real.is_file() {
        return Err(refused());
    }
    let media = real
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| MEDIA_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()));
    if !media {
        return Err("only audio and video files can be opened (no playlists)".into());
    }
    Url::from_file_path(&real)
        .map(String::from)
        .map_err(|()| refused())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        grants: Grants,
    }

    fn fixture(mode: NetworkOutboundMode, hosts: &[&str]) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for d in ["open", "closed", "mur/agents/a"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for f in [
            "open/a.mp4",
            "open/list.m3u",
            "open/notes.txt",
            "closed/b.mp4",
        ] {
            std::fs::write(root.join(f), "x").unwrap();
        }
        let grants = Grants {
            mur_home: root.join("mur"),
            agent_home: root.join("mur/agents/a"),
            filesystem: FilesystemEntitlement {
                read: vec![root.join("open").display().to_string()],
                ..Default::default()
            },
            outbound: OutboundNetwork {
                mode,
                allow_hosts: hosts.iter().map(|h| h.to_string()).collect(),
                allow_ports: vec![],
                protocols: vec![],
                resolve_dns: Default::default(),
            },
        };
        Fixture {
            _dir: dir,
            root,
            grants,
        }
    }

    fn ask(f: &Fixture, rel: &str) -> Result<String, String> {
        authorize(&f.grants, &f.root.join(rel).display().to_string())
    }

    #[test]
    fn a_readable_media_file_opens() {
        let f = fixture(NetworkOutboundMode::Off, &[]);
        assert!(ask(&f, "open/a.mp4").unwrap().starts_with("file:///"));
    }

    #[test]
    fn unreadable_and_missing_files_are_refused_alike() {
        let f = fixture(NetworkOutboundMode::Off, &[]);
        let strip = |s: String| s.split(" at ").next().unwrap().to_string();
        assert_eq!(
            strip(ask(&f, "closed/b.mp4").unwrap_err()),
            strip(ask(&f, "closed/nope.mp4").unwrap_err())
        );
    }

    #[test]
    fn playlists_and_other_files_are_refused() {
        let f = fixture(NetworkOutboundMode::Off, &[]);
        assert!(ask(&f, "open/list.m3u").is_err());
        assert!(ask(&f, "open/notes.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_grant_is_refused() {
        let f = fixture(NetworkOutboundMode::Off, &[]);
        let link = f.root.join("open/link.mp4");
        std::os::unix::fs::symlink(f.root.join("closed/b.mp4"), link).unwrap();
        assert!(ask(&f, "open/link.mp4").is_err());
    }

    #[test]
    fn only_http_schemes_pass() {
        let f = fixture(NetworkOutboundMode::Unrestricted, &[]);
        assert!(authorize(&f.grants, "https://example.com/v").is_ok());
        for s in [
            "vlc://quit",
            "file:///etc/passwd",
            "screen://",
            "smb://h/x",
            "ftp://h/x",
        ] {
            assert!(authorize(&f.grants, s).is_err(), "{s} allowed");
        }
    }

    #[test]
    fn urls_follow_the_agents_network_policy() {
        let url = "https://www.youtube.com/watch?v=1";
        let check = |mode, hosts: &[&str]| authorize(&fixture(mode, hosts).grants, url).is_ok();
        assert!(!check(NetworkOutboundMode::Off, &["*.youtube.com"]));
        assert!(!check(NetworkOutboundMode::Restricted, &["example.com"]));
        assert!(check(NetworkOutboundMode::Restricted, &["*.youtube.com"]));
        assert!(!check(NetworkOutboundMode::ProxyOnly, &["*.youtube.com"]));
    }

    #[test]
    fn a_restricted_agent_reaches_only_its_ports() {
        let mut f = fixture(NetworkOutboundMode::Restricted, &["example.com"]);
        f.grants.outbound.allow_ports = vec![9000];
        let ok = |u| authorize(&f.grants, u).is_ok();
        assert!(ok("https://example.com/v"));
        assert!(ok("http://example.com:9000/v"));
        assert!(!ok("http://example.com:22/v"));
    }
}
