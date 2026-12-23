//! Start VLC and drive its HTTP interface. Unsandboxed processes only.
//!
//! Everything lives in `<mur_home>/secrets/vlc/`, which every agent's sandbox
//! denies. The password reaches VLC through a private config file: argv is
//! readable by any process on the machine.

use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fs2::FileExt;
use mur_common::media::{VlcStatus, newest_file, parse_status_xml};
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::VlcError;
use crate::wire::Action;

#[cfg(target_os = "macos")]
const DEFAULT_VLC_PATH: &str = "/Applications/VLC.app/Contents/MacOS/VLC";
#[cfg(not(target_os = "macos"))]
const DEFAULT_VLC_PATH: &str = "/usr/bin/vlc";
/// Overrides [`DEFAULT_VLC_PATH`].
const VLC_PATH_ENV: &str = "MUR_VLC_PATH";

const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const START_TIMEOUT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(100);
/// `in_play` starts playback asynchronously; nudging sooner races it.
const AUTOPLAY_GRACE: Duration = Duration::from_millis(600);
const FRAME_TIMEOUT: Duration = Duration::from_secs(3);
/// A finished PNG ends with this chunk.
const PNG_END: &[u8] = b"IEND\xaeB`\x82";

/// How to reach the VLC that MUR started.
#[derive(Serialize, Deserialize)]
struct Endpoint {
    port: u16,
    password: String,
}

pub struct Vlc {
    dir: PathBuf,
    http: reqwest::blocking::Client,
}

impl Vlc {
    /// Blocking: do not call from an async task.
    pub fn new(mur_home: &Path) -> Result<Self, VlcError> {
        Ok(Self {
            dir: mur_home.join("secrets").join("vlc"),
            // An inherited HTTP_PROXY must never see the password.
            http: reqwest::blocking::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(HTTP_TIMEOUT)
                .build()?,
        })
    }

    /// Play `mrl`, starting VLC when needed.
    pub fn open(&self, mrl: &str) -> Result<VlcStatus, VlcError> {
        let _lock = self.lock()?;
        let end = match self.running() {
            Ok(end) => end,
            Err(VlcError::NotRunning) => self.start()?,
            Err(e) => return Err(e),
        };
        let mut status = self.command(&end, "in_play", &[("input", mrl)])?;
        let deadline = Instant::now() + AUTOPLAY_GRACE;
        while is_idle(&status) {
            if Instant::now() >= deadline {
                return self.command(&end, "pl_play", &[]);
            }
            std::thread::sleep(POLL);
            status = self.status_at(&end)?;
        }
        Ok(status)
    }

    pub fn playback(&self, action: Action) -> Result<VlcStatus, VlcError> {
        let end = self.running()?;
        let (name, value) = action.command();
        match value {
            Some(v) => self.command(&end, name, &[("val", &v.to_string())]),
            None => self.command(&end, name, &[]),
        }
    }

    pub fn status(&self) -> Result<VlcStatus, VlcError> {
        self.status_at(&self.running()?)
    }

    /// The current frame, as an open PNG no longer reachable by path.
    pub fn snapshot(&self) -> Result<File, VlcError> {
        let _lock = self.lock()?;
        let end = self.running()?;
        let dir = self.snapshot_dir();
        // With the lock held, whatever appears after this is our frame.
        while let Some(old) = newest_file(&dir) {
            fs::remove_file(old)?;
        }
        self.command(&end, "snapshot", &[])?;
        let deadline = Instant::now() + FRAME_TIMEOUT;
        loop {
            if let Some(path) = newest_file(&dir)
                && let Some(file) = finished_png(&path)?
            {
                fs::remove_file(&path)?;
                return Ok(file);
            }
            if Instant::now() >= deadline {
                return Err(VlcError::NoFrame);
            }
            std::thread::sleep(POLL);
        }
    }

    fn snapshot_dir(&self) -> PathBuf {
        self.dir.join("snapshots")
    }

    fn endpoint_path(&self) -> PathBuf {
        self.dir.join("endpoint.json")
    }

    /// One VLC for every MUR process: starting it and taking a frame are
    /// serialized.
    fn lock(&self) -> Result<File, VlcError> {
        create_private_dir(&self.dir)?;
        let file = File::create(self.dir.join("lock"))?;
        file.lock_exclusive()?;
        Ok(file)
    }

