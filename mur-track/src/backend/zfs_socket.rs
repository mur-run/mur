use super::ParallelBackend;
use crate::zfs_protocol::{ZfsRequest, ZfsResponse};
use anyhow::{Context, Result, bail};
#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::Duration;

/// Fail fast rather than wedge the whole parallel run if the agent hangs.
#[cfg(unix)]
const AGENT_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Backend that talks to `mur-zfs-agent` running inside a Linux VM (OrbStack / Lima / WSL2)
/// via a Unix domain socket forwarded to the host.
pub struct ZfsSocketBackend {
    pub socket_path: PathBuf,
    /// Project root seen by VM. OrbStack/Lima mirror the host FS at the same absolute path.
    pub project_root: PathBuf,
}

impl ZfsSocketBackend {
    pub fn new(socket_path: PathBuf, project_root: PathBuf) -> Self {
        Self {
            socket_path,
            project_root,
        }
    }

    #[cfg(unix)]
    fn call(&self, req: ZfsRequest) -> Result<ZfsResponse> {
        let stream =
            UnixStream::connect(&self.socket_path).context("connect to mur-zfs-agent socket")?;
        // Bound every read/write so a hung agent fails fast instead of wedging
        // the parallel run forever on a blocking `read_line`.
        let _ = stream.set_read_timeout(Some(AGENT_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(AGENT_IO_TIMEOUT));
        let mut writer = stream.try_clone()?;
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');
        writer.write_all(line.as_bytes())?;
        drop(writer);
        let mut reader = BufReader::new(stream);
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line)?;
        serde_json::from_str(resp_line.trim()).context("parse ZfsResponse")
    }

    #[cfg(not(unix))]
    fn call(&self, _req: ZfsRequest) -> Result<ZfsResponse> {
        bail!("ZFS socket backend requires Unix")
    }
}

impl ParallelBackend for ZfsSocketBackend {
    fn create_track(&self, name: &str) -> Result<PathBuf> {
        match self.call(ZfsRequest::CreateTrack {
            base: self.project_root.clone(),
            name: name.into(),
        })? {
            ZfsResponse::Track { path } => Ok(path),
            ZfsResponse::Error { message } => bail!("{message}"),
            other => bail!("unexpected response: {other:?}"),
        }
    }

    fn base_snapshot(&self, _track: &Path) -> Result<String> {
        // @mur-base is established by create_track; this is a pure read.
        // Return a bare label; the agent's DiffFiles handler accepts both bare
        // labels ("mur-base") and full refs ("pool/ds@mur-base").
        Ok("mur-base".to_string())
    }

    fn diff_files(&self, track: &Path, since_snapshot: &str) -> Result<Vec<PathBuf>> {
        match self.call(ZfsRequest::DiffFiles {
            track: track.into(),
            since: since_snapshot.into(),
        })? {
            ZfsResponse::Files { paths } => {
                // Agent returns absolute paths; strip track prefix to match
                // ZfsNativeBackend contract of returning relative paths.
                Ok(paths
                    .into_iter()
                    .map(|p| {
                        p.strip_prefix(track)
                            .ok()
                            .map(|r| r.to_path_buf())
                            .unwrap_or(p)
                    })
                    .collect())
            }
            ZfsResponse::Error { message } => bail!("{message}"),
            other => bail!("unexpected response: {other:?}"),
        }
    }

    fn promote(&self, track: &Path, target: &Path) -> Result<()> {
        match self.call(ZfsRequest::Promote {
            track: track.into(),
            target: target.into(),
        })? {
            ZfsResponse::Ok => Ok(()),
            ZfsResponse::Error { message } => bail!("{message}"),
            other => bail!("unexpected response: {other:?}"),
        }
    }

    fn destroy(&self, track: &Path) -> Result<()> {
        match self.call(ZfsRequest::Destroy {
            track: track.into(),
        })? {
            ZfsResponse::Ok => Ok(()),
            ZfsResponse::Error { message } => bail!("{message}"),
            other => bail!("unexpected response: {other:?}"),
        }
    }
}

/// OrbStack forwards guest sockets to `~/.orbstack/run/sockets/` on the host.
/// Start `mur-zfs-agent` inside OrbStack: `orb run -- mur-zfs-agent`
pub fn connect_orbstack_socket() -> Result<PathBuf> {
    let path = dirs::home_dir()
        .context("no home dir")?
        .join(".orbstack/run/sockets/mur-zfs-agent.sock");
    if path.exists() {
        Ok(path)
    } else {
        bail!("OrbStack socket not found: {path:?}")
    }
}

/// Lima forwards guest sockets via socket forwarding configuration.
/// Add to Lima VM config: `portForwards: [{guestSocket: "/run/mur-zfs-agent.sock"}]`
pub fn connect_lima_socket(name: &str) -> Result<PathBuf> {
    let path = dirs::home_dir()
        .context("no home dir")?
        .join(format!(".lima/{name}/sock/mur-zfs-agent.sock"));
    if path.exists() {
        Ok(path)
    } else {
        bail!("Lima socket not found for VM {name:?}: {path:?}")
    }
}

