//! `mur agent rename` on every OS. The tests in `agent_lifecycle` are Unix-only.

use mur_common::identity::{AgentIdentity, private_key_dir};
use std::process::Command;
use tempfile::TempDir;

/// The key is kept outside the agent's home, under the agent's name.
#[test]
fn rename_keeps_the_signing_key() {
    let mur_home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    // On Windows the runtime is copied, so it has to exist.
    let runtime = mur_home.path().join("runtime-stub");
    std::fs::write(&runtime, "stub").unwrap();
    let agent = |name: &str| mur_home.path().join("agents").join(name);
    let key = |name: &str| AgentIdentity::load(&agent(name)).map(|id| id.pubkey_text());
    let mur_agent = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_mur"))
            .env("MUR_HOME", mur_home.path())
            .env("MUR_AGENT_BIN_DIR", bin_dir.path())
            .env("MUR_AGENT_RUNTIME_BIN", &runtime)
            .arg("agent")
            .args(args)
            .output()
            .expect("spawn mur agent");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.success(), said)
    };
    let rename = |old: &str, new: &str| mur_agent(&["rename", old, new]);
    let program = |name: &str| std::fs::read_to_string(bin_dir.path().join(name));
    for name in ["agent_a", "agent_x"] {
        let (ok, said) = mur_agent(&["create", name, "--no-interactive"]);
        assert!(ok, "{said}");
    }
    let [own, other] = ["agent_a", "agent_x"].map(|name| key(name).unwrap());

    let (ok, said) = rename("agent_a", "agent_b");
    assert!(ok, "{said}");
    assert_eq!(key("agent_b").unwrap(), own);
    assert!(!private_key_dir(&agent("agent_a")).exists());
    assert_eq!(program("mur_agent_agent_b").unwrap(), "stub");
    assert!(program("mur_agent_agent_a").is_err());

    // Older builds left the key behind. Going back to the old name finds it.
    std::fs::rename(
        private_key_dir(&agent("agent_b")),
        private_key_dir(&agent("agent_a")),
    )
    .unwrap();
    assert!(key("agent_b").is_err());
    // Until then the name is taken, or another agent would sign with that key.
    let (ok, said) = rename("agent_x", "agent_a");
    assert!(!ok && said.contains("nothing was renamed"), "{said}");
    assert!(!agent("agent_a").exists());
    assert_eq!(key("agent_x").unwrap(), other);
    let profile = std::fs::read_to_string(agent("agent_x").join("profile.yaml")).unwrap();
    assert!(profile.contains("name: agent_x"), "{profile}");

    let (ok, said) = rename("agent_b", "agent_a");
    assert!(ok, "{said}");
    assert_eq!(key("agent_a").unwrap(), own);

    // A key that is not its own does not move along.
    let file = |name: &str| private_key_dir(&agent(name)).join("identity.key");
    std::fs::copy(file("agent_x"), file("agent_a")).unwrap();
    let (ok, said) = rename("agent_a", "agent_b");
    assert!(!ok && said.contains("nothing was renamed"), "{said}");
    assert!(agent("agent_a").exists() && !file("agent_b").exists());
}
