//! Build-time scanner for builtin skill bundles (spec 2026-12-11 §3–§4).
//! Compiled twice: by `build.rs` (`#[path]`) and, under `cfg(test)`, by
//! `src/lib.rs`, so each context leaves some items unused.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

/// Copy of `mur_common::skill::types::SKILL_BUNDLE_SUBDIRS` (build scripts
/// cannot use `mur-common`); `subdirs_match_runtime_constant` keeps them equal.
pub const BUNDLE_SUBDIRS: &[&str] = &["scripts", "references", "assets"];
/// Files under this subdirectory are installed executable (spec §4: by location).
pub const EXEC_SUBDIR: &str = "scripts";
/// A directory in the skill root is a skill only if it holds this file.
pub const SKILL_MANIFEST: &str = "skill.yaml";
/// Extra skill roots, relative to the workspace root: (dir, skill name).
pub const EXTRA_SKILL_ROOTS: &[(&str, &str)] = &[("mur-browser", "browser")];
/// Name of the generated file in `$OUT_DIR`.
pub const GENERATED_FILE: &str = "builtin_skill_bundles.rs";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ScannedEntry {
    pub skill: String,
    pub relpath: String,
    pub abs: PathBuf,
    pub is_exec: bool,
}

fn is_hidden(name: &str) -> bool {
    name.starts_with('.')
}

fn utf8_name(p: &Path) -> Result<String, String> {
    p.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .ok_or_else(|| format!("{}: file name is not valid UTF-8", p.display()))
}

/// Recursively collect regular, non-hidden files under `dir`. A symlink
/// anywhere fails (nothing is followed); hidden entries are skipped and hidden
/// directories are not descended (plan assumption A3).
fn walk(dir: &Path, rel: &str, out: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
    let mut children: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("{}: cannot read directory: {e}", dir.display()))?
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{}: cannot read directory entry: {e}", dir.display()))?;
    children.sort();
    for child in children {
        let name = utf8_name(&child)?;
        if is_hidden(&name) {
            continue;
        }
        // The runtime manifest is newline-delimited; a line break in a name
        // would forge extra manifest entries (mirrors `check_relpath_str`).
        if name.contains(['\n', '\r']) {
            return Err(format!(
                "{}: file name contains a line break",
                child.display()
            ));
        }
        let rel_child = format!("{rel}/{name}");
        let md = std::fs::symlink_metadata(&child)
            .map_err(|e| format!("{}: cannot stat: {e}", child.display()))?;
        if md.file_type().is_symlink() {
            return Err(format!(
                "{}: symlinks are not allowed in builtin skill bundles",
                child.display()
            ));
        }
        if md.is_dir() {
            walk(&child, &rel_child, out)?;
        } else if md.is_file() {
            out.push((rel_child, child));
        }
    }
    Ok(())
}

/// Collect the bundle files of one skill root (a skill directory or an extra root).
fn scan_root(root: &Path, skill: &str, out: &mut Vec<ScannedEntry>) -> Result<(), String> {
    for sub in BUNDLE_SUBDIRS {
        let dir = root.join(sub);
        let md = match std::fs::symlink_metadata(&dir) {
            Ok(md) => md,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: cannot stat: {e}", dir.display())),
        };
        if md.file_type().is_symlink() {
            return Err(format!(
                "{}: symlinks are not allowed in builtin skill bundles",
                dir.display()
            ));
        }
        if !md.is_dir() {
            return Err(format!(
                "{}: bundle subdirectory must be a directory",
                dir.display()
            ));
        }
        let mut files = Vec::new();
        walk(&dir, sub, &mut files)?;
        for (relpath, abs) in files {
            out.push(ScannedEntry {
                skill: skill.to_string(),
                relpath,
                abs,
                is_exec: *sub == EXEC_SUBDIR,
            });
        }
    }
    Ok(())
}

