use super::*;
use mur_common::agent::{FilesystemEntitlement, OutboundNetwork};
use std::process::Command;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    grants: Grants,
}

fn fixture(mode: NetworkOutboundMode) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for d in ["open/denied", "closed", "mur/agents/a", "home", "V.app"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    for f in ["open/a", "open/denied/b", "closed/c", "home/d"] {
        std::fs::write(root.join(f), "x").unwrap();
    }
    std::fs::write(root.join("V.app/player"), "").unwrap();
    let path = |p: &str| root.join(p).display().to_string();
    let grants = Grants {
        mur_home: root.join("mur"),
        agent_home: root.join("mur/agents/a"),
        filesystem: FilesystemEntitlement {
            read: vec![path("open")],
            deny: vec![path("open/denied")],
            ..Default::default()
        },
        outbound: OutboundNetwork {
            mode,
            allow_hosts: vec![],
            allow_ports: vec![9000],
            protocols: vec![],
            resolve_dns: Default::default(),
        },
    };
    Fixture {
        _dir: dir,
        root,
        grants,
    }
}

fn profile_of(f: &Fixture) -> String {
    let launch = Launch {
        program: &f.root.join("V.app/player"),
        home: &f.root.join("home"),
        port: 4242,
    };
    profile(&f.grants, &readable(&f.grants), &launch).unwrap()
}

const READ_ENV: &str = "MUR_TEST_CONFINED_READ";

/// Not a check of its own: the program the next test runs in place of VLC.
#[test]
fn confined_reader() {
    if let Some(path) = std::env::var_os(READ_ENV) {
        match std::fs::read(path) {
            Ok(_) => println!("read: ok"),
            Err(e) => println!("read: {:?}", e.kind()),
        }
    }
}

#[test]
fn the_kernel_applies_the_agents_file_grants() {
    if crate::sandbox::macos::current_process_sealed() {
        eprintln!("skipped: a sandboxed process cannot apply another sandbox");
        return;
    }
    let f = fixture(NetworkOutboundMode::Off);
    // The agent can plant a link in a folder it may write.
    std::os::unix::fs::symlink(f.root.join("closed/c"), f.root.join("open/link")).unwrap();
    // This test binary stands in for VLC. A copied system tool cannot: macOS
    // kills it for breaking its launch constraints.
    let player = f.root.join("V.app/player");
    std::fs::copy(std::env::current_exe().unwrap(), &player).unwrap();
    let profile = profile_of(&f);
    let read = |p: &str| {
        let out = Command::new("/usr/bin/sandbox-exec")
            .args(["-p", &profile])
            .arg(&player)
            .args(["confined_reader", "--nocapture", "--test-threads=1"])
            .env(READ_ENV, f.root.join(p))
            .current_dir("/")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        // A player that never ran must not pass for a blocked read.
        assert!(
            text.contains("read: "),
            "{p}: the player did not run: {out:?}"
        );
        text
    };
    for p in ["open/a", "home/d"] {
        let got = read(p);
        assert!(got.contains("read: ok"), "{p}: {got}");
    }
    for p in ["closed/c", "open/link", "open/denied/b"] {
        let got = read(p);
        assert!(got.contains("read: PermissionDenied"), "{p}: {got}");
    }
}

#[test]
fn outbound_rules_follow_the_agents_mode() {
    let rules = |mode| profile_of(&fixture(mode));
    for mode in [NetworkOutboundMode::Off, NetworkOutboundMode::ProxyOnly] {
        assert!(!rules(mode).contains("allow network-outbound"));
    }
    let restricted = rules(NetworkOutboundMode::Restricted);
    assert!(restricted.contains("(remote tcp \"*:443\")"));
    assert!(restricted.contains("(remote tcp \"*:9000\")"));
    assert!(!restricted.contains("*:*"));
    for mode in [
        NetworkOutboundMode::Restricted,
        NetworkOutboundMode::Unrestricted,
    ] {
        // Last match wins, so this must come after every allow.
        assert!(rules(mode).ends_with("(deny network-outbound (remote ip \"localhost:*\"))"));
    }
}

#[test]
fn a_path_that_cannot_be_written_exactly_is_refused() {
    assert!(quote(Path::new("/a\nb")).is_err());
    assert_eq!(quote(Path::new("/a\"b")).unwrap(), "\"/a\\\"b\"");
}
