//! `mur workflow run` runs the workflow that was named or confirmed, not
//! another one whose text happens to contain that name.
//!
//! Unix only: the steps run through `sh`, and Windows ignores the `HOME`
//! override that keeps this off the real one.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

/// A throwaway home. Each step it holds leaves a `ran-<name>` file behind.
struct Home(tempfile::TempDir);

struct Run {
    ran: Vec<String>,
    code: i32,
    stderr: String,
}

impl Home {
    /// `files`: file name, `name:`, description.
    fn new(files: &[(&str, &str, &str)]) -> Self {
        let home = Self(tempfile::tempdir().unwrap());
        std::fs::create_dir_all(home.mur().join("workflows")).unwrap();
        for (file, name, description) in files {
            home.write(
                &format!("workflows/{file}.yaml"),
                &format!(
                    "name: {name}\ndescription: {description}\ncontent: c\nsteps:\n\
                     - order: 1\n  description: s\n  command: touch ran-{file}\n"
                ),
            );
        }
        home
    }

    fn mur(&self) -> PathBuf {
        self.0.path().join(".mur")
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.mur().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn mur_cmd(&self, args: &[&str]) -> Run {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_mur"))
            .args(args)
            .current_dir(self.0.path())
            .env("HOME", self.0.path())
            .env("MUR_HOME", self.mur())
            .env("NO_PROXY", "127.0.0.1")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        eprintln!("$ mur {args:?}\n{stderr}");
        Run {
            ran: take_ran(self.0.path()),
            code: out.status.code().unwrap(),
            stderr,
        }
    }

    fn run(&self, args: &[&str]) -> Run {
        self.mur_cmd(&[&["workflow", "run"], args].concat())
    }
}

/// Which `ran-*` files there are. Removes them, so each run starts clean.
fn take_ran(home: &Path) -> Vec<String> {
    let mut ran = Vec::new();
    for entry in std::fs::read_dir(home).unwrap() {
        let entry = entry.unwrap();
        if let Some(name) = entry.file_name().to_str().unwrap().strip_prefix("ran-") {
            ran.push(name.to_string());
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
    ran.sort();
    ran
}

/// `z.yaml` is what matches; `a.yaml` only mentions its name, and comes first.
const MENTIONED: &[(&str, &str, &str)] = &[
    ("a", "other", "cleans up after deploy-prod"),
    ("z", "deploy-prod", "zebra release"),
];

#[test]
fn a_confirmed_match_is_the_workflow_that_runs() {
    let home = Home::new(MENTIONED);
    let refused = home.run(&["zebra"]);
    assert!(refused.ran.is_empty());
    // The name alone does not say which file would run.
    assert!(refused.stderr.contains("\"deploy-prod\" (z.yaml)"));

    let confirmed = home.run(&["zebra", "--yes"]);
    assert_eq!(confirmed.ran, ["z"]);
    assert_eq!(confirmed.code, 0);
    assert!(confirmed.stderr.contains("\"deploy-prod\" (z.yaml)"));
}

#[test]
fn an_exact_name_is_never_searched_for() {
    // The name is inside `z.yaml`; `a.yaml` only mentions it.
    let home = Home::new(MENTIONED);
    assert_eq!(home.run(&["deploy-prod"]).ran, ["z"]);

    // `deploy.yaml` does not load, which is no reason to run `a.yaml`.
    let home = Home::new(&[("a", "other", "after deploy")]);
    home.write("workflows/deploy.yaml", "x: y: z");
    let broken = home.run(&["deploy", "--yes"]);
    assert!(broken.ran.is_empty());
    assert_ne!(broken.code, 0);
    assert!(broken.stderr.contains("Failed to parse workflow YAML"));

    // Nor is a link that leads nowhere.
    std::os::unix::fs::symlink("nowhere", home.mur().join("workflows/gone.yaml")).unwrap();
    home.write(
        "workflows/b.yaml",
        "name: gone\ndescription: d\ncontent: c\nsteps:\n\
         - order: 1\n  description: s\n  command: touch ran-b\n",
    );
    let gone = home.run(&["gone", "--yes"]);
    assert!(gone.ran.is_empty());
    assert_ne!(gone.code, 0);
    assert!(gone.stderr.contains("gone.yaml"));
}

#[test]
fn a_file_runs_itself_even_when_its_name_is_another_file() {
    let home = Home::new(&[("bar", "bar", "y"), ("foo", "bar", "x")]);
    let run = home.run(&["foo"]);
    assert_eq!(run.ran, ["foo"]);
    assert_eq!(run.code, 0);
}

#[test]
fn a_name_that_two_files_share_is_an_error() {
    let home = Home::new(&[("one", "same", "x"), ("two", "same", "y")]);
    for (query, ran) in [("same", vec![]), ("one && same", vec!["one"])] {
        let run = home.run(&[query]);
        assert_eq!(run.ran, ran, "{query}");
        assert_ne!(run.code, 0);
        assert!(run.stderr.contains("use a file name instead: one, two"));
    }
}

#[test]
fn a_pipeline_runs_exact_names_only() {
    let home = Home::new(&[("b", "wipe", "about cleanup"), ("ok", "ok", "fine")]);
    let missing = home.run(&["ok && cleanup"]);
    assert_eq!(missing.ran, ["ok"]);
    assert!(missing.stderr.contains("workflow not found: cleanup"));
    assert!(missing.stderr.contains("finished with exit code 1"));
    assert_eq!(home.run(&["ok && wipe"]).ran, ["b", "ok"]);
}

#[test]
fn a_workflow_skill_comes_after_a_file_name_and_before_a_name_inside() {
    let skill = "name: nightly\nversion: 1.0.0\npublisher: human:test\n\
                 description: d\ncategory: workflow\nprovenance: human\n\
                 content:\n  abstract: t\n  procedure:\n    steps:\n\
                 \x20   - description: s\n      id: s1\n      command: touch ran-skill\n";
    let home = Home::new(&[("foo", "nightly", "x")]);
    home.write("skills/nightly/skill.yaml", skill);
    assert_eq!(home.run(&["nightly", "--yes"]).ran, ["skill"]);

    // A skill that does not load is not a missing one: `foo.yaml` must not run.
    home.write("skills/nightly/skill.yaml", "name: [");
    let broken = home.run(&["nightly", "--yes"]);
    assert!(broken.ran.is_empty());
    assert_ne!(broken.code, 0);
    assert!(broken.stderr.contains("Failed to parse skill"));

    let home = Home::new(&[("nightly", "nightly", "x")]);
    home.write("skills/nightly/skill.yaml", skill);
    assert_eq!(home.run(&["nightly", "--yes"]).ran, ["nightly"]);
}

/// An Ollama that finds every text alike. Returns its URL.
fn embedding_server() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            let (mut line, mut length) = (String::new(), 0);
            while stream.read_line(&mut line).unwrap() > 2 {
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let texts = body["input"].as_array().map_or(1, Vec::len);
            let reply = serde_json::json!({ "embeddings": vec![[1.0, 0.0, 0.0, 0.0]; texts] });
            let reply = reply.to_string();
            write!(
                stream.get_mut(),
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
    });
    url
}

#[test]
fn a_semantic_match_runs_what_it_shows_and_says_when_it_is_gone() {
    let home = Home::new(&[("z", "deploy-prod", "zebra release")]);
    home.write(
        "config.yaml",
        &format!(
            "embedding:\n  provider: ollama\n  model: fake\n  dimensions: 4\n  ollama_endpoint: {}\n",
            embedding_server()
        ),
    );
    assert_eq!(home.mur_cmd(&["reindex"]).code, 0);

    // No text here contains the query, so only the index can match it.
    let refused = home.run(&["ship it"]);
    assert!(refused.ran.is_empty());
    assert!(refused.stderr.contains("via semantic search"));
    assert!(refused.stderr.contains("\"deploy-prod\" (z.yaml)"));
    assert_eq!(home.run(&["ship it", "--yes"]).ran, ["z"]);

    // A file that is only called `deploy-prod` is not what the index matched.
    home.write(
        "workflows/deploy-prod.yaml",
        "name: other\ndescription: ship it\ncontent: c\nsteps:\n\
         - order: 1\n  description: s\n  command: touch ran-a\n",
    );
    assert_eq!(home.run(&["ship it", "--yes"]).ran, ["z"]);

    // Nor once `z.yaml` is gone: it can match by its own text, and says so.
    std::fs::remove_file(home.mur().join("workflows/z.yaml")).unwrap();
    let stale = home.run(&["ship it", "--yes"]);
    assert!(stale.stderr.contains("index is out of date"));
    assert!(
        stale
            .stderr
            .contains("via keyword match): \"other\" (deploy-prod.yaml)")
    );
    assert_eq!(stale.ran, ["a"]);
}