/// Scan `skills_dir` (flat `*.yaml` + directory skills) and the extra roots.
/// Returns entries sorted by `(skill, relpath)`. Every error names the path
/// and the rule it broke (spec §3).
pub fn scan(skills_dir: &Path, extra: &[(PathBuf, String)]) -> Result<Vec<ScannedEntry>, String> {
    let mut flat = std::collections::BTreeSet::new();
    let mut dirs = Vec::new();
    let mut children: Vec<PathBuf> = std::fs::read_dir(skills_dir)
        .map_err(|e| format!("{}: cannot read skill root: {e}", skills_dir.display()))?
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{}: cannot read entry: {e}", skills_dir.display()))?;
    children.sort();
    for child in children {
        let name = utf8_name(&child)?;
        if is_hidden(&name) {
            continue;
        }
        let md = std::fs::symlink_metadata(&child)
            .map_err(|e| format!("{}: cannot stat: {e}", child.display()))?;
        if md.file_type().is_symlink() {
            return Err(format!(
                "{}: symlinks are not allowed in the skill root",
                child.display()
            ));
        }
        if md.is_dir() {
            if !child.join(SKILL_MANIFEST).is_file() {
                return Err(format!(
                    "{}: a directory in the skill root must contain {SKILL_MANIFEST}",
                    child.display()
                ));
            }
            dirs.push((child, name));
        } else if let Some(stem) = name.strip_suffix(".yaml") {
            // Flat skill names are the file stem with `_` -> `-` (verified for all 57).
            flat.insert(stem.replace('_', "-"));
        }
    }
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (dir, name) in &dirs {
        if flat.contains(name) {
            return Err(format!(
                "skill `{name}` exists both as a flat .yaml and as directory {}; keep one",
                dir.display()
            ));
        }
        seen.insert(name.clone());
        scan_root(dir, name, &mut out)?;
    }
    for (root, skill) in extra {
        if !seen.insert(skill.clone()) || flat.contains(skill) {
            return Err(format!(
                "skill `{skill}` from extra root {} is also defined in {}",
                root.display(),
                skills_dir.display()
            ));
        }
        scan_root(root, skill, &mut out)?;
    }
    out.sort();
    Ok(out)
}

