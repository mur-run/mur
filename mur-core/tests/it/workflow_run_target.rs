//! `mur workflow run` runs the workflow that was named or confirmed, not
//! another one whose text happens to contain that name.
//!
//! Unix only: the steps run through `sh`, and Windows ignores the `HOME`
//! override that keeps this off the real one.
#![cfg(unix)]

/// Runs `mur workflow run <args>` in a home with `files` (file name, `name:`,
/// description). Returns the files that ran.
fn ran(files: &[(&str, &str, &str)], args: &[&str]) -> Vec<String> {
    let home = tempfile::tempdir().unwrap();
    let mur = home.path().join(".mur");
    std::fs::create_dir_all(mur.join("workflows")).unwrap();
    for (file, name, description) in files {
        let yaml = format!(
            "name: {name}\ndescription: {description}\ncontent: c\nsteps:\n\
             - order: 1\n  description: s\n  command: touch ran-{file}\n"
        );
        std::fs::write(mur.join("workflows").join(format!("{file}.yaml")), yaml).unwrap();
    }
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_mur"))
        .args(["workflow", "run"])
        .args(args)
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("MUR_HOME", &mur)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    eprintln!("{}", String::from_utf8_lossy(&out.stderr));
    let mut ran: Vec<String> = files
        .iter()
        .filter(|(file, ..)| home.path().join(format!("ran-{file}")).exists())
        .map(|(file, ..)| file.to_string())
        .collect();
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
    assert_eq!(ran(MENTIONED, &["zebra", "--yes"]), ["z"]);
    assert!(ran(MENTIONED, &["zebra"]).is_empty());
}

#[test]
fn an_exact_name_is_never_searched_for() {
    // The name is inside `z.yaml`; `a.yaml` only mentions it.
    assert_eq!(ran(MENTIONED, &["deploy-prod", "--yes"]), ["z"]);
    // `deploy.yaml` does not load, which is no reason to run `a.yaml`.
    let broken = [
        ("a", "other", "after deploy"),
        ("deploy", "deploy", "x: y: z"),
    ];
    assert!(ran(&broken, &["deploy", "--yes"]).is_empty());
}

#[test]
fn a_file_runs_itself_even_when_its_name_is_another_file() {
    let files = [("bar", "bar", "y"), ("foo", "bar", "x")];
    assert_eq!(ran(&files, &["foo"]), ["foo"]);
}

#[test]
fn a_pipeline_runs_exact_names_only() {
    let files = [("b", "wipe", "about cleanup"), ("ok", "ok", "fine")];
    assert_eq!(ran(&files, &["ok && cleanup"]), ["ok"]);
    assert_eq!(ran(&files, &["ok && wipe"]), ["b", "ok"]);
}
