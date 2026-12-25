//! Release builds must not open a terminal session while `mur pty send` runs
//! without approval. Compiled only with `--release`.

use std::process::{Command, Stdio};
use tempfile::TempDir;

#[test]
fn a_release_build_opens_no_session() {
    let tmp = TempDir::new().unwrap();
    let hold = ["hold", "s", "--rows", "24", "--cols", "80", "--", "true"];
    for args in [&["start", "s", "--", "true"][..], &hold[..]] {
        let out = Command::new(env!("CARGO_BIN_EXE_mur"))
            .arg("pty")
            .args(args)
            .env("TMPDIR", tmp.path())
            .env("MUR_HOME", tmp.path().join("mur"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}: {out:?}");
        assert!(err.contains("not available in this release"), "{err}");
        assert!(!tmp.path().join(mur_pty::SESSION_DIR).exists(), "{args:?}");
    }
}
