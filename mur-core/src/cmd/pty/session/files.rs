//! The files behind a session, under `$TMPDIR/mur-pty`.

use anyhow::{Context, Result, bail, ensure};
use mur_common::pty_session::name::{DIGITS, Marks, SessionName};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

const TOKEN_BYTES: usize = 32;
/// Names drawn before giving up. A clash is one in 2^32 per name ever used.
const DRAWS: usize = 16;

pub fn dir() -> PathBuf {
    std::env::temp_dir().join(mur_pty::SESSION_DIR)
}

/// Where a session listens, and the token a request to it must carry.
pub struct Paths {
    pub sock: PathBuf,
    pub token: PathBuf,
}

impl Paths {
    pub fn of(name: &SessionName) -> Self {
        Self::in_dir(&dir(), name)
    }

    fn in_dir(dir: &Path, name: &SessionName) -> Self {
        Self {
            sock: dir.join(format!("{name}.sock")),
            token: dir.join(format!("{name}.token")),
        }
    }

    fn remove(&self) {
        let _ = std::fs::remove_file(&self.sock);
        let _ = std::fs::remove_file(&self.token);
    }
}

/// A name of our own, ready for requests. Dropping it removes the socket and
/// the token, and leaves the lock file, so the name is never given out again.
pub struct Endpoint {
    pub name: SessionName,
    pub token: String,
    pub listener: UnixListener,
    paths: Paths,
}

impl Endpoint {
    pub fn open(stem: &str, marks: Marks) -> Result<Self> {
        Self::open_in(&dir(), stem, marks, || random_hex(DIGITS / 2))
    }

    fn open_in(
        dir: &Path,
        stem: &str,
        marks: Marks,
        mut draw: impl FnMut() -> Result<String>,
    ) -> Result<Self> {
        for _ in 0..DRAWS {
            let name = SessionName::new(stem, marks, &draw()?).context("not a session name")?;
            match private().open(dir.join(format!("{name}.lock"))) {
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                taken => drop(taken.with_context(|| format!("take the name {name}"))?),
            }
            let paths = Paths::in_dir(dir, &name);
            let ready = (|| {
                let token = random_hex(TOKEN_BYTES)?;
                private().open(&paths.token)?.write_all(token.as_bytes())?;
                let listener = UnixListener::bind(&paths.sock)
                    .with_context(|| format!("listen on {}", paths.sock.display()))?;
                listener.set_nonblocking(true)?;
                Ok((token, listener))
            })();
            let (token, listener) = ready.inspect_err(|_: &anyhow::Error| paths.remove())?;
            return Ok(Self {
                name,
                token,
                listener,
                paths,
            });
        }
        bail!("no free name for {stem} after {DRAWS} tries")
    }
}

impl Endpoint {
    /// Remove the socket and the token.
    pub fn close(&self) {
        self.paths.remove();
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.close();
    }
}

/// A new file only we can read. Fails if there is one already.
fn private() -> OpenOptions {
    let mut o = OpenOptions::new();
    o.create_new(true).write(true).mode(0o600);
    o
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::getrandom(&mut buf).map_err(|e| anyhow::anyhow!("no random bytes: {e}"))?;
    Ok(hex::encode(buf))
}

/// Create the session dir, or check the one there is ours alone. `$TMPDIR`
/// can be the shared `/tmp`, where someone else could have made it first.
pub fn ensure_dir() -> Result<()> {
    let dir = dir();
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("create {}", dir.display()));
        }
        _ => {}
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    ensure!(
        meta.is_dir() && meta.uid() == me && meta.permissions().mode() & 0o077 == 0,
        "{} must be a directory only you can use (mode 0700)",
        dir.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        // Short: the socket path has to fit in `sun_path`.
        tempfile::Builder::new().prefix("p").tempdir().unwrap()
    }

    fn draws(digits: &[&str]) -> impl FnMut() -> Result<String> {
        let mut left: Vec<String> = digits.iter().rev().map(ToString::to_string).collect();
        move || left.pop().context("drew too often")
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_stopped_sessions_name_is_not_given_out_again() {
        let t = tmp();
        let open = |d: &[&str]| Endpoint::open_in(t.path(), "s", Marks::default(), draws(d));
        let first = open(&["00000001"]).unwrap();
        assert_eq!(first.name.to_string(), "s-00000001");
        drop(first);
        assert_eq!(files(t.path()), ["s-00000001.lock"]);
        let second = open(&["00000001", "00000002"]).unwrap();
        assert_eq!(second.name.to_string(), "s-00000002");
    }

    #[test]
    fn drawing_the_same_name_forever_is_an_error() {
        let t = tmp();
        let open = || Endpoint::open_in(t.path(), "s", Marks::default(), || Ok("00000001".into()));
        let _held = open().unwrap();
        assert!(open().is_err());
    }

    #[test]
    fn a_name_that_cannot_listen_leaves_no_socket_or_token() {
        let t = tmp();
        // Too long for a socket address, so `bind` fails after the token.
        let deep = t.path().join("d".repeat(120));
        std::fs::create_dir(&deep).unwrap();
        assert!(Endpoint::open_in(&deep, "s", Marks::default(), draws(&["00000001"])).is_err());
        assert_eq!(files(&deep), ["s-00000001.lock"]);
    }
}
