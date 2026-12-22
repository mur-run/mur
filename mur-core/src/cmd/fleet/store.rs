//! Fleet YAML store — load / save / list fleets under `~/.mur/fleets/<name>/fleet.yaml`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use mur_common::fleet::{Fleet, valid_fleet_name};

/// Directory that holds all fleet subdirectories.
pub fn fleets_dir(mur_home: &Path) -> PathBuf {
    mur_home.join("fleets")
}

/// Directory for a single fleet.
pub fn fleet_dir(mur_home: &Path, name: &str) -> PathBuf {
    fleets_dir(mur_home).join(name)
}

/// Where a fleet's RUNS write: job queue, progress record, event log,
/// parallel-track state. Separate from [`fleet_dir`], which is the fleet's
/// definition — see `mur_common::paths::FLEET_STATE` for why.
pub fn state_dir(mur_home: &Path, name: &str) -> PathBuf {
    mur_common::paths::fleet_state_dir(mur_home, name)
}

/// Path to `fleet.yaml` for a single fleet.
pub fn fleet_path(mur_home: &Path, name: &str) -> PathBuf {
    fleet_dir(mur_home, name).join("fleet.yaml")
}

/// Lock file in a fleet's definition dir. Every writer of `fleet.yaml` in
/// this crate holds it — [`save_fleet`], [`update_fleet`] and
/// `mur fleet proposal accept` — so a read-modify-write never interleaves
/// with another and no accept replaces a version it did not back up.
pub const FLEET_LOCK_FILE: &str = ".fleet.lock";

/// An exclusive hold on a fleet's [`FLEET_LOCK_FILE`]; released on drop.
#[derive(Debug)]
pub struct FleetLock {
    _file: std::fs::File,
}

/// How [`lock_fleet`] reacts when another writer holds the lock.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LockWait {
    /// Wait for it: short CLI edits queue behind one another.
    Block,
    /// Return [`LockBusy`] at once.
    Try,
}

/// The lock is held by another writer — the only lock failure worth retrying.
#[derive(Debug)]
pub struct LockBusy;

impl std::fmt::Display for LockBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another command is changing this fleet")
    }
}

impl std::error::Error for LockBusy {}

/// Take the fleet's write lock. Contention under [`LockWait::Try`] is
/// reported as [`LockBusy`]; any other failure carries the lock's path so it
/// is not mistaken for a busy fleet and retried forever.
pub fn lock_fleet(mur_home: &Path, name: &str, wait: LockWait) -> Result<FleetLock> {
    use fs2::FileExt;
    if !valid_fleet_name(name) {
        bail!("invalid fleet name '{name}': use lowercase letters, digits, '-' or '_'");
    }
    let dir = fleet_dir(mur_home, name);
    std::fs::create_dir_all(&dir).with_context(|| format!("create fleet dir {}", dir.display()))?;
    let path = dir.join(FLEET_LOCK_FILE);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open the fleet lock {}", path.display()))?;
    let got = match wait {
        LockWait::Block => file.lock_exclusive(),
        LockWait::Try => file.try_lock_exclusive(),
    };
    match got {
        Ok(()) => Ok(FleetLock { _file: file }),
        Err(e) if is_contended(&e) => Err(LockBusy.into()),
        Err(e) => Err(e).with_context(|| format!("lock {}", path.display())),
    }
}

fn is_contended(e: &std::io::Error) -> bool {
    let busy = fs2::lock_contended_error();
    e.kind() == std::io::ErrorKind::WouldBlock
        || (busy.raw_os_error().is_some() && e.raw_os_error() == busy.raw_os_error())
}

/// Persist a fleet to disk. Creates parent directories as needed.
///
/// C2b defense-in-depth: rejects an invalid fleet name at the store layer so
/// the raw API can never write a traversal path regardless of caller.
///
/// For a change to an existing fleet use [`update_fleet`]: this writes the
/// whole file and would drop an edit made since the caller loaded it.
pub fn save_fleet(mur_home: &Path, fleet: &Fleet) -> Result<()> {
    let _lock = lock_fleet(mur_home, &fleet.name, LockWait::Block)?;
    write_fleet_locked(mur_home, fleet)
}

