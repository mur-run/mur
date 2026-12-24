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
    for d in [
        "open/denied",
        "closed",
        "mur/agents/a",
        "home/snapshots",
        "V.app",
    ] {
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
        snapshots: &f.root.join("home/snapshots"),
        port: 4242,
    };
    profile(&f.grants, &readable(&f.grants), &launch).unwrap()
}

const PATH_ENV: &str = "MUR_TEST_CONFINED_PATH";
const OP_ENV: &str = "MUR_TEST_CONFINED_OP";

/// Not a check of its own: the program the next test runs in place of VLC.
#[test]
fn confined_player() {
    use std::os::unix::ffi::OsStrExt;
    let Some(path) = std::env::var_os(PATH_ENV).map(PathBuf::from) else {
        return;
    };
    let to = PathBuf::from(std::env::var_os("HOME").unwrap()).join("copy");
    let cstr = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    let got = match std::env::var(OP_ENV).unwrap().as_str() {
        // Opening is what the kernel decides; reading a terminal would block.
        "read" => std::fs::File::open(path).map(drop),
        "write" => std::fs::OpenOptions::new().write(true).open(path).map(drop),
        "create" => std::fs::write(path, "x"),
        "link" => std::fs::hard_link(path, to),
        // SAFETY: both arguments are valid C strings for the call.
        "clone" => match unsafe { libc::clonefile(cstr(&path).as_ptr(), cstr(&to).as_ptr(), 0) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        },
        "rename" => std::fs::rename(path, to),
        op => panic!("unknown op {op}"),
    };
    match got {
        Ok(()) => println!("result: ok"),
        Err(e) => println!("result: {:?}", e.kind()),
    }
}

/// A terminal of our own, as the user's shell would have: its path and the
/// descriptors keeping it open.
fn terminal() -> (PathBuf, [std::os::fd::OwnedFd; 2]) {
    use std::os::fd::FromRawFd;
    let (mut master, mut slave) = (0, 0);
    use std::ptr::null_mut;
    // SAFETY: the two out-pointers are valid and the rest may be null; on
    // success both descriptors are ours, and ttyname's buffer is copied.
    unsafe {
        let rc = libc::openpty(&mut master, &mut slave, null_mut(), null_mut(), null_mut());
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        let name = std::ffi::CStr::from_ptr(libc::ttyname(slave));
        (
            PathBuf::from(name.to_str().unwrap()),
            [
                std::os::fd::OwnedFd::from_raw_fd(master),
                std::os::fd::OwnedFd::from_raw_fd(slave),
            ],
        )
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
    let run = |op: &str, p: &Path| {
        let out = Command::new("/usr/bin/sandbox-exec")
            .args(["-p", &profile])
            .arg(&player)
            .args(["confined_player", "--nocapture", "--test-threads=1"])
            .env(PATH_ENV, p)
            .env(OP_ENV, op)
            .env("HOME", f.root.join("home"))
            .current_dir("/")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        // A player that never ran must not pass for a refusal.
        assert!(
            text.contains("result: "),
            "{op} {p:?}: the player did not run: {out:?}"
        );
        text
    };
    let (tty, _open) = terminal();
    for (op, p) in [
        ("read", f.root.join("open/a")),
        ("read", f.root.join("home/d")),
        ("read", "/dev/urandom".into()),
        ("write", "/dev/null".into()),
        ("create", f.root.join("home/snapshots/new")),
    ] {
        let got = run(op, &p);
        assert!(got.contains("result: ok"), "{op} {p:?}: {got}");
    }
    for (op, p) in [
        ("read", f.root.join("closed/c")),
        ("read", f.root.join("open/link")),
        ("read", f.root.join("open/denied/b")),
        ("read", "/Library/Preferences".into()),
        ("read", tty.clone()),
        ("write", tty),
        // Another name for a private file, inside the folder VLC may use.
        ("link", f.root.join("closed/c")),
        ("clone", f.root.join("closed/c")),
        // The folders the unconfined broker works in must stay where they are.
        ("rename", f.root.join("home/snapshots")),
    ] {
        let got = run(op, &p);
        assert!(
            got.contains("result: PermissionDenied"),
            "{op} {p:?}: {got}"
        );
    }
}

/// The kernel test cannot run inside a sandbox, so CI and agents also check
/// the rules themselves.
#[test]
fn terminals_stay_closed_whatever_the_agent_may_read() {
    let mut f = fixture(NetworkOutboundMode::Off);
    f.grants.filesystem.read.push("/dev".into());
    let rules = profile_of(&f);
    let last_dev_allow = rules
        .rfind("(allow file-read-data (subpath \"/dev\"))")
        .unwrap();
    for deny in ["(regex #\"^/dev/ttys[0-9]+$\")", "(literal \"/dev/tty\")"] {
        let at = rules.find(&format!("(deny file-read* {deny})"));
        assert!(at.is_some_and(|at| at > last_dev_allow), "{deny}\n{rules}");
    }
    for line in rules.lines().filter(|l| l.starts_with("(allow file-write")) {
        assert!(!line.contains("(subpath \"/dev\")"), "{line}");
    }
}

#[test]
fn system_reads_leave_out_machine_wide_data() {
    let rules = profile_of(&fixture(NetworkOutboundMode::Off));
    for p in ["/dev", "/usr", "/Library", "/private/var/db"] {
        assert!(!rules.contains(&format!("(subpath \"{p}\")")), "{p}");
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
