//! The Chrome tier inside the sandbox a research worker really runs in.
//!
//! A seal lasts for the life of the process, so the test starts itself again
//! and seals that copy.

use super::*;
use mur_agent_runtime::sandbox::{self, LoopbackGrant};
use mur_common::agent::{AgentProfile, NetworkOutboundMode, SpawnMode};
use mur_common::chromium::CHROMIUM_FLAG;

const HOME_ENV: &str = "MUR_TEST_SEALED_WORKER_HOME";
/// Set in CI: a machine that cannot seal must fail, not skip.
const REQUIRE_ENV: &str = "MUR_TEST_REQUIRE_SANDBOX";

#[test]
#[ignore = "needs the Chromium `mur browser setup` installs"]
fn a_sealed_worker_can_open_a_page() {
    if let Some(home) = std::env::var_os(HOME_ENV) {
        return as_the_worker(Path::new(&home));
    }
    let home = tempfile::tempdir().unwrap();
    let agent_home = home.path().join("agents/dr_worker_1");
    let scratch = home.path().join("tmp/dr_worker_1");
    for dir in [&agent_home, &scratch] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let me = std::thread::current().name().unwrap().to_string();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([&me, "--exact", "--ignored", "--nocapture"])
        .env(HOME_ENV, home.path())
        .env("TMPDIR", &scratch)
        .env(mur_common::chromium::SEALED_ENV, "1")
        .output()
        .unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    let log = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "{log}");
    assert!(
        log.contains("1 passed"),
        "the sealed copy ran nothing: {log}"
    );
}

fn as_the_worker(home: &Path) {
    let exe = installed();
    let (proxy, _) = proxy_site(Box::new(|_| {
        let body = "<p id=o></p><script>o.textContent='sum '+(6*7)</script>";
        ("200 OK", body.into())
    }));
    let port = parse_proxy(&proxy).unwrap().server;
    let port = port.rsplit(':').next().unwrap().parse().unwrap();

    // What `mur deep-research setup` leaves in a worker's profile.
    let mut ent = AgentProfile::default_for_tests().entitlements;
    ent.processes.spawn.mode = SpawnMode::Allowlist;
    ent.processes.spawn.allowed = vec![exe.clone()];
    ent.network.outbound.mode = NetworkOutboundMode::ProxyOnly;
    let agent_home = home.join("agents/dr_worker_1");
    let grant = [LoopbackGrant::v4(port)];
    match sandbox::apply(&ent, &agent_home, &[], &grant, &[]) {
        Ok(status) if status.enforcing => {}
        other => {
            assert!(
                std::env::var_os(REQUIRE_ENV).is_none(),
                "no seal: {other:?}"
            );
            eprintln!("skipping: this machine cannot seal: {other:?}");
            return;
        }
    }

    // Linux denies listing the folder of builds, so the path has to be given.
    if cfg!(target_os = "linux") {
        assert_eq!(crate::config::chromium_path(&[]), None);
    }
    let args = [CHROMIUM_FLAG.to_string(), exe.clone()];
    assert_eq!(crate::config::chromium_path(&args), Some(exe.clone()));

    // Built after the seal, so its threads are confined too.
    let page = tokio::runtime::Runtime::new().unwrap().block_on(render(
        &exe,
        "http://site.test/",
        Some(&proxy),
        "--no-sandbox",
        TIMEOUT,
        async |_: &str| true,
    ));
    assert_eq!(page.unwrap().text.trim(), "sum 42");
}
