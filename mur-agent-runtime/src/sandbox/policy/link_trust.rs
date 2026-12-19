//! Whether a literal's hard-link count makes it untrustworthy (#2931 review).
//!
//! The exec-literal write check is by path. A second name for the same inode
//! under `fs_write` is invisible to it, and would let the agent rewrite the
//! file the allowlisted name still passes as — but only if the agent's uid
//! can write that inode's contents, now or after a `chmod` it may make. A
//! multi-name file it cannot write (root-owned, not group/other-writable:
//! the Nix store, busybox, git's libexec, versioned perl/python) is trusted
//! like a single-name one.
//!
//! "Can write" is read from the open descriptor and the process, and every
//! part of it errs towards yes (#2931 qa review):
//! - The owner can always write: `chmod` needs no write bit and Landlock
//!   (ABI ≤ 6) does not restrict it, so a 0555 file the uid owns is one
//!   `chmod u+w` away from rewritable.
//! - The superuser, and a process holding `CAP_CHOWN`, `CAP_DAC_OVERRIDE`
//!   or `CAP_FOWNER`, can write any file.
//! - Otherwise the POSIX group / other write bit decides — unless the file
//!   carries an extended ACL, which may grant more than the mode shows.
//!   Linux reads the ACL xattrs; where they cannot be read (other
//!   platforms, which only run the reach report) the ACL is unknown.
//!
//! Everything unknown refuses (fail closed).

// Only unix reads a descriptor's owner and mode; elsewhere the answer is "unknown".
#![cfg_attr(not(unix), allow(dead_code))]

use std::fs::File;

/// Write bit of the owner / group / other class in `st_mode`.
const MODE_WRITE_OWNER: u32 = 0o200;
const MODE_WRITE_GROUP: u32 = 0o020;
const MODE_WRITE_OTHER: u32 = 0o002;
/// The uid that writes any file regardless of its mode.
const SUPERUSER: u32 = 0;
/// Linux capability bits that let a non-root process write, or re-own and
/// then write, a file it would otherwise not: `CAP_CHOWN` (0),
/// `CAP_DAC_OVERRIDE` (1), `CAP_FOWNER` (3).
#[cfg(target_os = "linux")]
const WRITE_CAPS: u64 = (1 << 0) | (1 << 1) | (1 << 3);
/// The xattrs Linux stores an extended access ACL under (POSIX and NFSv4).
#[cfg(target_os = "linux")]
const ACL_XATTRS: [&std::ffi::CStr; 2] = [c"system.posix_acl_access", c"system.nfs4_acl"];

/// What the test needs from the open file's `fstat`.
#[derive(Debug, Clone, Copy)]
pub(super) struct FileStat {
    pub nlink: u64,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    /// Whether the file carries an extended ACL; `None` where it cannot be
    /// read.
    pub acl: Option<bool>,
}

/// The identity the sandboxed agent runs as: effective uid and gid plus its
/// supplementary groups.
#[derive(Debug, Clone)]
pub(super) struct Identity {
    pub euid: u32,
    pub egid: u32,
    pub groups: Vec<u32>,
    /// Holds a capability that overrides file ownership or mode
    /// ([`WRITE_CAPS`] on Linux).
    pub privileged: bool,
}

/// The verdict on a literal's names.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LinkVerdict {
    /// One name, or several the uid cannot write through.
    Trusted,
    /// `st_nlink == 0`: unlinked after the open, no name left to judge.
    Unlinked,
    /// More than one name and the uid can, or may be able to, write the
    /// contents.
    WritableHardLink,
    /// The identity or the file's ACL needed to answer could not be read.
    Unknown,
}

/// The verdict for `st`. `who` is read only when the link count makes the
/// owner matter.
pub(super) fn link_verdict(st: &FileStat, who: impl FnOnce() -> Option<Identity>) -> LinkVerdict {
    match st.nlink {
        0 => LinkVerdict::Unlinked,
        1 => LinkVerdict::Trusted,
        _ => match who() {
            None => LinkVerdict::Unknown,
            Some(id) => match id.can_write(st) {
                None => LinkVerdict::Unknown,
                Some(true) => LinkVerdict::WritableHardLink,
                Some(false) => LinkVerdict::Trusted,
            },
        },
    }
}

impl Identity {
    /// Whether this identity can write `st`'s contents, now or after a
    /// `chmod` it may make; `None` when an ACL it would need is unknown.
    /// The owner, the superuser and a privileged process always can; else
    /// the one POSIX class that applies — group (primary or supplementary),
    /// else other — decides, unless an extended ACL may grant more.
    pub(super) fn can_write(&self, st: &FileStat) -> Option<bool> {
        if self.euid == SUPERUSER || self.privileged || st.uid == self.euid {
            return Some(true);
        }
        let bit = if st.gid == self.egid || self.groups.contains(&st.gid) {
            MODE_WRITE_GROUP
        } else {
            MODE_WRITE_OTHER
        };
        if st.mode & bit != 0 {
            return Some(true);
        }
        // An ACL can grant this uid write the mode bits do not show.
        st.acl
    }

