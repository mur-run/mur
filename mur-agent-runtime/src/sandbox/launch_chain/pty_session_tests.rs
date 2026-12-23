//! `mur pty` session isolation: the token in `<mur_home>/tmp/<agent>/mur-pty`
//! drives a terminal with that agent's permissions, so only its owner reads it.

use super::*;

fn chain(mur: &Path) -> LaunchChain {
    LaunchChain::for_test(&mur.join("agents").join("alice"), &mur.join("bin"), mur)
}

#[test]
fn the_tool_gate_refuses_a_siblings_sessions_only() {
    let mur = PathBuf::from("/m");
    let c = chain(&mur);
    let tmp = mur.join("tmp");
    for p in [
        "bob/mur-pty",
        "bob/mur-pty/s.token",
        "alice2/mur-pty/s.sock",
    ] {
        let p = tmp.join(p);
        assert!(c.protects_read(&p).is_some(), "read {}", p.display());
        assert!(c.protects_write(&p).is_some(), "write {}", p.display());
    }
    for p in [
        "alice/mur-pty/s.token",
        "bob/notes.txt",
        "bob/mur-pty-notes",
        // The crate's own source in a sibling's scratch checkout.
        "bob/checkout/mur-pty/src/lib.rs",
    ] {
        let p = tmp.join(p);
        assert!(c.protects_read(&p).is_none(), "read {}", p.display());
        assert!(c.protects_write(&p).is_none(), "write {}", p.display());
    }
}

/// Landlock cannot carve the session dir out of a wider grant, so a grant
/// that would take one in is dropped, whether or not the dir exists yet.
#[test]
fn landlock_partitions_drop_grants_reaching_a_siblings_sessions() {
    let real = tempfile::tempdir().unwrap();
    let real = real.path().canonicalize().unwrap();
    let mur = real.join("home");
    let tmp = mur.join("tmp");
    for d in ["alice", "bob/checkout"] {
        std::fs::create_dir_all(tmp.join(d)).unwrap();
    }
    let link = real.join("link");
    std::os::unix::fs::symlink(&mur, &link).unwrap();
    // Reached directly, and with MUR_HOME itself behind a symlink.
    for home in [&mur, &link] {
        let c = chain(home);
        for partition in [
            LaunchChain::partition_read_grants,
            LaunchChain::partition_grants,
        ] {
            let keep = vec![tmp.join("alice"), tmp.join("bob/checkout")];
            let drop = vec![tmp.clone(), tmp.join("bob"), tmp.join("bob/mur-pty")];
            let all: Vec<PathBuf> = keep.iter().chain(&drop).cloned().collect();
            let (kept, dropped) = partition(&c, &all);
            assert_eq!(kept, keep, "home {}", home.display());
            assert_eq!(dropped, drop, "home {}", home.display());
        }
    }
}
