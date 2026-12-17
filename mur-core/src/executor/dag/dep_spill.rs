//! Bounded dependency-output excerpts, with the full text spilled to the
//! Agent Shared Area when the excerpt has to cut.
//!
//! A delegated step receives ONLY its message text, so a dependency output
//! threaded into the sub-goal is all the worker ever sees of it. Cutting that
//! text silently left reviewers judging half a plan with no way to fetch the
//! rest (observed 2026-12-16: a 24,725-byte zh-TW plan cut at 24,000 bytes,
//! four times in one fleet run). Two fixes live here:
//!
//! - the cap counts **chars**, not bytes, so CJK text (3 bytes/char) is not
//!   given a third of the room English gets;
//! - when the cap does cut, the whole output is written to
//!   `<mur_home>/shared/<author>/<run_id>/dep-outputs/<step>.md` — readable by
//!   every agent with `read_file`, no bash approval — and the marker names
//!   that path.

use std::path::{Path, PathBuf};

/// Per-dependency cap, in chars, on the output text threaded into a
/// dependent step's delegated sub-goal. Generous enough for a long plan in
/// any script; bounded so a runaway output can't blow the delegate's context.
/// Anything past it is still reachable through the spill file.
pub(super) const DEP_OUTPUT_EXCERPT_MAX_CHARS: usize = 32_000;

/// Sub-directory of the run's shared directory holding spilled outputs.
const SPILL_SUBDIR: &str = "dep-outputs";

/// Where a run spills dependency outputs too long to thread whole.
#[derive(Debug, Clone)]
pub(crate) struct DepSpill {
    dir: PathBuf,
}

impl DepSpill {
    /// The spill location for `run_id`, authored by the run owner
    /// ([`mur_common::paths::RUN_OWNER_ENV`]) or, failing that, the control
    /// plane. `None` for a legacy run with no `run_id`, or one that is not a
    /// safe path segment: there is no run directory to name, so the excerpt
    /// falls back to the bare marker.
    pub(crate) fn for_run(mur_home: &Path, run_id: &str) -> Option<Self> {
        Self::for_run_as(
            mur_home,
            run_id,
            mur_common::paths::run_owner_from_env().as_deref(),
        )
    }

    /// [`Self::for_run`] with the run owner passed in rather than read from
    /// the environment, so the resolved path is testable without mutating
    /// process-global env in parallel tests.
    pub(super) fn for_run_as(mur_home: &Path, run_id: &str, owner: Option<&str>) -> Option<Self> {
        let Some(run) = safe_segment(run_id) else {
            if !run_id.is_empty() {
                tracing::warn!(
                    run_id,
                    "run_id is not a safe path segment; dep outputs will not spill"
                );
            }
            return None;
        };
        let author = owner.unwrap_or(crate::channel_writer::CONTROL_PLANE_AGENT);
        let dir = mur_common::paths::agent_shared_dir(mur_home, author)
            .join(run)
            .join(SPILL_SUBDIR);
        Some(Self { dir })
    }

    #[cfg(test)]
    pub(super) fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Write `text` as `<dep>.md`, returning its path. The temp file is
    /// created exclusively under a random name (so concurrent writers never
    /// share it and a planted symlink is never followed), renamed into place,
    /// and removed on any failure.
    fn write(&self, dep: &str, text: &str) -> std::io::Result<PathBuf> {
        use std::io::Write as _;
        let name = safe_segment(dep).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "unsafe step id")
        })?;
        std::fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(format!("{name}.md"));
        let mut tmp = tempfile::Builder::new()
            .prefix(&format!(".{name}.md."))
            .suffix(".tmp")
            .tempfile_in(&self.dir)?;
        tmp.write_all(text.as_bytes())?;
        persist_with_retry(tmp, &path)?;
        Ok(path)
    }
}

/// How many times a rename refused with `PermissionDenied` is retried.
///
/// The backoff is exponential, so the worst-case total sleep is
/// `PERSIST_RETRY_BASE * (2^PERSIST_RETRIES - 1)` — about 5.1 s at 10 × 5 ms,
/// on the synchronous executor path. Raising either constant grows that
/// bound geometrically, not linearly.
#[cfg(windows)]
const PERSIST_RETRIES: u32 = 10;
/// Pause before the first retry; doubled on each one after.
#[cfg(windows)]
const PERSIST_RETRY_BASE: std::time::Duration = std::time::Duration::from_millis(5);

/// Rename `tmp` onto `path`. On Windows `MoveFileEx` answers
/// `ERROR_ACCESS_DENIED` while another writer's rename or a reader still
/// holds the target open, so that error is retried with a bounded backoff;
/// elsewhere a rename over an open file just succeeds. On final failure the
/// temp file is dropped, which removes it.
fn persist_with_retry(tmp: tempfile::NamedTempFile, path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let mut tmp = tmp;
        let mut wait = PERSIST_RETRY_BASE;
        for _ in 0..PERSIST_RETRIES {
            match tmp.persist(path) {
                Ok(_) => return Ok(()),
                Err(e) if e.error.kind() == std::io::ErrorKind::PermissionDenied => {
                    tmp = e.file;
                    std::thread::sleep(wait);
                    wait *= 2;
                }
                Err(e) => return Err(e.error),
            }
        }
        tmp.persist(path).map(|_| ()).map_err(|e| e.error)
    }
    #[cfg(not(windows))]
    {
        tmp.persist(path).map(|_| ()).map_err(|e| e.error)
    }
}

/// `s` if it is safe as one path segment (ASCII alnum, `-`, `_`, `.`, not
/// starting with `.`), else `None` — a step or run id is never joined raw.
fn safe_segment(s: &str) -> Option<&str> {
    let ok = !s.is_empty()
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    ok.then_some(s)
}

/// Char-bounded head excerpt of dependency `dep`'s output. When it cuts and
/// `spill` is set, the full text is written there and the marker names the
/// file; if the write fails the marker says so instead of implying a path.
pub(super) fn dep_output_excerpt(dep: &str, s: &str, spill: Option<&DepSpill>) -> String {
    let Some((end, _)) = s.char_indices().nth(DEP_OUTPUT_EXCERPT_MAX_CHARS) else {
        return s.to_string();
    };
    let total = s.chars().count();
    let shown = DEP_OUTPUT_EXCERPT_MAX_CHARS;
    let where_ = match spill.map(|sp| sp.write(dep, s)) {
        Some(Ok(path)) => format!(
            "full output: {} — read it with read_file before acting on this step",
            path.display()
        ),
        Some(Err(e)) => {
            tracing::warn!(dep, error = %e, "could not spill dependency output");
            format!("full output could not be saved: {e}")
        }
        None => "full output not saved (run has a missing or invalid run_id)".to_string(),
    };
    format!(
        "{}\n…[truncated: showing {shown} of {total} chars; {where_}]",
        &s[..end]
    )
}