/// Render the table. Every string goes through `{:?}` (spec §4), never raw.
pub fn generate(entries: &[ScannedEntry]) -> Result<String, String> {
    let mut s = String::from(
        "// @generated by mur-core/build.rs from the builtin skill roots. Do not edit.\n\
         pub(crate) static BUILTIN_SKILL_BUNDLES: &[(&str, &str, &[u8], bool)] = &[\n",
    );
    for e in entries {
        let abs = e
            .abs
            .to_str()
            .ok_or_else(|| format!("{}: source path is not valid UTF-8", e.abs.display()))?;
        s.push_str(&format!(
            "    ({:?}, {:?}, include_bytes!({:?}), {}),\n",
            e.skill, e.relpath, abs, e.is_exec
        ));
    }
    s.push_str("];\n");
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, Vec<(PathBuf, String)>) {
        let t = tempfile::tempdir().unwrap();
        let skills = t.path().join("skills");
        write(&skills.join("mur_context.yaml"), "name: mur-context\n");
        write(
            &skills.join("mur-brainstorm/skill.yaml"),
            "name: mur-brainstorm\n",
        );
        write(
            &skills.join("mur-brainstorm/scripts/new-spec.sh"),
            "#!/bin/sh\n",
        );
        write(&skills.join("mur-brainstorm/references/a.md"), "a");
        write(&skills.join("mur-brainstorm/scripts/.hidden"), "x");
        write(&skills.join("mur-brainstorm/notes.txt"), "not a bundle dir");
        let browser = t.path().join("mur-browser");
        write(&browser.join("references/auth.md"), "auth");
        write(&browser.join("SKILL.md"), "md");
        let extra = vec![(browser, "browser".to_string())];
        (t, skills, extra)
    }

    #[test]
    fn subdirs_match_runtime_constant() {
        assert_eq!(
            BUNDLE_SUBDIRS,
            mur_common::skill::types::SKILL_BUNDLE_SUBDIRS
        );
    }

    #[test]
    fn scan_collects_sorted_entries_with_exec_by_location() {
        let (_t, skills, extra) = fixture();
        let got: Vec<(String, String, bool)> = scan(&skills, &extra)
            .unwrap()
            .into_iter()
            .map(|e| (e.skill, e.relpath, e.is_exec))
            .collect();
        assert_eq!(
            got,
            vec![
                ("browser".into(), "references/auth.md".into(), false),
                ("mur-brainstorm".into(), "references/a.md".into(), false),
                ("mur-brainstorm".into(), "scripts/new-spec.sh".into(), true),
            ]
        );
    }

    #[test]
    fn flat_and_directory_with_same_name_fails_naming_skill() {
        let (_t, skills, extra) = fixture();
        write(
            &skills.join("mur_brainstorm.yaml"),
            "name: mur-brainstorm\n",
        );
        let err = scan(&skills, &extra).unwrap_err();
        assert!(err.contains("mur-brainstorm"), "{err}");
    }

    #[test]
    fn directory_without_skill_yaml_fails_naming_path() {
        let (_t, skills, extra) = fixture();
        fs::create_dir_all(skills.join("orphan/scripts")).unwrap();
        let err = scan(&skills, &extra).unwrap_err();
        assert!(
            err.contains("orphan") && err.contains(SKILL_MANIFEST),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_under_bundle_dir_fails_naming_path() {
        let (t, skills, extra) = fixture();
        write(&t.path().join("outside.md"), "o");
        std::os::unix::fs::symlink(
            t.path().join("outside.md"),
            skills.join("mur-brainstorm/references/link.md"),
        )
        .unwrap();
        let err = scan(&skills, &extra).unwrap_err();
        assert!(err.contains("link.md") && err.contains("symlink"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn line_break_in_file_name_fails_naming_path() {
        for bad in ["foo\nscripts-user", "foo\rscripts-user"] {
            let (_t, skills, extra) = fixture();
            let rel = format!("mur-brainstorm/scripts/{bad}");
            write(&skills.join(&rel), "x");
            let err = scan(&skills, &extra).unwrap_err();
            assert!(err.contains("line break"), "{err:?}");
            // The message must name the offending path, not just the reason.
            assert!(err.contains(&rel), "path missing from {err:?}");
        }
    }

    #[test]
    fn generated_table_is_byte_identical_across_runs() {
        let (_t, skills, extra) = fixture();
        let a = generate(&scan(&skills, &extra).unwrap()).unwrap();
        let b = generate(&scan(&skills, &extra).unwrap()).unwrap();
        assert_eq!(a, b);
        assert!(a.contains("(\"browser\", \"references/auth.md\","), "{a}");
    }

    /// Compiles the generated table with `rustc` from PATH and checks the
    /// bytes come back. Skipped with a notice when `rustc` is absent (A5).
    #[test]
    fn space_and_non_ascii_path_compiles_and_round_trips() {
        let t = tempfile::tempdir().unwrap();
        // On unix the root also holds a `"`, which raw interpolation cannot survive.
        let root_name = if cfg!(unix) {
            "sk ills é \"q\""
        } else {
            "sk ills é"
        };
        let skills = t.path().join(root_name);
        write(&skills.join("café dir/skill.yaml"), "name: x\n");
        write(
            &skills.join("café dir/references/naïve file.md"),
            "héllo bytes",
        );
        let table = generate(&scan(&skills, &[]).unwrap()).unwrap();
        let src = t.path().join("main.rs");
        fs::write(
            &src,
            format!(
                "{table}\nfn main() {{ let (s, r, b, x) = BUILTIN_SKILL_BUNDLES[0]; \
                 print!(\"{{}}|{{}}|{{}}|{{}}\", s, r, String::from_utf8_lossy(b), x); }}\n"
            ),
        )
        .unwrap();
        let bin = t.path().join("rt");
        let status = match std::process::Command::new("rustc")
            .arg(&src)
            .arg("-o")
            .arg(&bin)
            .status()
        {
            Ok(s) => s,
            Err(_) => {
                eprintln!("NOTICE: rustc not on PATH; round-trip test skipped (assumption A5)");
                return;
            }
        };
        assert!(
            status.success(),
            "generated table did not compile:\n{table}"
        );
        let out = std::process::Command::new(&bin).output().unwrap();
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            "café dir|references/naïve file.md|héllo bytes|false"
        );
    }
}
