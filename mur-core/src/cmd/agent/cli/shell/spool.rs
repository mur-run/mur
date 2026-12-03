//! Per-job spool files: the full output of a `!command`, kept on disk so the
//! live tail and the card can stay small.
//!
//! One directory per murmur session, `<mur_home>/tmp/murmur-jobs/<pid>`, one
//! file per command generation. The directory is removed when murmur exits;
//! [`sweep_stale`] removes the ones a crashed session left behind.
//!
//! The spool is best-effort. Nothing the user sees while a command runs
//! depends on it, so an IO error here is swallowed rather than surfaced.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use mur_common::repo_walk::SCRATCH_ROOT;

/// Most bytes of output kept per job. Further output is dropped, once, with
/// [`SPOOL_TRUNCATED_NOTE`].
pub const SPOOL_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Directory under `<mur_home>/<SCRATCH_ROOT>` holding every session's spool.
pub const SPOOL_DIR: &str = "murmur-jobs";

/// Written once, on its own line, when a spool reaches its cap.
pub const SPOOL_TRUNCATED_NOTE: &str = "[spool truncated at 64 MiB — further output not kept]";

/// Where generation `gen_id`'s spool lives inside a session dir.
pub fn spool_path(dir: &Path, gen_id: u64) -> PathBuf {
    dir.join(format!("{gen_id}.log"))
}

/// `<home>/tmp/murmur-jobs/<pid>`: the spool directory of the murmur session
/// running as `pid`.
pub fn session_dir(home: &Path, pid: u32) -> PathBuf {
    spool_root(home).join(pid.to_string())
}

fn spool_root(home: &Path) -> PathBuf {
    home.join(SCRATCH_ROOT).join(SPOOL_DIR)
}

/// Remove the spool directories of sessions that are no longer running.
/// Returns how many were removed.
///
/// A session directory is named after its pid, so an entry whose name is not
/// a number is not ours and is left alone.
pub fn sweep_stale(home: &Path, alive: impl Fn(u32) -> bool) -> usize {
    let Ok(entries) = std::fs::read_dir(spool_root(home)) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
                .is_some_and(|pid| !alive(pid))
        })
        .filter(|e| std::fs::remove_dir_all(e.path()).is_ok())
        .count()
}

/// Is a process with this pid running? The production `alive` for
/// [`sweep_stale`].
///
/// `EPERM` means the pid exists but belongs to someone else, which still
/// counts: a recycled pid costs a leftover directory, never a live session's
/// output.
#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    // A pid that does not fit `pid_t` cannot be a process. Casting it would
    // wrap negative, and `kill` reads a negative pid as a process group.
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 probes existence only.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Without a cheap liveness probe, never sweep.
#[cfg(not(unix))]
pub fn pid_alive(_pid: u32) -> bool {
    true
}

/// One job's output file, capped at [`SPOOL_MAX_BYTES`].
pub struct Spool {
    path: PathBuf,
    file: File,
    written: u64,
    cap: u64,
    capped: bool,
}

impl Spool {
    /// Create (or truncate) `<dir>/<gen_id>.log`, creating `dir` if needed.
    pub fn create(dir: &Path, gen_id: u64) -> io::Result<Spool> {
        Self::create_capped(dir, gen_id, SPOOL_MAX_BYTES)
    }

    pub(super) fn create_capped(dir: &Path, gen_id: u64, cap: u64) -> io::Result<Spool> {
        std::fs::create_dir_all(dir)?;
        let path = spool_path(dir, gen_id);
        let file = File::options()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&path)?;
        Ok(Spool {
            path,
            file,
            written: 0,
            cap,
            capped: false,
        })
    }

    /// Append `chunk`. Once the cap is reached, the part that still fits is
    /// written, then the truncation note, and every later chunk is dropped.
    pub fn write(&mut self, chunk: &str) {
        if self.capped {
            return;
        }
        let room = self.cap.saturating_sub(self.written);
        if chunk.len() as u64 <= room {
            let _ = self.file.write_all(chunk.as_bytes());
            self.written += chunk.len() as u64;
            return;
        }
        // `room < chunk.len()` here, so it fits `usize`.
        let mut cut = room as usize;
        while !chunk.is_char_boundary(cut) {
            cut -= 1;
        }
        let _ = self.file.write_all(&chunk.as_bytes()[..cut]);
        let _ = writeln!(self.file, "\n{SPOOL_TRUNCATED_NOTE}");
        self.written += cut as u64;
        self.capped = true;
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The last `max` bytes of the file at `path`, starting on a character
/// boundary (so possibly a few bytes fewer).
pub fn read_tail(path: &Path, max: u64) -> io::Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let take = max.min(len);
    file.seek(SeekFrom::Start(len - take))?;
    let mut bytes = Vec::with_capacity(take as usize);
    file.read_to_end(&mut bytes)?;
    // A cut inside a multi-byte character leaves its continuation bytes at
    // the front. Drop them instead of showing a replacement character.
    let start = if take < len {
        bytes
            .iter()
            .position(|b| b & 0xC0 != 0x80)
            .unwrap_or(bytes.len())
    } else {
        0
    };
    Ok(String::from_utf8_lossy(&bytes[start..]).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_past_the_cap_are_dropped_with_one_note() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Spool::create_capped(d.path(), 1, 10).unwrap();
        s.write("0123456789abc");
        s.write("more");
        let text = std::fs::read_to_string(s.path()).unwrap();
        assert!(text.starts_with("0123456789"));
        assert_eq!(text.matches(SPOOL_TRUNCATED_NOTE).count(), 1);
        assert!(!text.contains("more"));
        assert!(!text.contains("abc"));
    }

    #[test]
    fn the_cap_never_splits_a_character() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Spool::create_capped(d.path(), 1, 2).unwrap();
        s.write("aéz");
        let text = std::fs::read_to_string(s.path()).unwrap();
        assert!(text.starts_with("a\n"), "{text:?}");
    }

    #[test]
    fn read_tail_returns_the_last_bytes_on_a_char_boundary() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Spool::create(d.path(), 2).unwrap();
        s.write("héllo wörld");
        let t = read_tail(s.path(), 5).unwrap();
        assert!("héllo wörld".ends_with(&t) && t.len() <= 5);
        // Four bytes back lands inside `ö`; the half character is dropped.
        assert_eq!(read_tail(s.path(), 4).unwrap(), "rld");
        assert_eq!(read_tail(s.path(), 1024).unwrap(), "héllo wörld");
    }

    #[test]
    fn sweep_removes_dead_session_dirs_and_keeps_live_ones() {
        let home = tempfile::tempdir().unwrap();
        let (dead, live) = (session_dir(home.path(), 111), session_dir(home.path(), 222));
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::create_dir_all(&live).unwrap();
        assert_eq!(sweep_stale(home.path(), |p| p == 222), 1);
        assert!(!dead.exists() && live.exists());
    }

    #[test]
    fn sweep_ignores_non_numeric_entries() {
        let home = tempfile::tempdir().unwrap();
        let odd = session_dir(home.path(), 1).with_file_name("notes");
        std::fs::create_dir_all(&odd).unwrap();
        assert_eq!(sweep_stale(home.path(), |_| false), 0);
        assert!(odd.exists());
    }

    #[test]
    fn sweep_without_a_spool_root_removes_nothing() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(sweep_stale(home.path(), |_| false), 0);
    }

    #[cfg(unix)]
    #[test]
    fn pid_alive_knows_this_process_and_rejects_an_impossible_pid() {
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(u32::MAX));
    }
}