/// Load, change and save one fleet under its write lock, so nothing that
/// takes the lock can change the file between the read and the write.
pub fn update_fleet<T>(
    mur_home: &Path,
    name: &str,
    change: impl FnOnce(&mut Fleet) -> Result<T>,
) -> Result<T> {
    // Load once before locking so a missing fleet fails with the usual error
    // and no empty directory is left behind for the lock file.
    load_fleet(mur_home, name)?;
    let _lock = lock_fleet(mur_home, name, LockWait::Block)?;
    let mut fleet = load_fleet(mur_home, name)?;
    let out = change(&mut fleet)?;
    // The write path comes from `fleet.name`; only the fleet whose lock is
    // held may be written.
    if fleet.name != name {
        bail!(
            "not saved: the change would write fleet '{}' but holds the lock of \
             locked fleet '{name}'",
            fleet.name
        );
    }
    write_fleet_locked(mur_home, &fleet)?;
    Ok(out)
}

/// The write itself; the caller holds the fleet lock. A fresh temp file is
/// renamed over `fleet.yaml`, so nothing already at the temp name is written
/// through and a crash never leaves half a file.
fn write_fleet_locked(mur_home: &Path, fleet: &Fleet) -> Result<()> {
    use std::io::Write;
    if !valid_fleet_name(&fleet.name) {
        bail!(
            "invalid fleet name '{}': use lowercase letters, digits, '-' or '_'",
            fleet.name
        );
    }
    let dir = fleet_dir(mur_home, &fleet.name);
    std::fs::create_dir_all(&dir).with_context(|| format!("create fleet dir {}", dir.display()))?;
    let path = fleet_path(mur_home, &fleet.name);
    let yaml = serde_yaml::to_string(fleet).context("serialize fleet")?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".fleet.")
        .suffix(".yaml.tmp")
        .tempfile_in(&dir)
        .with_context(|| format!("create a temp file in {}", dir.display()))?;
    tmp.write_all(yaml.as_bytes()).context("write fleet.yaml")?;
    tmp.persist(&path)
        .map_err(|e| e.error)
        .with_context(|| format!("rename to {}", path.display()))?;
    Ok(())
}

/// Load a fleet from disk. Errors if the fleet does not exist.
pub fn load_fleet(mur_home: &Path, name: &str) -> Result<Fleet> {
    if !valid_fleet_name(name) {
        bail!("invalid fleet name '{name}': use lowercase letters, digits, '-' or '_'");
    }
    let path = fleet_path(mur_home, name);
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("fleet '{name}' not found at {}", path.display()))?;
    // One parser for runs and for `fleet_propose` (#2994): what a proposal is
    // checked against is exactly what a run will load.
    let fleet = mur_common::fleet_proposal::parse_fleet(&raw, name).map_err(anyhow::Error::msg)?;
    // A copied directory can hold a file that names another fleet. Saving it
    // would write that other fleet's file without its lock, so it never loads.
    if fleet.name != name {
        bail!(
            "{} names fleet '{}', not '{name}': fix the `name:` line or the directory",
            path.display(),
            fleet.name
        );
    }
    Ok(fleet)
}

