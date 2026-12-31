//! Bare `murmur` with no agent to open, through the real binary.
// Unix: `arg0` is how a test starts `mur` under the name `murmur`.
#![cfg(unix)]

use std::os::unix::process::CommandExt;
use std::process::{Command, Output};
use tempfile::TempDir;

/// A machine with nothing of MUR's on it yet.
struct Machine {
    mur_home: TempDir,
    bin_dir: TempDir,
}

impl Machine {
    fn new() -> Self {
        Self {
            mur_home: TempDir::new().unwrap(),
            bin_dir: TempDir::new().unwrap(),
        }
    }

    fn run(&self, program: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_mur"))
            .arg0(program)
            .env("MUR_HOME", self.mur_home.path())
            .env("MUR_AGENT_BIN_DIR", self.bin_dir.path())
            .env("MUR_AGENT_RUNTIME_BIN", "/nonexistent/runtime-stub")
            .args(args)
            .output()
            .expect("run mur")
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// It printed an empty table and "no concierge agent installed", which names
/// nothing a new user can do. The commands it gives now must work as written.
#[test]
fn without_agents_it_gives_the_commands_that_create_one() {
    let m = Machine::new();
    let out = m.run("murmur", &[]);
    let help = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{help}");
    assert_eq!(text(&out.stdout), "", "no empty table");

    let create = help
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("mur agent create "))
        .unwrap_or_else(|| panic!("no command to create an agent in:\n{help}"));
    let args: Vec<&str> = create.split_whitespace().skip(1).collect();
    let name = args[2];
    assert!(help.contains(&format!("murmur {name}\n")), "{help}");

    let out = m.run("mur", &args);
    assert!(out.status.success(), "{create}: {}", text(&out.stderr));

    let out = m.run("murmur", &[]);
    assert!(text(&out.stdout).contains(name), "the agent is listed now");
    assert!(!text(&out.stderr).contains("mur agent create"));
}

/// An agent MUR cannot read is still there: its warning must stay, and nobody
/// should be told to start over.
#[test]
fn an_unreadable_agent_is_not_taken_for_none() {
    let m = Machine::new();
    let dir = m.mur_home.path().join("agents/broken");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("profile.yaml"), "not: [a profile").unwrap();
    let err = text(&m.run("murmur", &[]).stderr);
    assert!(err.contains("broken"), "{err}");
    assert!(!err.contains("mur agent create"), "{err}");
}