    /// The running process's identity; `None` where it cannot be read.
    #[cfg(unix)]
    pub(super) fn current() -> Option<Self> {
        // SAFETY: `geteuid` and `getegid` take no arguments, touch no memory
        // and cannot fail.
        let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
        // SAFETY: a zero-length request only returns the group count and
        // never writes through the null pointer.
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        let mut groups = vec![0; usize::try_from(count).ok()?];
        // SAFETY: `groups` holds `count` writable `gid_t`s, the length passed.
        let got = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
        groups.truncate(usize::try_from(got).ok()?);
        Some(Self {
            euid,
            egid,
            groups,
            privileged: privileged()?,
        })
    }

    #[cfg(not(unix))]
    pub(super) fn current() -> Option<Self> {
        None
    }
}

/// Whether the process holds a [`WRITE_CAPS`] capability, from the
/// effective set in `/proc/self/status`; `None` where it cannot be read.
#[cfg(target_os = "linux")]
fn privileged() -> Option<bool> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let hex = status.lines().find_map(|l| l.strip_prefix("CapEff:"))?;
    let eff = u64::from_str_radix(hex.trim(), 16).ok()?;
    Some(eff & WRITE_CAPS != 0)
}

/// Other Unix has no capability set to read; the superuser test covers
/// its override.
#[cfg(all(unix, not(target_os = "linux")))]
fn privileged() -> Option<bool> {
    Some(false)
}

/// The open file's link count, owner, mode and ACL from its descriptor;
/// `None` where the first three cannot be read.
#[cfg(unix)]
pub(super) fn file_stat(f: &File) -> Option<FileStat> {
    use std::os::unix::fs::MetadataExt;
    f.metadata().ok().map(|m| FileStat {
        nlink: m.nlink(),
        uid: m.uid(),
        gid: m.gid(),
        mode: m.mode(),
        acl: extended_acl(f),
    })
}

/// Whether `f` carries an extended access ACL: any of [`ACL_XATTRS`]
/// present. Absent (`ENODATA`) or unsupported by the filesystem
/// (`EOPNOTSUPP`) is no ACL; any other failure is unknown.
#[cfg(target_os = "linux")]
fn extended_acl(f: &File) -> Option<bool> {
    use std::os::fd::AsRawFd;
    for name in ACL_XATTRS {
        // SAFETY: a zero-size query only returns the value length and never
        // writes through the null buffer; `name` is NUL-terminated.
        let n = unsafe { libc::fgetxattr(f.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0) };
        if n >= 0 {
            return Some(true);
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ENODATA | libc::EOPNOTSUPP) => {}
            _ => return None,
        }
    }
    Some(false)
}

/// Elsewhere the ACL is not read, so it is unknown and a multi-name file
/// the uid does not own refuses. Only the reach report runs there.
#[cfg(all(unix, not(target_os = "linux")))]
fn extended_acl(_f: &File) -> Option<bool> {
    None
}

