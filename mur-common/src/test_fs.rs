//! File fixtures for tests.
//!
//! Test-only in purpose, compiled always, like [`crate::test_env`]: other
//! crates' tests need it and a `#[cfg(test)]` item here is invisible to them.

use std::path::Path;

/// Write `body` to `p` and mark it executable. The install-dir resolver
/// ([`crate::exec::install_dir_sibling`]) skips a file with no execute bit, so
/// a fake `mur` written with a bare `fs::write` (mode 0644) is passed over and
/// the lookup falls through to `PATH`.
pub fn write_exe(p: impl AsRef<Path>, body: &[u8]) {
    std::fs::write(p.as_ref(), body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p.as_ref(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}
