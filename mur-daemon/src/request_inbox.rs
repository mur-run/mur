//! One pass over a request inbox, shared by the fleet, jobs and snapshot sweeps.
//!
//! A supervised sweep starts again after a panic (#3282), so a request that is still on disk then
//! would be served twice, or would panic every pass and hold up the requests sorted after it.

use std::path::{Path, PathBuf};

const REQUEST_EXT: &str = "yaml";

/// Serve every request in `dir`, in name order. `what` names the kind of request in the log.
///
/// Single-shot: the file is gone once `serve` ends, whether it launched, refused or panicked.
pub fn drain(
    dir: &Path,
    what: &str,
    mut serve: impl FnMut(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == REQUEST_EXT))
        .collect();
    paths.sort();
    for path in paths {
        let consumed = RemoveOnDrop(&path);
        let verdict = serve(&path);
        drop(consumed);
        if let Err(e) = verdict {
            tracing::warn!(request = %path.display(), error = %format!("{e:#}"), "{what} request rejected");
        }
    }
    Ok(())
}

/// Removes the file on unwind too, which a plain `remove_file` after the call would not.
pub(crate) struct RemoveOnDrop<'a>(pub(crate) &'a Path);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        if let Err(e) = remove(self.0) {
            tracing::warn!(file = %self.0.display(), error = %e, "request file not removed; a request left behind is served again");
        }
    }
}

/// Already gone counts as removed.
fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    fn name(p: &Path) -> String {
        p.file_name().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn a_request_that_panics_is_not_served_again_and_does_not_block_the_next() {
        let tmp = tempfile::TempDir::new().unwrap();
        for f in ["a.yaml", "b.yaml"] {
            std::fs::write(tmp.path().join(f), "").unwrap();
        }
        let mut served = Vec::new();
        let mut pass = || {
            drain(tmp.path(), "test", |p| {
                served.push(name(p));
                assert!(!p.ends_with("a.yaml"), "poison");
                Ok(())
            })
        };
        assert!(catch_unwind(AssertUnwindSafe(&mut pass)).is_err());
        // What the supervisor does next: start over.
        pass().unwrap();
        pass().unwrap();
        assert_eq!(served, ["a.yaml", "b.yaml"]);
    }

    #[test]
    fn a_refused_request_is_consumed_and_other_files_are_left_alone() {
        let tmp = tempfile::TempDir::new().unwrap();
        for f in ["a.yaml", "b.yaml", "half-written.tmp"] {
            std::fs::write(tmp.path().join(f), "").unwrap();
        }
        let mut served = Vec::new();
        drain(tmp.path(), "test", |p| {
            served.push(name(p));
            anyhow::bail!("refused")
        })
        .unwrap();
        assert_eq!(served, ["a.yaml", "b.yaml"]);
        let left: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| name(&e.unwrap().path()))
            .collect();
        assert_eq!(left, ["half-written.tmp"]);
    }

    #[test]
    fn only_a_file_that_is_still_there_counts_as_not_removed() {
        let tmp = tempfile::TempDir::new().unwrap();
        remove(&tmp.path().join("absent")).unwrap();
        // `remove_file` refuses a directory on every platform.
        let stuck = tmp.path().join("stuck.yaml");
        std::fs::create_dir(&stuck).unwrap();
        assert!(remove(&stuck).is_err());
    }

    #[test]
    fn a_missing_inbox_is_empty() {
        let tmp = tempfile::TempDir::new().unwrap();
        drain(&tmp.path().join("absent"), "test", |_| unreachable!()).unwrap();
    }
}