/// List the names of all persisted fleets (sorted).
pub fn list_fleets(mur_home: &Path) -> Result<Vec<String>> {
    let dir = fleets_dir(mur_home);
    if !dir.exists() {
        return Ok(vec![]);
    }
    let mut names = Vec::new();
    for entry in
        std::fs::read_dir(&dir).with_context(|| format!("read fleets dir {}", dir.display()))?
    {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_dir() {
            let candidate = fleet_path(mur_home, entry.file_name().to_string_lossy().as_ref());
            if candidate.exists() {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::fleet::Fleet;

    /// An update waits for a writer holding the fleet lock and then edits
    /// what that writer left, so neither change is lost.
    #[test]
    fn update_fleet_waits_for_the_lock_and_keeps_the_other_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(fleet_dir(&home, "dev")).unwrap();
        std::fs::write(
            fleet_path(&home, "dev"),
            "name: dev\nchannel_id: fleet-dev\nmembers: [a]\n",
        )
        .unwrap();
        let held = lock_fleet(&home, "dev", LockWait::Try).unwrap();
        let h2 = home.clone();
        let t = std::thread::spawn(move || {
            update_fleet(&h2, "dev", |f| {
                f.members.push("c".into());
                Ok(())
            })
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!t.is_finished(), "the update waits for the holder");
        let mut g = load_fleet(&home, "dev").unwrap();
        g.members.push("b".into());
        write_fleet_locked(&home, &g).unwrap();
        drop(held);
        t.join().unwrap().unwrap();
        assert_eq!(load_fleet(&home, "dev").unwrap().members, ["a", "b", "c"]);
    }

    /// Two fleets on disk; `alpha/fleet.yaml` may claim another name.
    fn two_fleets(home: &Path, alpha_yaml: &str) -> (String, String) {
        let beta = "name: beta\nchannel_id: fleet-beta\nmembers: [b]\n".to_string();
        for (n, y) in [("alpha", alpha_yaml), ("beta", beta.as_str())] {
            std::fs::create_dir_all(fleet_dir(home, n)).unwrap();
            std::fs::write(fleet_path(home, n), y).unwrap();
        }
        (alpha_yaml.to_string(), beta)
    }

    fn raw(home: &Path, n: &str) -> String {
        std::fs::read_to_string(fleet_path(home, n)).unwrap()
    }

    /// A copied directory whose file names another fleet: updating it must
    /// not write to that other fleet, whose lock it does not hold.
    #[test]
    fn update_refuses_a_file_that_names_another_fleet() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let (a, b) = two_fleets(home, "name: beta\nchannel_id: fleet-beta\nmembers: [x]\n");
        let err = update_fleet(home, "alpha", |f| {
            f.members.push("y".into());
            Ok(())
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("names fleet 'beta'"), "{err:#}");
        assert_eq!(raw(home, "alpha"), a);
        assert_eq!(raw(home, "beta"), b);
    }

    /// The change itself may not move the write to another fleet.
    #[test]
    fn update_refuses_a_change_that_renames_the_fleet() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let (a, b) = two_fleets(home, "name: alpha\nchannel_id: fleet-alpha\nmembers: [a]\n");
        let err = update_fleet(home, "alpha", |f| {
            f.name = "beta".into();
            Ok(())
        })
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("locked fleet 'alpha'"),
            "{err:#}"
        );
        assert_eq!(raw(home, "alpha"), a);
        assert_eq!(raw(home, "beta"), b);
    }

    #[test]
    fn updating_a_missing_fleet_leaves_no_directory() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(update_fleet(tmp.path(), "nope", |_| Ok(())).is_err());
        assert!(!fleet_dir(tmp.path(), "nope").exists());
    }

    /// C2b — save_fleet must refuse an invalid (traversal) fleet name at the store layer.
    #[test]
    fn save_fleet_refuses_traversal_name() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bad = Fleet {
            name: "../../evil".into(),
            display_name: String::new(),
            goal: "g".into(),
            router: None,
            members: vec![],
            channel_id: "fleet-evil".into(),
            procedure: vec![],
            rules: vec![],
            skills: vec![],
            loop_cfg: None,
            team_id: None,
            parallel: None,
            hitl: None,
            requires_programs: vec![],
            limits: None,
            needs: vec![],
        };
        let err = save_fleet(home, &bad).unwrap_err();
        assert!(
            format!("{err:#}").contains("invalid fleet name"),
            "expected traversal refusal, got: {err:#}"
        );
        // Nothing must be written outside the home.
        assert!(
            !home.join("..").join("evil").exists(),
            "traversal path must not be created"
        );
    }

    #[test]
    fn save_load_list_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let f = Fleet {
            name: "dev".into(),
            display_name: String::new(),
            goal: "g".into(),
            router: None,
            members: vec!["pm".into()],
            channel_id: "fleet-dev".into(),
            procedure: vec![],
            team_id: None,
            rules: vec![],
            skills: vec![],
            loop_cfg: None,
            parallel: None,
            hitl: None,
            requires_programs: vec![],
            limits: None,
            needs: vec![],
        };
        save_fleet(home, &f).unwrap();
        assert!(fleet_path(home, "dev").exists());
        assert_eq!(load_fleet(home, "dev").unwrap(), f);
        assert_eq!(list_fleets(home).unwrap(), vec!["dev".to_string()]);
        assert!(load_fleet(home, "missing").is_err());
    }
}