    /// The endpoint of a VLC that answers with our password.
    fn running(&self) -> Result<Endpoint, VlcError> {
        let raw = match fs::read(self.endpoint_path()) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(VlcError::NotRunning),
            Err(e) => return Err(e.into()),
        };
        let end = serde_json::from_slice(&raw).map_err(|_| VlcError::NotRunning)?;
        match self.status_at(&end) {
            Ok(_) => Ok(end),
            Err(VlcError::Http(_)) => Err(VlcError::NotRunning),
            Err(e) => Err(e),
        }
    }

    /// Fresh port and password every time: whoever took the old port since
    /// may have been sent the old password.
    fn start(&self) -> Result<Endpoint, VlcError> {
        let program = find_vlc().ok_or(VlcError::NotInstalled)?;
        let end = Endpoint {
            port: TcpListener::bind("127.0.0.1:0")?.local_addr()?.port(),
            password: new_password(),
        };
        create_private_dir(&self.snapshot_dir())?;
        let config = self.dir.join("vlcrc");
        write_private(&config, config_text(&end.password).as_bytes())?;
        let mut child = launch(&program, &config, end.port, &self.snapshot_dir())?;
        let deadline = Instant::now() + START_TIMEOUT;
        while self.status_at(&end).is_err() {
            if Instant::now() >= deadline || child.try_wait()?.is_some() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(VlcError::StartTimeout);
            }
            std::thread::sleep(POLL);
        }
        write_private(&self.endpoint_path(), &serde_json::to_vec(&end)?)?;
        // Reap it when the user quits VLC; it may also outlive us.
        std::thread::spawn(move || child.wait());
        Ok(end)
    }

    fn status_at(&self, end: &Endpoint) -> Result<VlcStatus, VlcError> {
        Ok(parse_status_xml(&self.get(end, &[])?))
    }

    fn command(
        &self,
        end: &Endpoint,
        name: &str,
        extra: &[(&str, &str)],
    ) -> Result<VlcStatus, VlcError> {
        let mut query = vec![("command", name)];
        query.extend_from_slice(extra);
        Ok(parse_status_xml(&self.get(end, &query)?))
    }

    fn get(&self, end: &Endpoint, query: &[(&str, &str)]) -> Result<String, VlcError> {
        // VLC decodes `%20`, not a form-encoded `+`.
        let query: Vec<String> = query
            .iter()
            .map(|(k, v)| format!("{k}={}", percent_encode(v)))
            .collect();
        let url = format!(
            "http://127.0.0.1:{}/requests/status.xml?{}",
            end.port,
            query.join("&")
        );
        let reply = self
            .http
            .get(url)
            .basic_auth("", Some(&end.password))
            .send()
            .and_then(|r| r.error_for_status())
            .and_then(|r| r.text());
        // The URL names what the user is watching; keep it out of errors.
        reply.map_err(|e| e.without_url().into())
    }
}

fn is_idle(s: &VlcStatus) -> bool {
    matches!(s.state.as_str(), "stopped" | "")
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The file, rewound, once VLC has written all of it.
fn finished_png(path: &Path) -> io::Result<Option<File>> {
    let mut file = File::open(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    file.rewind()?;
    Ok(bytes.ends_with(PNG_END).then_some(file))
}

fn find_vlc() -> Option<PathBuf> {
    let path = std::env::var_os(VLC_PATH_ENV).unwrap_or_else(|| DEFAULT_VLC_PATH.into());
    Some(PathBuf::from(path)).filter(|p| p.is_file())
}

fn new_password() -> String {
    let mut buf = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// `qt-privacy-ask`: a fresh config would otherwise open a dialog on Linux.
fn config_text(password: &str) -> String {
    format!("[lua]\nhttp-password={password}\n\n[qt]\nqt-privacy-ask=0\n")
}

fn launch(program: &Path, config: &Path, port: u16, snapshots: &Path) -> io::Result<Child> {
    let mut cmd = Command::new(program);
    cmd.arg("--config")
        .arg(config)
        .args(["--extraintf=http", "--http-host=127.0.0.1"])
        .arg(format!("--http-port={port}"))
        .arg("--snapshot-format=png")
        .arg(format!("--snapshot-path={}", snapshots.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Its own group: stopping the agent must not close the user's video.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    cmd.spawn()
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Replace `path` with a file only its owner can read, from the first byte.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&tmp)?.write_all(bytes)?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
#[path = "control_tests.rs"]
mod tests;