#[cfg(not(unix))]
pub(super) fn file_stat(_f: &File) -> Option<FileStat> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT_UID: u32 = 0;
    const AGENT_UID: u32 = 1000;
    const AGENT_GID: u32 = 1000;
    const OTHER_GID: u32 = 2000;
    const SUPP_GID: u32 = 3000;

    fn agent() -> Identity {
        Identity {
            euid: AGENT_UID,
            egid: AGENT_GID,
            groups: vec![SUPP_GID],
            privileged: false,
        }
    }

    fn st(nlink: u64, uid: u32, gid: u32, mode: u32) -> FileStat {
        FileStat {
            nlink,
            uid,
            gid,
            mode,
            acl: Some(false),
        }
    }

    fn verdict(s: FileStat) -> LinkVerdict {
        link_verdict(&s, || Some(agent()))
    }

    #[test]
    fn a_multi_link_file_the_uid_cannot_write_is_trusted() {
        // Root-owned 0755: the Nix store / busybox / libexec shape.
        assert_eq!(
            verdict(st(3, ROOT_UID, ROOT_UID, 0o100_755)),
            LinkVerdict::Trusted
        );
        // Owned by the agent's group but not group-writable.
        assert_eq!(
            verdict(st(2, ROOT_UID, AGENT_GID, 0o100_755)),
            LinkVerdict::Trusted
        );
    }

    #[test]
    fn a_multi_link_file_the_uid_can_write_is_refused() {
        let w = LinkVerdict::WritableHardLink;
        // Owner-writable, owned by the agent.
        assert_eq!(verdict(st(2, AGENT_UID, OTHER_GID, 0o100_755)), w);
        // Group-writable via the primary group, then a supplementary one.
        assert_eq!(verdict(st(2, ROOT_UID, AGENT_GID, 0o100_775)), w);
        assert_eq!(verdict(st(2, ROOT_UID, SUPP_GID, 0o100_775)), w);
        // World-writable.
        assert_eq!(verdict(st(2, ROOT_UID, ROOT_UID, 0o100_757)), w);
    }

    /// #2931 qa review, Critical: the owner can `chmod u+w` any file it owns,
    /// so no mode makes an owned multi-name file trusted.
    #[test]
    fn a_multi_link_file_the_uid_owns_is_refused_at_any_mode() {
        for mode in [0o100_555, 0o100_500, 0o100_000, 0o100_507] {
            assert_eq!(
                verdict(st(2, AGENT_UID, OTHER_GID, mode)),
                LinkVerdict::WritableHardLink,
                "{mode:o}"
            );
        }
    }

    #[test]
    fn a_privileged_identity_can_write_any_multi_link_file() {
        let cap = Identity {
            privileged: true,
            ..agent()
        };
        let s = st(2, ROOT_UID, ROOT_UID, 0o100_555);
        assert_eq!(
            link_verdict(&s, || Some(cap)),
            LinkVerdict::WritableHardLink
        );
    }

    /// An ACL may grant write the mode bits do not show; an unknown one
    /// refuses, a known absent one leaves the mode to decide.
    #[test]
    fn an_extended_or_unknown_acl_refuses_a_multi_link_file() {
        let with = |acl| FileStat {
            acl,
            ..st(2, ROOT_UID, ROOT_UID, 0o100_755)
        };
        assert_eq!(verdict(with(Some(true))), LinkVerdict::WritableHardLink);
        assert_eq!(verdict(with(None)), LinkVerdict::Unknown);
        assert_eq!(verdict(with(Some(false))), LinkVerdict::Trusted);
    }

    #[test]
    fn only_the_class_that_applies_counts() {
        assert_eq!(
            verdict(st(2, ROOT_UID, OTHER_GID, 0o100_770)),
            LinkVerdict::Trusted
        );
    }

    #[test]
    fn the_superuser_can_write_any_multi_link_file() {
        let root = Identity {
            euid: ROOT_UID,
            egid: ROOT_UID,
            groups: Vec::new(),
            privileged: false,
        };
        let s = st(2, ROOT_UID, ROOT_UID, 0o100_555);
        assert_eq!(
            link_verdict(&s, || Some(root)),
            LinkVerdict::WritableHardLink
        );
    }

    #[test]
    fn a_file_with_no_name_left_is_refused() {
        let s = st(0, ROOT_UID, ROOT_UID, 0o100_755);
        assert_eq!(verdict(s), LinkVerdict::Unlinked);
    }

    #[test]
    fn a_single_link_file_never_reads_the_identity() {
        let s = st(1, AGENT_UID, AGENT_GID, 0o100_777);
        assert_eq!(
            link_verdict(&s, || unreachable!("one name needs no identity")),
            LinkVerdict::Trusted
        );
    }

    #[test]
    fn an_unknown_identity_refuses_a_multi_link_file() {
        let s = st(2, ROOT_UID, ROOT_UID, 0o100_755);
        assert_eq!(link_verdict(&s, || None), LinkVerdict::Unknown);
    }

    #[cfg(unix)]
    #[test]
    fn the_running_identity_is_readable() {
        let id = Identity::current().expect("identity");
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        assert_eq!(id.euid, unsafe { libc::geteuid() });
    }

    /// A real file the test creates is owned by the running uid, so a
    /// second name for it is refused at every mode — through the real
    /// `fstat` path.
    #[cfg(unix)]
    #[test]
    fn a_real_owned_file_is_refused_at_any_mode() {
        use std::os::unix::fs::PermissionsExt;
        let me = Identity::current().expect("identity");
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        std::fs::write(&a, b"x").unwrap();
        std::fs::hard_link(&a, tmp.path().join("b")).unwrap();
        let f = File::open(&a).unwrap();
        let s = file_stat(&f).unwrap();
        assert_eq!(s.nlink, 2);
        assert_eq!(
            link_verdict(&s, || Some(me.clone())),
            LinkVerdict::WritableHardLink
        );
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o555)).unwrap();
        let s = file_stat(&f).unwrap();
        assert_eq!(link_verdict(&s, || Some(me)), LinkVerdict::WritableHardLink);
    }
}
