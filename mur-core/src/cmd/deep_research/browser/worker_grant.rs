//! Whether each research worker may run the Chromium installed right now.
//!
//! The grant names one exact file, and that path carries a revision. After a
//! Chromium upgrade the binary still starts from a terminal while every worker
//! is refused it, so a version check alone says all is well.

use std::io::Write;
use std::path::Path;

use anyhow::Result;
use mur_common::agent::{AgentProfile, SpawnEntitlement, SpawnMode};

use super::super::status::{DEFAULT_FLEET_NAME, collect_status};

/// Same rule the worker's sandbox applies: entries are compared by real path.
fn may_run(spawn: &SpawnEntitlement, bin: &Path) -> bool {
    let real = |p: &String| Path::new(p).canonicalize().ok();
    spawn.mode == SpawnMode::Any
        || spawn.allowed.iter().filter_map(real).any(|p| p == bin)
        || spawn
            .allowed_dirs
            .iter()
            .filter_map(real)
            .any(|d| bin.starts_with(d))
}

/// List the workers that may not run `bin`, and what fixes it. A warning, not
/// an error: the fallback is optional, and refusing it at setup is a choice.
pub(super) fn report(output: &mut dyn Write, mur_home: &Path, bin: &Path) -> Result<()> {
    let workers = collect_status(mur_home, DEFAULT_FLEET_NAME).workers;
    if workers.is_empty() {
        return Ok(());
    }
    let mut refused = Vec::new();
    let mut unread = false;
    for w in &workers {
        match AgentProfile::load(mur_home, &w.name) {
            Ok(p) if may_run(&p.entitlements.processes.spawn, bin) => {}
            Ok(_) => refused.push(w.name.as_str()),
            Err(e) => {
                unread = true;
                writeln!(output, "  ⚠ could not check {}: {e}", w.name)?;
            }
        }
    }
    if !refused.is_empty() {
        writeln!(
            output,
            "  ⚠ not allowed to run it: {}. Rerun `mur deep-research setup`, answer 'yes' to the \
             browser question, then restart them.",
            refused.join(", ")
        )?;
    } else if !unread {
        writeln!(output, "  ✓ every research worker is allowed to run it")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(home: &Path, name: &str, change: impl FnOnce(&mut SpawnEntitlement)) {
        let dir = home.join("agents").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let mut p = AgentProfile::default_for_tests();
        p.entitlements.processes.spawn = SpawnEntitlement {
            mode: SpawnMode::Allowlist,
            allowed: Vec::new(),
            allowed_dirs: Vec::new(),
        };
        change(&mut p.entitlements.processes.spawn);
        let yaml = serde_yaml_ng::to_string(&p).unwrap();
        std::fs::write(dir.join("profile.yaml"), yaml).unwrap();
    }

    /// A home with two Chromium revisions; returns their real paths.
    fn home() -> (tempfile::TempDir, [std::path::PathBuf; 2]) {
        let home = tempfile::tempdir().unwrap();
        let bins = ["old", "new"].map(|rev| {
            let bin = home.path().join(rev).join("shell");
            std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
            std::fs::write(&bin, b"x").unwrap();
            bin.canonicalize().unwrap()
        });
        (home, bins)
    }

    fn text(home: &Path, bin: &Path) -> String {
        let mut out = Vec::new();
        report(&mut out, home, bin).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn a_grant_for_the_previous_revision_is_reported() {
        let (home, [old, new]) = home();
        worker(home.path(), "dr_worker_1", |g| g.allowed.push(s(&new)));
        worker(home.path(), "dr_worker_2", |g| g.allowed.push(s(&old)));
        let out = text(home.path(), &new);
        assert!(out.contains("run it: dr_worker_2."), "{out}");
        assert!(out.contains("mur deep-research setup"), "{out}");
        assert!(!out.contains('✓'), "{out}");
    }

    #[test]
    fn every_way_to_grant_it_counts() {
        let (home, [_, new]) = home();
        let dir = s(new.parent().unwrap());
        worker(home.path(), "dr_worker_1", |g| g.allowed.push(s(&new)));
        worker(home.path(), "dr_worker_2", |g| g.allowed_dirs.push(dir));
        worker(home.path(), "dr_worker_3", |g| g.mode = SpawnMode::Any);
        let out = text(home.path(), &new);
        assert!(out.contains("✓ every research worker"), "{out}");
        assert!(!out.contains('⚠'), "{out}");
    }

    #[test]
    fn a_profile_it_cannot_read_is_never_called_fine() {
        let (home, [_, new]) = home();
        std::fs::create_dir_all(home.path().join("agents/dr_worker_1")).unwrap();
        let out = text(home.path(), &new);
        assert!(out.contains("could not check dr_worker_1"), "{out}");
        assert!(!out.contains('✓'), "{out}");
    }

    #[test]
    fn no_workers_means_nothing_to_say() {
        let (home, [_, new]) = home();
        assert_eq!(text(home.path(), &new), "");
    }
}
