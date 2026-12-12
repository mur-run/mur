use super::*;
use mur_common::agent::{AgentProfile, SpawnMode};
use std::ffi::OsString;

fn fake_mur(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let f = dir.join(CLI);
    std::fs::write(&f, b"").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    f
}

fn any_spawn() -> AgentProfile {
    let mut p = AgentProfile::default_for_tests();
    p.entitlements.processes.spawn.mode = SpawnMode::Any;
    p
}

fn joined(dirs: &[&OsStr]) -> OsString {
    std::env::join_paths(dirs).unwrap()
}

/// The bash route resolves `mur` the way the shell will: by name on the
/// PATH bash is given. Nothing there means no route, even when the spawn
/// policy would exec anything.
#[test]
fn bash_has_no_route_when_mur_is_not_on_its_path() {
    let empty = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    assert!(MurCliRoute::new(&any_spawn(), home.path(), empty.path().as_os_str()).is_none());
}

/// A `mur` that exists somewhere (`MUR_BIN`, beside the runtime) but not
/// on bash's PATH is not reachable by `mur retrieve`; one on it is.
#[test]
fn bash_finds_mur_only_on_its_own_path() {
    let p = any_spawn();
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let _env = mur_common::test_env::EnvGuard::set([(
        "MUR_BIN",
        fake_mur(elsewhere.path()).into_os_string(),
    )]);
    let on_path = tempfile::tempdir().unwrap();
    assert!(MurCliRoute::new(&p, home.path(), on_path.path().as_os_str()).is_none());
    fake_mur(on_path.path());
    let route = MurCliRoute::new(&p, home.path(), on_path.path().as_os_str()).unwrap();
    assert!(route.runs_from(home.path(), on_path.path().as_os_str()));
}

/// Reviewer finding on #2818: with `PATH=.:/allowed/bin`, bash runs `./mur`
/// from its cwd ahead of `/allowed/bin/mur`. The route must judge the one
/// bash runs — here a `./mur` the sandbox refuses shadows an allowed one.
#[test]
fn a_relative_component_shadows_a_later_absolute_one() {
    let mut p = AgentProfile::default_for_tests();
    p.entitlements.processes.spawn.mode = SpawnMode::Allowlist;
    let home = tempfile::tempdir().unwrap();
    let allowed = tempfile::tempdir().unwrap();
    let allowed_mur = std::fs::canonicalize(fake_mur(allowed.path())).unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let path = joined(&[OsStr::new("."), allowed.path().as_os_str()]);

    let mut route = MurCliRoute::new(&p, home.path(), &path).expect("cwd-dependent stays a maybe");
    route.policy = SandboxPolicy {
        spawn_mode: SpawnMode::Allowlist,
        spawn_allowed_paths: vec![allowed_mur],
        ..SandboxPolicy::default()
    };
    route.backend = Some(ExecBackend::Seatbelt);

    assert!(
        route.runs_from(cwd.path(), &path),
        "no ./mur: the allowed one runs"
    );
    fake_mur(cwd.path());
    assert!(
        !route.runs_from(cwd.path(), &path),
        "./mur shadows the allowed one and the sandbox refuses it"
    );
}

/// An empty component is the cwd too, and a relative one is joined onto it.
#[test]
fn empty_and_relative_components_resolve_against_the_cwd() {
    let p = any_spawn();
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    for path in [
        joined(&[OsStr::new("")]),
        joined(&[OsStr::new("tools/bin")]),
    ] {
        let route = MurCliRoute::new(&p, home.path(), &path).expect("cwd-dependent");
        assert!(
            !route.runs_from(cwd.path(), &path),
            "{path:?}: nothing there yet"
        );
    }
    fake_mur(cwd.path());
    fake_mur(&cwd.path().join("tools/bin"));
    for path in [
        joined(&[OsStr::new("")]),
        joined(&[OsStr::new("tools/bin")]),
    ] {
        let route = MurCliRoute::new(&p, home.path(), &path).unwrap();
        assert!(route.runs_from(cwd.path(), &path), "{path:?}");
    }
}

/// Reviewer finding on #2818: a vault `PATH` reaches bash's child after the
/// base layer, so the route must judge that PATH, not the runtime's. One
/// route, built while the startup PATH holds no `mur`, answers by whichever
/// PATH it is asked with.
#[test]
fn the_route_judges_the_path_it_is_asked_with() {
    let p = any_spawn();
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let with_mur = tempfile::tempdir().unwrap();
    fake_mur(with_mur.path());
    let without = tempfile::tempdir().unwrap();
    let route = MurCliRoute::new(&p, home.path(), OsStr::new(".")).unwrap();
    assert!(route.runs_from(cwd.path(), with_mur.path().as_os_str()));
    assert!(!route.runs_from(cwd.path(), without.path().as_os_str()));
}
