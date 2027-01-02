//! YAML-based workflow store.
//!
//! Workflows are stored as individual YAML files in `~/.mur/workflows/`.
//! Mirrors `YamlStore` but for the `Workflow` type.

use anyhow::{Context, Result, ensure};
use mur_common::workflow::Workflow;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Whether something is at `path`, readable or not. A symlink to nothing and a
/// path we may not look at both count: reading them then gives the error, where
/// "nothing there" would let something else run instead. A path that no file can
/// have, such as one made from a long search query, is nothing.
pub(crate) fn is_present(path: &Path) -> bool {
    match path.symlink_metadata() {
        Ok(_) => true,
        Err(e) => !matches!(
            e.kind(),
            ErrorKind::NotFound
                | ErrorKind::NotADirectory
                | ErrorKind::InvalidFilename
                | ErrorKind::InvalidInput
        ),
    }
}

/// The YAML workflow store.
#[derive(Clone)]
pub struct WorkflowYamlStore {
    /// Root workflows directory (e.g. ~/.mur/workflows/)
    workflows_dir: PathBuf,
}

impl WorkflowYamlStore {
    /// Create a new WorkflowYamlStore pointing at the given directory.
    /// Creates the directory if it doesn't exist.
    pub fn new(workflows_dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&workflows_dir).with_context(|| {
            format!(
                "Failed to create workflows dir: {}",
                workflows_dir.display()
            )
        })?;
        Ok(Self { workflows_dir })
    }

    /// Create a WorkflowYamlStore using the default ~/.mur/workflows/ path.
    pub fn default_store() -> Result<Self> {
        // Honor MUR_HOME via the canonical resolver so workflows live in the
        // same home as agents/patterns (see crate::paths).
        let dir = crate::paths::mur_root(None).join("workflows");
        Self::new(dir)
    }

    /// List all workflow names (without .yaml extension).
    pub fn list_names(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        if !self.workflows_dir.exists() {
            return Ok(names);
        }
        for entry in fs::read_dir(&self.workflows_dir)? {
            let entry = entry?;
            let path = entry.path();
            if (path.extension().and_then(|e| e.to_str()) == Some("yaml")
                || path.extension().and_then(|e| e.to_str()) == Some("yml"))
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                names.push(stem.to_string());
            }
        }
        names.sort();
        // `x.yaml` and `x.yml` are one name, and `get` reads only the first.
        names.dedup();
        Ok(names)
    }

    /// Load all workflows from disk.
    pub fn list_all(&self) -> Result<Vec<Workflow>> {
        Ok(self.list_files()?.into_iter().map(|(_, w)| w).collect())
    }

    /// Like [`Self::list_all`], each with its file name (without `.yaml`),
    /// which need not be the `name:` inside.
    pub fn list_files(&self) -> Result<Vec<(String, Workflow)>> {
        let names = self.list_names()?;
        let mut workflows = Vec::with_capacity(names.len());
        for name in names {
            match self.get(&name) {
                Ok(w) => workflows.push((name, w)),
                Err(e) => {
                    tracing::warn!("Skipping workflow {}: {}", name, e);
                }
            }
        }
        Ok(workflows)
    }

    /// Get a single workflow by name.
    pub fn get(&self, name: &str) -> Result<Workflow> {
        let path = self.workflow_path(name);
        let content = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read workflow: {}", path.display()))?;
        let workflow: Workflow = serde_yaml::from_str(&content)
            .with_context(|| format!("Failed to parse workflow YAML: {}", path.display()))?;
        Ok(workflow)
    }

    /// The workflow called exactly `name`: its file name, or else the `name:`
    /// inside one. Comes with its file name. `None` when there is none. A file
    /// that does not load, or a `name:` that several files share, is an error
    /// rather than a guess.
    pub fn resolve(&self, name: &str) -> Result<Option<(String, Workflow)>> {
        if self.exists(name) {
            return Ok(Some((name.to_string(), self.get(name)?)));
        }
        self.named(name)
    }

    /// The workflow whose `name:` is exactly `name`, whatever its file is
    /// called. For a name that came from inside a file, such as one in the
    /// search index: a file that is merely called that is a different workflow.
    pub fn named(&self, name: &str) -> Result<Option<(String, Workflow)>> {
        let mut named = self.list_files()?;
        named.retain(|(_, w)| w.name == name);
        ensure!(
            named.len() <= 1,
            "{} workflow files are named `{}`; use a file name instead: {}",
            named.len(),
            name.escape_debug(),
            named
                .iter()
                .map(|(file, _)| file.escape_debug().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        Ok(named.pop())
    }

    /// Save a workflow to disk (atomic: write temp -> rename).
    pub fn save(&self, workflow: &Workflow) -> Result<()> {
        let path = self.workflow_path(&workflow.name);
        let yaml = serde_yaml::to_string(workflow)
            .with_context(|| format!("Failed to serialize workflow: {}", workflow.name))?;

        // Atomic write: temp file in same directory, then rename
        let tmp_path = path.with_extension("yaml.tmp");
        fs::write(&tmp_path, &yaml)
            .with_context(|| format!("Failed to write temp file: {}", tmp_path.display()))?;
        fs::rename(&tmp_path, &path)
            .with_context(|| format!("Failed to rename temp to final: {}", path.display()))?;

        Ok(())
    }

    /// Delete a workflow by name. Returns true if it existed.
    #[allow(dead_code)] // Public API
    pub fn delete(&self, name: &str) -> Result<bool> {
        let path = self.workflow_path(name);
        if self.exists(name) {
            fs::remove_file(&path)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Check if a workflow file exists, even one that cannot be read.
    pub fn exists(&self, name: &str) -> bool {
        is_present(&self.workflow_path(name))
    }

    /// Get the file path for a workflow name.
    fn workflow_path(&self, name: &str) -> PathBuf {
        self.workflows_dir.join(format!("{}.yaml", name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::knowledge::Content;
    use mur_common::knowledge::KnowledgeBase;
    use mur_common::workflow::Step;
    use tempfile::TempDir;

    fn make_test_workflow(name: &str) -> Workflow {
        Workflow {
            base: KnowledgeBase {
                name: name.to_string(),
                description: format!("Test workflow: {}", name),
                content: Content::Plain(format!("Steps for {}", name)),
                ..Default::default()
            },
            steps: vec![Step {
                order: 1,
                description: "First step".into(),
                command: Some("echo hello".into()),
                tool: Some("bash".into()),
                ..Default::default()
            }],
            variables: vec![],
            source_sessions: vec![],
            trigger: String::new(),
            tools: vec!["bash".into()],
            published_version: 0,
            permission: Default::default(),
            schedule: None,
            id: None,
            notify: None,
            requires: vec![],
        }
    }

    #[test]
    fn test_save_and_load() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = WorkflowYamlStore::new(tmp.path().to_path_buf())?;

        let workflow = make_test_workflow("test-workflow");
        store.save(&workflow)?;

        let loaded = store.get("test-workflow")?;
        assert_eq!(loaded.name, "test-workflow");
        assert_eq!(loaded.steps.len(), 1);
        assert_eq!(loaded.steps[0].description, "First step");
        assert_eq!(loaded.tools, vec!["bash"]);

        Ok(())
    }

    #[test]
    fn resolve_takes_only_an_exact_name_and_refuses_to_guess() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = WorkflowYamlStore::new(tmp.path().to_path_buf())?;
        let put = |file: &str, name: &str| {
            let yaml = serde_yaml::to_string(&make_test_workflow(name)).unwrap();
            fs::write(tmp.path().join(file), yaml).unwrap();
        };
        put("foo.yaml", "bar");
        put("one.yaml", "inner");

        // The file name wins, and a `name:` inside a file is found.
        let (file, w) = store.resolve("foo")?.unwrap();
        assert_eq!((file.as_str(), w.name.as_str()), ("foo", "bar"));
        let (file, w) = store.resolve("inner")?.unwrap();
        assert_eq!((file.as_str(), w.name.as_str()), ("one", "inner"));
        // By `name:` only, a file that is called that does not count.
        assert!(store.named("foo")?.is_none());
        assert_eq!(store.named("bar")?.unwrap().0, "foo");
        // A name no file can have is not found, rather than an error. Windows
        // refuses a `?`, which a search query may well contain.
        for odd in [
            "long ".repeat(200),
            "a\0b".into(),
            "one.yaml/x".into(),
            "why?".into(),
        ] {
            assert!(store.resolve(&odd)?.is_none(), "{odd:?}");
        }
        // `one.yml` is not a second file: only `.yaml` is read.
        put("one.yml", "inner");
        assert_eq!(store.resolve("inner")?.unwrap().0, "one");
        // Part of a name or a description is not a name.
        assert!(store.resolve("inn")?.is_none());
        assert!(store.resolve("Test workflow")?.is_none());

        put("two.yaml", "inner");
        let err = store.resolve("inner").unwrap_err().to_string();
        assert!(err.contains("2 workflow files"), "{err}");
        assert!(err.contains("one, two"), "{err}");
        // A file that does not load is not passed over for another one.
        fs::write(tmp.path().join("bar.yaml"), "steps: [")?;
        assert!(store.resolve("bar").is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_nothing_is_an_error_not_a_free_name() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = WorkflowYamlStore::new(tmp.path().to_path_buf())?;
        store.save(&make_test_workflow("other"))?;
        std::os::unix::fs::symlink(tmp.path().join("nowhere"), tmp.path().join("gone.yaml"))?;
        assert!(store.resolve("gone").is_err());
        assert!(store.delete("gone")?);
        assert!(store.resolve("gone")?.is_none());
        Ok(())
    }

    #[test]
    fn test_list_names() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = WorkflowYamlStore::new(tmp.path().to_path_buf())?;

        store.save(&make_test_workflow("alpha"))?;
        store.save(&make_test_workflow("beta"))?;
        store.save(&make_test_workflow("gamma"))?;

        let names = store.list_names()?;
        assert_eq!(names, vec!["alpha", "beta", "gamma"]);

        Ok(())
    }

    #[test]
    fn test_list_all() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = WorkflowYamlStore::new(tmp.path().to_path_buf())?;

        store.save(&make_test_workflow("wf-a"))?;
        store.save(&make_test_workflow("wf-b"))?;

        let all = store.list_all()?;
        assert_eq!(all.len(), 2);

        Ok(())
    }

    #[test]
    fn test_delete() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = WorkflowYamlStore::new(tmp.path().to_path_buf())?;

        store.save(&make_test_workflow("to-delete"))?;
        assert!(store.exists("to-delete"));

        let deleted = store.delete("to-delete")?;
        assert!(deleted);
        assert!(!store.exists("to-delete"));

        let deleted_again = store.delete("to-delete")?;
        assert!(!deleted_again);

        Ok(())
    }

    #[test]
    fn test_exists() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = WorkflowYamlStore::new(tmp.path().to_path_buf())?;

        assert!(!store.exists("nonexistent"));
        store.save(&make_test_workflow("exists-test"))?;
        assert!(store.exists("exists-test"));

        Ok(())
    }
}
