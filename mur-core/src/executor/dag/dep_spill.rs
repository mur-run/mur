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
    /// plane. `None` for a legacy run with no `run_id`: there is no run
    /// directory to name, so the excerpt falls back to the bare marker.
    pub(crate) fn for_run(mur_home: &Path, run_id: &str) -> Option<Self> {
        let run = safe_segment(run_id)?;
        let author = mur_common::paths::run_owner_from_env()
            .unwrap_or_else(|| crate::channel_writer::CONTROL_PLANE_AGENT.to_string());
        let dir = mur_common::paths::agent_shared_dir(mur_home, &author)
            .join(run)
            .join(SPILL_SUBDIR);
        Some(Self { dir })
    }

    #[cfg(test)]
    pub(super) fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Write `text` as `<dep>.md` (temp file + rename), returning its path.
    fn write(&self, dep: &str, text: &str) -> std::io::Result<PathBuf> {
        let name = safe_segment(dep).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "unsafe step id")
        })?;
        std::fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(format!("{name}.md"));
        let tmp = self.dir.join(format!(".{name}.md.tmp"));
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &path)?;
        Ok(path)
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
        None => "full output not saved (run has no run_id)".to_string(),
    };
    format!(
        "{}\n…[truncated: showing {shown} of {total} chars; {where_}]",
        &s[..end]
    )
}
