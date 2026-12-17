//! Build-lane routing under a real seal (#2783, spec §7 integration).
//!
//! Own integration binary for the same reason as `sandbox_build_lane.rs`: a
//! macOS sandbox is inherited, so no other test in this binary may seal.
//!
//! The order is the incident's: seal, THEN create a linked worktree. Its own
//! `target/` was never granted, so a build script there must be refused; the
//! lane routing picks (the main checkout's `target/<subdir>/<id>`) must run.
//! A build script is stood in for by a shell script, as in
//! `sandbox_build_lane.rs`: a full `cargo build` would also need the toolchain
//! granted, which is not what this test is about.

#[test]
#[cfg(target_os = "macos")]
fn post_seal_worktree_builds_run_from_the_routed_lane() {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .env(MODE_ENV, "run")
        .env_remove("MUR_AGENT_SKIP_SANDBOX")
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(0), "see the subprocess's stderr");
}

#[cfg(target_os = "macos")]
const MODE_ENV: &str = "MUR_TEST_SEALED_LANE_ROUTING";

#[cfg(target_os = "macos")]
#[ctor::ctor]
fn sealed_lane_routing_subprocess_main() {
    use mur_agent_runtime::sandbox::{self, sealed_exec};
    use mur_track::turn::lane::{BuildLane, LaneRequest, resolve_build_lane};
    use std::path::{Path, PathBuf};

    if std::env::var_os(MODE_ENV).is_none() {
        return;
    }
    let root = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("mur_lane_routing_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let main = root.join("main");
    let home = root.join("agent-home");
    for d in [
        main.join(".git/worktrees"),
        main.join("target"),
        home.clone(),
    ] {
        std::fs::create_dir_all(&d).unwrap();
    }
    std::fs::write(main.join("Cargo.toml"), "[workspace]\n").unwrap();

    let mut profile = mur_common::agent::AgentProfile::default_for_tests();
    let ent = &mut profile.entitlements;
    ent.processes.spawn.mode = mur_common::agent::SpawnMode::Allowlist;
    ent.processes.spawn.allowed_dirs = vec![main.join("target").display().to_string()];
    ent.filesystem.read.push(root.display().to_string());
    ent.filesystem.write.push(root.display().to_string());

    match sandbox::apply(ent, &home, &[], &[], &[]) {
        Ok(s) if s.enforcing => {}
        other => {
            let in_ci =
                std::env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "false" && v != "0");
            if in_ci {
                eprintln!("ERROR: sandbox not enforcing under CI: {other:?}");
                std::process::exit(1);
            }
            eprintln!("SKIP: sandbox not enforcing here (nested sandbox?): {other:?}");
            std::process::exit(0);
        }
    }

    // After the seal: a linked worktree, laid out the way `git worktree add`
    // leaves it (git itself is not on this seal's exec allowlist).
    let wt = root.join("wt");
    let admin = main.join(".git/worktrees/wt");
    std::fs::create_dir_all(&admin).unwrap();
    std::fs::create_dir_all(wt.join("target")).unwrap();
    std::fs::write(admin.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        admin.join("gitdir"),
        format!("{}\n", wt.join(".git").display()),
    )
    .unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    std::fs::write(wt.join("Cargo.toml"), "[workspace]\n").unwrap();

    let decision = resolve_build_lane(
        &LaneRequest {
            checkout: &wt,
            rel: Path::new(""),
            subdir: "turns",
            track_name: None,
        },
        &sealed_exec::sealed_may_exec,
    );
    let BuildLane::Routed { lane, .. } = decision else {
        eprintln!("ERROR: expected a routed lane, got {decision:?}");
        std::process::exit(1);
    };
    let routed = lane.dir();
    if routed != main.join("target/turns/wt") {
        eprintln!("ERROR: lane {routed:?} is not under the main checkout");
        std::process::exit(1);
    }

    let script = |dir: &Path| -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join("build-script-build");
        std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&p, perms).unwrap();
        p
    };
    let ran = |p: &Path| {
        let r = std::process::Command::new(p).status();
        eprintln!("exec {p:?} -> {r:?}");
        r.is_ok_and(|s| s.success())
    };
    let in_lane = ran(&script(&routed.join("debug/build/x")));
    let in_own = ran(&script(&wt.join("target/debug/build/x")));
    let _ = std::fs::remove_dir_all(&root);
    if in_lane && !in_own {
        std::process::exit(0);
    }
    eprintln!("ERROR: routed lane ran={in_lane} (want true), own target ran={in_own} (want false)");
    std::process::exit(1);
}
