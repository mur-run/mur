//! Bundle hint for the agent (spec 2026-12-11 §6).

use mur_common::skill::types::SKILL_BUNDLE_SUBDIRS;
use std::path::Path;

/// Names shown per bundle subdirectory before `…and K more` (plan A3).
pub const MAX_BUNDLE_HINT_FILES: usize = 10;

/// Positive whitelist (spec §6): only non-hidden regular files under
/// `scripts/`, `references/`, `assets/` count. Returns `None` when there are none.
pub fn bundle_hint(dir: &Path) -> Option<String> {
    let mut lines = Vec::new();
    for sub in SKILL_BUNDLE_SUBDIRS {
        let root = dir.join(sub);
        if !std::fs::symlink_metadata(&root)
            .map(|m| m.is_dir())
            .unwrap_or(false)
        {
            continue;
        }
        let mut names = Vec::new();
        collect(&root, "", &mut names);
        if names.is_empty() {
            continue;
        }
        names.sort();
        let shown = &names[..names.len().min(MAX_BUNDLE_HINT_FILES)];
        let mut line = format!("  {sub}/: {}", shown.join(", "));
        if names.len() > MAX_BUNDLE_HINT_FILES {
            line.push_str(&format!(
                ", …and {} more",
                names.len() - MAX_BUNDLE_HINT_FILES
            ));
        }
        if cfg!(unix) && *sub == "scripts" && shown.iter().any(|n| n.ends_with(".sh")) {
            line.push_str(&format!(
                "   (run .sh files with: bash {}/scripts/<file>)",
                dir.display()
            ));
        }
        lines.push(line);
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "\n\nBundled files for this skill are on disk at: {}\n{}",
        dir.display(),
        lines.join("\n")
    ))
}

/// Recursive, never follows symlinks, skips hidden entries (files and
/// directories, plan A3). Names are `/`-joined relpaths.
fn collect(dir: &Path, prefix: &str, out: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue }; // does not follow symlinks
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if ft.is_file() {
            out.push(rel);
        } else if ft.is_dir() {
            collect(&entry.path(), &rel, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(dir: &Path, rel: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x").unwrap();
    }

    fn installed_skill_noise(dir: &Path) {
        for f in [
            "SKILL.md",
            "skill.yaml",
            "stats.json",
            ".mur-bundle-manifest",
            ".mur-legacy-migrated",
            ".mur-bundle.lock",
        ] {
            put(dir, f);
        }
    }

    #[test]
    fn top_level_files_never_count() {
        let t = tempfile::tempdir().unwrap();
        installed_skill_noise(t.path());
        assert_eq!(
            bundle_hint(t.path()),
            None,
            "the mur-brainstorm bug: SKILL.md + stats.* is not a bundle"
        );
    }

    #[test]
    fn empty_or_hidden_only_subdirs_do_not_count() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("scripts")).unwrap();
        put(t.path(), "references/.DS_Store");
        put(t.path(), "assets/.x.md.mur-tmp-1-0");
        assert_eq!(bundle_hint(t.path()), None);
    }

    #[test]
    fn references_only_has_no_scripts_or_run_text() {
        let t = tempfile::tempdir().unwrap();
        put(t.path(), "references/auth.md");
        let h = bundle_hint(t.path()).unwrap();
        assert!(h.contains("  references/: auth.md"));
        assert!(!h.contains("scripts") && !h.contains("run "));
    }

    #[cfg(unix)]
    #[test]
    fn scripts_and_references_golden_text() {
        let t = tempfile::tempdir().unwrap();
        installed_skill_noise(t.path());
        put(t.path(), "scripts/new-spec.sh");
        for f in ["testing.md", "auth.md", "automation.md"] {
            put(t.path(), &format!("references/{f}"));
        }
        let d = t.path().display();
        let want = format!(
            "\n\nBundled files for this skill are on disk at: {d}\n  \
             scripts/: new-spec.sh   (run .sh files with: bash {d}/scripts/<file>)\n  \
             references/: auth.md, automation.md, testing.md"
        );
        assert_eq!(bundle_hint(t.path()).unwrap(), want);
    }

    #[test]
    fn python_only_scripts_are_listed_without_an_interpreter() {
        let t = tempfile::tempdir().unwrap();
        put(t.path(), "scripts/run.py");
        let h = bundle_hint(t.path()).unwrap();
        assert!(h.contains("  scripts/: run.py"));
        assert!(!h.contains("bash"));
    }

    #[test]
    fn nested_names_are_relative_and_sorted() {
        let t = tempfile::tempdir().unwrap();
        put(t.path(), "scripts/z.py");
        put(t.path(), "scripts/lib/util.py");
        assert!(
            bundle_hint(t.path())
                .unwrap()
                .contains("  scripts/: lib/util.py, z.py")
        );
    }

    #[test]
    fn truncates_after_max_with_exact_remainder() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..MAX_BUNDLE_HINT_FILES + 3 {
            put(t.path(), &format!("assets/f{i:02}.txt"));
        }
        let h = bundle_hint(t.path()).unwrap();
        let shown: Vec<String> = (0..MAX_BUNDLE_HINT_FILES)
            .map(|i| format!("f{i:02}.txt"))
            .collect();
        assert!(h.contains(&format!("  assets/: {}, …and 3 more", shown.join(", "))));
        assert!(!h.contains(&format!("f{:02}.txt", MAX_BUNDLE_HINT_FILES)));
    }

    #[test]
    fn sh_clause_absent_when_the_only_sh_is_hidden_behind_truncation() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..MAX_BUNDLE_HINT_FILES {
            put(t.path(), &format!("scripts/a{i:02}.py"));
        }
        put(t.path(), "scripts/zz.sh");
        let h = bundle_hint(t.path()).unwrap();
        assert!(h.contains("…and 1 more"));
        assert!(!h.contains("run .sh files with"));
    }

    #[cfg(unix)]
    #[test]
    fn sh_clause_present_when_a_displayed_name_ends_in_sh() {
        let t = tempfile::tempdir().unwrap();
        put(t.path(), "scripts/a.sh");
        put(t.path(), "scripts/b.py");
        assert!(
            bundle_hint(t.path())
                .unwrap()
                .contains("(run .sh files with: bash ")
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn sh_clause_omitted_on_non_unix() {
        let t = tempfile::tempdir().unwrap();
        put(t.path(), "scripts/a.sh");
        let h = bundle_hint(t.path()).unwrap();
        assert!(h.contains("scripts/: a.sh") && !h.contains("bash"));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_neither_followed_nor_counted() {
        let t = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        put(outside.path(), "inner.md");
        std::fs::create_dir_all(t.path().join("references")).unwrap();
        std::os::unix::fs::symlink(outside.path(), t.path().join("references/linkdir")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("inner.md"),
            t.path().join("references/link.md"),
        )
        .unwrap();
        assert_eq!(bundle_hint(t.path()), None);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_bundle_root_is_ignored() {
        let t = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        put(outside.path(), "a.sh");
        std::os::unix::fs::symlink(outside.path(), t.path().join("scripts")).unwrap();
        assert_eq!(bundle_hint(t.path()), None);
    }

    #[test]
    fn unreadable_or_missing_dir_is_none() {
        assert_eq!(bundle_hint(Path::new("/nonexistent/mur/skill")), None);
    }
}