/// WSL2 exposes guest AF_UNIX sockets to Windows 10 1903+ host side.
/// Run `mur-zfs-agent` inside WSL2; path is the Windows-side socket file.
#[cfg(windows)]
pub fn connect_wsl2_socket() -> Result<PathBuf> {
    let appdata = std::env::var("LOCALAPPDATA").context("LOCALAPPDATA not set")?;
    let path = PathBuf::from(appdata).join("Temp\\mur-zfs-agent.sock");
    if path.exists() {
        Ok(path)
    } else {
        bail!("WSL2 socket not found: {path:?}")
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::zfs_protocol::ZfsResponse;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    fn mock_agent(socket_path: &Path) {
        let listener = UnixListener::bind(socket_path).unwrap();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let mut w = stream.try_clone().unwrap();
                let r = BufReader::new(stream);
                // `map_while` (not `flatten`): stop on the first IO error
                // instead of spinning forever if it repeats.
                for line in r.lines().map_while(Result::ok) {
                    let _ = line;
                    let mut resp = serde_json::to_string(&ZfsResponse::Ok).unwrap();
                    resp.push('\n');
                    let _ = w.write_all(resp.as_bytes());
                }
            }
        });
    }

    /// Leaves room under macOS's 104-byte `sun_path` (Linux allows 108).
    const MAX_SOCKET_PATH_BYTES: usize = 100;
    const SOCKET_NAME: &str = "z.sock";
    /// Short temp dir name (`m` + 6 random chars) so a long base still fits.
    const TEMP_DIR_PREFIX: &str = "m";
    const TEMP_DIR_RAND_BYTES: usize = 6;
    /// Secondary base dir: per-user, sandbox-writable, and short on Linux
    /// (`/run/user/<uid>`). Never a hardcoded `/tmp`.
    const FALLBACK_DIR_ENV: &str = "XDG_RUNTIME_DIR";

    /// Bases to try in order: `$TMPDIR` first, then `$XDG_RUNTIME_DIR`.
    fn socket_base_dirs() -> Vec<PathBuf> {
        let mut bases = vec![std::env::temp_dir()];
        if let Some(dir) = std::env::var_os(FALLBACK_DIR_ENV).filter(|d| !d.is_empty()) {
            bases.push(PathBuf::from(dir));
        }
        bases
    }

    /// A socket path inside a fresh temp dir under the first base dir whose
    /// result fits `sun_path`. Bases come from the environment (which an agent
    /// sandbox can write), never a hardcoded `/tmp`. When none fits, fail
    /// loudly with every path tried instead of a confusing bind error.
    fn socket_in_temp_dir() -> (tempfile::TempDir, PathBuf) {
        socket_in_first_fitting(&socket_base_dirs(), MAX_SOCKET_PATH_BYTES)
    }

    /// Bytes the helper appends to a base: `/` + temp dir name + `/` + socket.
    const fn appended_bytes() -> usize {
        TEMP_DIR_PREFIX.len() + TEMP_DIR_RAND_BYTES + SOCKET_NAME.len() + 2
    }

    fn socket_in_first_fitting(
        bases: &[PathBuf],
        max_bytes: usize,
    ) -> (tempfile::TempDir, PathBuf) {
        let mut tried = Vec::new();
        for base in bases {
            let dir = match tempfile::Builder::new()
                .prefix(TEMP_DIR_PREFIX)
                .rand_bytes(TEMP_DIR_RAND_BYTES)
                .tempdir_in(base)
            {
                Ok(dir) => dir,
                Err(err) => {
                    tried.push(format!(
                        "{} (cannot create temp dir: {err})",
                        base.display()
                    ));
                    continue;
                }
            };
            let sock = dir.path().join(SOCKET_NAME);
            if sock.as_os_str().len() <= max_bytes {
                return (dir, sock);
            }
            tried.push(format!("{} (too long)", sock.display()));
        }
        panic!(
            "no socket path fits {max_bytes} bytes; tried: {}. \
             Set a shorter TMPDIR or {FALLBACK_DIR_ENV}",
            tried.join(", ")
        );
    }

    /// A byte limit that fits a socket under `root` but not under any
    /// subdirectory of it, so the selection tests hold whatever `$TMPDIR`'s
    /// length is (#3010).
    fn limit_fitting_only(root: &Path) -> usize {
        root.as_os_str().len() + appended_bytes()
    }

    /// An overlong first base is skipped in favour of the next that fits.
    #[test]
    fn socket_falls_back_when_first_base_is_too_long() {
        let root = tempfile::tempdir().unwrap();
        let long = root.path().join("x");
        std::fs::create_dir_all(&long).unwrap();
        let short = root.path().to_path_buf();
        let limit = limit_fitting_only(&short);
        let (dir, sock) = socket_in_first_fitting(&[long.clone(), short.clone()], limit);
        // Exact, not `<=`: `limit_fitting_only` must account for every byte
        // appended under `root`, so a drift in the temp dir name fails here.
        assert_eq!(sock.as_os_str().len(), limit);
        assert!(dir.path().starts_with(&short) && !dir.path().starts_with(&long));
        // The rejected candidate under `long` was cleaned up.
        assert_eq!(std::fs::read_dir(&long).unwrap().count(), 0);
    }

    #[test]
    #[should_panic(expected = "no socket path fits")]
    fn socket_panics_when_no_base_fits() {
        let root = tempfile::tempdir().unwrap();
        let long = root.path().join("x");
        std::fs::create_dir_all(&long).unwrap();
        socket_in_first_fitting(&[long], limit_fitting_only(root.path()));
    }

    /// A base that cannot hold a temp dir reports the real error.
    #[test]
    #[should_panic(expected = "cannot create temp dir")]
    fn socket_reports_create_error() {
        let root = tempfile::tempdir().unwrap();
        socket_in_first_fitting(&[root.path().join("missing")], usize::MAX);
    }

    #[test]
    fn socket_backend_destroy_ok() {
        let (dir, sock) = socket_in_temp_dir();
        // `bind` completes before `mock_agent` returns, so the client can
        // connect at once; no settle sleep is needed.
        mock_agent(&sock);
        let backend = ZfsSocketBackend::new(sock, dir.path().join("project"));
        let result = backend.destroy(&dir.path().join("track"));
        assert!(result.is_ok(), "{result:?}");
    }
}
