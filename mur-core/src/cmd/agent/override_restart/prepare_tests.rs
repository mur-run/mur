use super::super::Mode;
use super::super::outcome::Step;
use super::*;
use mur_common::agent::OverrideFlags;
use mur_common::startup_override::IssuedBy;

const NAME: &str = "ovr-prepare-test";

/// The name contains "CLI" on purpose: a random temp name can too, so checks
/// on a message's wording must not look at the paths in it.
fn home() -> tempfile::TempDir {
    let t = tempfile::Builder::new().prefix("CLI").tempdir().unwrap();
    std::fs::create_dir_all(t.path().join("agents").join(NAME)).unwrap();
    t
}

/// `message` with each of `paths` removed, leaving only our own wording.
fn wording(message: &str, paths: &[&Path]) -> String {
    paths.iter().fold(message.to_string(), |m, p| {
        m.replace(&p.display().to_string(), "")
    })
}

fn req(home: &Path, mode: Mode) -> OverrideRequest<'_> {
    OverrideRequest {
        home,
        name: NAME,
        mode,
        flags: OverrideFlags {
            no_hitl: true,
            ..OverrideFlags::default()
        },
        by: IssuedBy::Cli,
    }
}

fn write_live_lock(home: &Path) {
    let lock: LockFile = serde_json::from_value(serde_json::json!({
        "schema": 1, "uuid": "u", "name": NAME, "pid": std::process::id(), "ppid": 1,
        "started_at": "2026-10-28T00:00:00Z", "binary_version": "0.0.0",
        "transports": {"stdio": true, "unix_socket": null, "tcp": null},
        "card_digest": "d", "capabilities": [], "build_sha": "s", "proto_version": 1,
    }))
    .unwrap();
    std::fs::write(
        home.join("agents").join(NAME).join("running.lock"),
        serde_json::to_vec(&lock).unwrap(),
    )
    .unwrap();
}

fn reason(r: Result<Prepared, Step>) -> String {
    match r {
        Err(Step::Refusal { reason }) => reason,
        other => panic!("{other:?}"),
    }
}

#[test]
fn restart_needs_a_running_agent() {
    let h = home();
    let why = reason(prepare(&req(h.path(), Mode::Restart)));
    assert!(
        why.contains("is not running") && why.contains("mur agent start"),
        "{why}"
    );
    assert!(why.contains(NOTHING_CHANGED));
}

#[test]
fn restart_on_a_running_agent_holds_the_lock() {
    let h = home();
    write_live_lock(h.path());
    let p = prepare(&req(h.path(), Mode::Restart)).unwrap();
    assert_eq!(p.old_pid, Some(std::process::id()));
    let why = reason(prepare(&req(h.path(), Mode::Restart)));
    assert!(why.contains("another override is pending"), "{why}");
    drop(p);
    prepare(&req(h.path(), Mode::Restart)).unwrap();
}

#[test]
fn start_refuses_a_running_agent_and_points_at_restart() {
    let h = home();
    write_live_lock(h.path());
    let why = reason(prepare(&req(h.path(), Mode::Start)));
    assert!(
        why.contains("already running") && why.contains("mur agent restart"),
        "{why}"
    );
}

#[test]
fn start_refuses_while_a_boot_holds_the_sentinel() {
    use fs2::FileExt;
    let h = home();
    let s = h.path().join("agents").join(NAME).join("running.sentinel");
    std::fs::write(&s, b"").unwrap();
    let held = std::fs::File::open(&s).unwrap();
    held.try_lock_exclusive().unwrap();
    let why = reason(prepare(&req(h.path(), Mode::Start)));
    assert!(why.contains("already running"), "{why}");
    drop(held);
    let p = prepare(&req(h.path(), Mode::Start)).unwrap();
    assert_eq!(p.old_pid, None);
}

#[test]
fn a_missing_agent_is_refused() {
    let h = tempfile::tempdir().unwrap();
    let why = reason(prepare(&req(h.path(), Mode::Start)));
    assert!(why.contains("not found"), "{why}");
}

#[test]
fn check_home_compares_the_units_baked_home() {
    let h = home();
    let other = tempfile::tempdir().unwrap();
    let plist = |home: &Path| {
        format!(
            "<plist><dict><key>EnvironmentVariables</key><dict><key>MUR_HOME</key>\
             <string>{}</string></dict></dict></plist>",
            home.display()
        )
    };
    let unit = h.path().join("run.mur.agent.x.plist");
    std::fs::write(&unit, plist(h.path())).unwrap();
    check_home(NAME, h.path(), &unit, IssuedBy::Cli).unwrap();
    check_home(NAME, h.path(), &unit, IssuedBy::Hub).unwrap();
    std::fs::write(&unit, plist(other.path())).unwrap();
    let why = |by| match check_home(NAME, h.path(), &unit, by) {
        Err(Step::Refusal { reason }) => reason,
        other => panic!("{other:?}"),
    };
    let cli = why(IssuedBy::Cli);
    assert!(cli.contains("would never reach it"), "{cli}");
    assert!(cli.contains("this CLI"), "{cli}");
    // The same refusal from the Hub names the Hub, and never says "use the CLI".
    let hub = why(IssuedBy::Hub);
    assert!(hub.contains("this Hub"), "{hub}");
    assert!(
        !wording(&hub, &[h.path(), other.path()]).contains("CLI"),
        "{hub}"
    );
}

#[test]
fn check_home_refuses_when_the_services_home_cannot_be_told() {
    let h = home();
    let why = |unit: &Path, by| match check_home(NAME, h.path(), unit, by) {
        Err(Step::Refusal { reason }) => reason,
        other => panic!("{other:?}"),
    };
    // A binary plist: its MUR_HOME cannot be read, so the old "fall back to
    // the default home" guess must not stand in for an answer.
    let binary = h.path().join("run.mur.agent.x.plist");
    std::fs::write(&binary, b"bplist00\x00\x01").unwrap();
    let cli = why(&binary, IssuedBy::Cli);
    assert!(cli.contains("cannot be told"), "{cli}");
    assert!(cli.contains("not in XML form"), "{cli}");
    assert!(cli.contains("this CLI"), "{cli}");
    assert!(cli.contains(NOTHING_CHANGED), "{cli}");
    let hub = why(&binary, IssuedBy::Hub);
    assert!(hub.contains("this Hub"), "{hub}");
    assert!(!wording(&hub, &[h.path()]).contains("CLI"), "{hub}");
    // An unreadable descriptor is refused the same way, naming the file.
    let missing = h.path().join("gone.plist");
    let gone = why(&missing, IssuedBy::Cli);
    assert!(gone.contains("cannot read"), "{gone}");
    assert!(gone.contains("gone.plist"), "{gone}");
}
