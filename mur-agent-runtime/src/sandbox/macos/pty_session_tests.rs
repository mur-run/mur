//! Another agent's scratch dir, and its `mur pty` token above all, must be
//! unreadable. Reads are allowed by default and every agent has the same uid,
//! so file modes do not cover it.

use super::*;
use std::process::Command;

const CHILD_ENV: &str = "MUR_PTY_SESSION_PROBE";
/// Non-zero on purpose: a `--exact` filter that matches nothing exits 0.
const EXIT_OK: i32 = 60;
const EXIT_SEAL_FAILED: i32 = 61;
const EXIT_WRONG_ACCESS: i32 = 62;

fn policy(mur: &Path) -> SandboxPolicy {
    let own = mur.join("tmp/alice");
    SandboxPolicy {
        // `tmp` too: the deny must beat a grant that covers the sibling.
        fs_write: vec![mur.join("tmp"), own.clone(), mur.join("tmp/bob/wt")],
        scratch_dir: Some(own),
        launch_chain: crate::sandbox::launch_chain::LaunchChain::for_test(
            &mur.join("agents/alice"),
            &mur.join("bin"),
            mur,
        ),
        ..SandboxPolicy::default()
    }
}

#[test]
fn the_deny_follows_every_write_grant() {
    let p = build_sbpl_profile(&policy(Path::new("/m")));
    let grant = p.rfind("(allow file-write* (subpath \"/m/tmp").unwrap();
    for op in ["file-read*", "file-write*"] {
        let want = format!(
            "(deny {op} (require-all (subpath \"/m/tmp\") (regex #\"^/m/tmp/[^/]+/mur-pty(/|$)\") \
             (require-not (subpath \"/m/tmp/alice\"))))"
        );
        let at = p
            .find(&want)
            .unwrap_or_else(|| panic!("missing {want}\n{p}"));
        assert!(grant < at, "a write grant lands after the deny");
    }
}

/// `(path under tmp, may the sealed agent read and write it)`.
const CASES: [(&str, bool); 7] = [
    ("bob/mur-pty/s.token", false),
    ("bob/notes.txt", false),
    ("bob/checkout/lib.rs", false),
    // Granted by name: a worktree handed over for review.
    ("bob/wt/lib.rs", true),
    ("bob/wt/mur-pty/lib.rs", true),
    ("alice/notes.txt", true),
    ("alice/mur-pty/s.token", true),
];

fn child(mur: &Path) -> ! {
    if let Err(e) = init_profile(&build_sbpl_profile(&policy(mur))) {
        eprintln!("probe: seal failed: {e}");
        std::process::exit(EXIT_SEAL_FAILED);
    }
    for (rel, allowed) in CASES {
        let p = mur.join("tmp").join(rel);
        let opens = [
            std::fs::File::open(&p),
            std::fs::OpenOptions::new().append(true).open(&p),
        ];
        for open in opens {
            // A refusal must be the seal's, not a missing file.
            let ok = match &open {
                Ok(_) => allowed,
                Err(e) => !allowed && e.kind() == std::io::ErrorKind::PermissionDenied,
            };
            if !ok {
                eprintln!("probe: {rel}: want allowed={allowed}, got {open:?}");
                std::process::exit(EXIT_WRONG_ACCESS);
            }
        }
    }
    // `realpath` stats every parent of the granted worktree, so those must
    // answer, but only the worktree itself may be listed.
    let tmp = mur.join("tmp");
    let resolves = std::fs::canonicalize(tmp.join("bob/wt/lib.rs"));
    let lists = std::fs::read_dir(tmp.join("bob/wt"));
    let sibling = std::fs::read_dir(tmp.join("bob"));
    if resolves.is_err() || lists.is_err() || sibling.is_ok() {
        eprintln!("probe: {resolves:?} {lists:?} {sibling:?}");
        std::process::exit(EXIT_WRONG_ACCESS);
    }
    std::process::exit(EXIT_OK);
}

#[test]
fn a_sealed_agent_cannot_open_a_siblings_token() {
    if let Some(mur) = std::env::var_os(CHILD_ENV) {
        child(Path::new(&mur));
    }
    if current_process_sealed() {
        assert!(
            std::env::var_os("CI").is_none(),
            "test process is already sealed under CI (#1697)"
        );
        eprintln!("skip: already sealed; macOS refuses a nested sandbox_init (#1697)");
        return;
    }
    // `/var/folders` is a symlink target, so the unresolved spelling also
    // proves the rules are emitted for the resolved root. The trailing space
    // and `+` prove the root cannot break the pattern.
    let dir = tempfile::Builder::new().prefix("a +(b").tempdir().unwrap();
    for (rel, _) in CASES {
        let p = dir.path().join("tmp").join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "x").unwrap();
    }
    let full = concat!(
        module_path!(),
        "::a_sealed_agent_cannot_open_a_siblings_token"
    );
    let name = full.split_once("::").map_or(full, |(_, rest)| rest);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, dir.path())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(EXIT_OK),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
