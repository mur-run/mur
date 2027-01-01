use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Reject names that could inject extra `zfs` args or escape the dataset
/// namespace. Allowlist mirrors ZFS's own component charset; a leading '-' is
/// refused so a name can never be parsed as a flag. (argv is not a shell, so
/// exploitability is low — but a privileged root daemon should still refuse it.)
pub fn validate_zfs_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 {
        bail!("invalid zfs name length: {name:?}");
    }
    if name.starts_with('-') {
        bail!("zfs name may not start with '-': {name:?}");
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        bail!("zfs name has invalid characters (allowed [A-Za-z0-9_.:-]): {name:?}");
    }
    Ok(())
}

/// Changed paths from `zfs diff` output. Lines are `<type>\t<path>`, except
/// renames (`R\t<old>\t<new>`), which yield the new path.
pub fn parse_zfs_diff_output(output: &str) -> Vec<PathBuf> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let change = fields.next()?;
            let first = fields.next()?;
            let path = match change {
                "R" => fields.next().unwrap_or(first),
                _ => first,
            };
            Some(PathBuf::from(path))
        })
        .collect()
}

/// Return the ZFS dataset name for the given mountpoint path.
pub fn dataset_for_path(path: &Path) -> Result<String> {
    let out = Command::new("zfs")
        .args(["get", "-H", "-o", "value", "name"])
        .arg(path)
        .output()
        .context("zfs get name")?;
    if !out.status.success() {
        bail!("path not on ZFS: {path:?}");
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() || s == "-" {
        bail!("path not on ZFS: {path:?}");
    }
    Ok(s)
}

/// Clone `snap` as a new dataset `dataset` and return its mountpoint.
pub fn zfs_clone(snap: &str, dataset: &str) -> Result<PathBuf> {
    let st = Command::new("zfs")
        .args(["clone", snap, dataset])
        .status()
        .context("zfs clone")?;
    if !st.success() {
        bail!("zfs clone failed");
    }
    mountpoint_of(dataset)
}

/// Create a snapshot `dataset@label` and return the full snapshot name.
pub fn zfs_snapshot(dataset: &str, label: &str) -> Result<String> {
    let snap = format!("{dataset}@{label}");
    let st = Command::new("zfs")
        .args(["snapshot", &snap])
        .status()
        .context("zfs snapshot")?;
    if !st.success() {
        bail!("zfs snapshot failed: {snap}");
    }
    Ok(snap)
}

/// Return the paths changed in `dataset` since a full snapshot ref (e.g.
/// `pool/ds@mur-base`).
pub fn zfs_diff_ref(snap_ref: &str, dataset: &str) -> Result<Vec<PathBuf>> {
    let out = Command::new("zfs")
        .args(["diff", snap_ref, dataset])
        .output()
        .context("zfs diff")?;
    if !out.status.success() {
        bail!("zfs diff failed for {snap_ref}");
    }
    Ok(parse_zfs_diff_output(&String::from_utf8_lossy(&out.stdout)))
}

/// Promote a clone dataset (makes it independent of its origin).
#[allow(dead_code)]
pub fn zfs_promote(dataset: &str) -> Result<()> {
    let st = Command::new("zfs")
        .args(["promote", dataset])
        .status()
        .context("zfs promote")?;
    if !st.success() {
        bail!("zfs promote failed: {dataset}");
    }
    Ok(())
}

/// Recursively destroy a dataset and all its snapshots.
pub fn zfs_destroy(dataset: &str) -> Result<()> {
    let st = Command::new("zfs")
        .args(["destroy", "-r", dataset])
        .status()
        .context("zfs destroy")?;
    if !st.success() {
        bail!("zfs destroy failed: {dataset}");
    }
    Ok(())
}

/// Return the mountpoint of a ZFS dataset.
fn mountpoint_of(dataset: &str) -> Result<PathBuf> {
    let out = Command::new("zfs")
        .args(["get", "-H", "-o", "value", "mountpoint", dataset])
        .output()
        .context("zfs get mountpoint")?;
    if !out.status.success() {
        bail!("zfs get mountpoint failed for {dataset}");
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() || s == "-" || s == "none" || s == "legacy" {
        bail!("no accessible mountpoint for {dataset}");
    }
    Ok(PathBuf::from(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_diff_empty() {
        assert!(parse_zfs_diff_output("").is_empty());
    }

    #[test]
    fn parse_diff_extracts_paths() {
        let out = "M\t/data/project/src/lib.rs\nM\t/data/project/Cargo.toml\n";
        let paths = parse_zfs_diff_output(out);
        assert_eq!(paths.len(), 2);
        assert!(paths.iter().any(|p| p.ends_with("src/lib.rs")));
    }

    #[test]
    fn parse_diff_ignores_blank_lines() {
        let out = "\nM\t/data/file.rs\n\n";
        let paths = parse_zfs_diff_output(out);
        assert_eq!(paths.len(), 1);
    }

    #[test]
    fn parse_diff_reports_only_the_new_path_of_a_rename() {
        let out = "R\t/data/old.rs\t/data/new.rs\n";
        assert_eq!(
            parse_zfs_diff_output(out),
            vec![PathBuf::from("/data/new.rs")]
        );
    }

    #[test]
    fn validate_zfs_name_allows_and_rejects() {
        assert!(validate_zfs_name("track-a").is_ok());
        assert!(validate_zfs_name("mur-parallel-base-1.2:3").is_ok());
        assert!(validate_zfs_name("").is_err(), "empty rejected");
        assert!(validate_zfs_name("-flag").is_err(), "leading dash rejected");
        assert!(validate_zfs_name("a b").is_err(), "space rejected");
        assert!(validate_zfs_name("a;rm -rf").is_err(), "metachars rejected");
        assert!(validate_zfs_name("a/b").is_err(), "slash rejected");
        assert!(
            validate_zfs_name(&"x".repeat(65)).is_err(),
            "over-long rejected"
        );
    }
}
