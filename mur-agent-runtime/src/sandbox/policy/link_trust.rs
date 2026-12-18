//! Whether a literal's hard-link count makes it untrustworthy (#2931 review).
//!
//! The exec-literal write check is by path. A second name for the same inode
//! under `fs_write` is invisible to it, and would let the agent rewrite the
//! file the allowlisted name still passes as — but only if the agent's uid
//! can write that inode's contents. A multi-name file it cannot write
//! (root-owned, not group/other-writable: the Nix store, busybox, git's
//! libexec, versioned perl/python) is trusted like a single-name one.
//!
//! "Can write" is the POSIX mode-bit test against the process's effective
//! uid, gid and supplementary groups, read from the open descriptor. ACLs and
//! capabilities are not modelled: a file only an ACL makes writable reads as
//! unwritable. Everything unknown refuses (fail closed).

// Only unix reads a descriptor's owner and mode; elsewhere the answer is "unknown".
#![cfg_attr(not(unix), allow(dead_code))]

use std::fs::File;

/// Write bit of the owner / group / other class in `st_mode`.
const MODE_WRITE_OWNER: u32 = 0o200;
const MODE_WRITE_GROUP: u32 = 0o020;
const MODE_WRITE_OTHER: u32 = 0o002;
/// The uid that writes any file regardless of its mode.
const SUPERUSER: u32 = 0;

/// What the test needs from the open file's `fstat`.
#[derive(Debug, Clone, Copy)]
pub(super) struct FileStat {
    pub nlink: u64,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

/// The identity the sandboxed agent runs as: effective uid and gid plus its
/// supplementary groups.
#[derive(Debug, Clone)]
pub(super) struct Identity {
    pub euid: u32,
    pub egid: u32,
    pub groups: Vec<u32>,
}

/// The verdict on a literal's names.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LinkVerdict {
    /// One name, or several the uid cannot write through.
    Trusted,
    /// `st_nlink == 0`: unlinked after the open, no name left to judge.
    Unlinked,
    /// More than one name and the uid can write the contents.
    WritableHardLink,
    /// The identity needed to answer could not be read.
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
            Some(id) if id.can_write(st) => LinkVerdict::WritableHardLink,
            Some(_) => LinkVerdict::Trusted,
        },
    }
}

impl Identity {
    /// The POSIX write test: exactly one class applies — owner, else group
    /// (primary or supplementary), else other — and the superuser passes any
    /// mode.
    pub(super) fn can_write(&self, st: &FileStat) -> bool {
        if self.euid == SUPERUSER {
            return true;
        }
        let bit = if st.uid == self.euid {
            MODE_WRITE_OWNER
        } else if st.gid == self.egid || self.groups.contains(&st.gid) {
            MODE_WRITE_GROUP
        } else {
            MODE_WRITE_OTHER
        };
        st.mode & bit != 0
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
        Some(Self { euid, egid, groups })
    }

    #[cfg(not(unix))]
    pub(super) fn current() -> Option<Self> {
        None
    }
}

/// The open file's link count, owner and mode from its descriptor; `None`
/// where they cannot be read.
#[cfg(unix)]
pub(super) fn file_stat(f: &File) -> Option<FileStat> {
    use std::os::unix::fs::MetadataExt;
    f.metadata().ok().map(|m| FileStat {
        nlink: m.nlink(),
        uid: m.uid(),
        gid: m.gid(),
        mode: m.mode(),
    })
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
        }
    }

    fn st(nlink: u64, uid: u32, gid: u32, mode: u32) -> FileStat {
        FileStat {
            nlink,
            uid,
            gid,
            mode,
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

    #[test]
    fn only_the_class_that_applies_counts() {
        // Owned by the agent with the owner bit clear but other-writable:
        // POSIX picks the owner class, which denies.
        assert_eq!(
            verdict(st(2, AGENT_UID, OTHER_GID, 0o100_507)),
            LinkVerdict::Trusted
        );
        // A group the agent is not in, group-writable only.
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
    /// second name for it is refused when owner-writable and trusted once
    /// the write bit is gone — through the real `fstat` path.
    #[cfg(unix)]
    #[test]
    fn a_real_file_follows_its_own_mode() {
        use std::os::unix::fs::PermissionsExt;
        let me = Identity::current().expect("identity");
        if me.euid == SUPERUSER {
            return; // root writes everything; the mode never decides
        }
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
        assert_eq!(link_verdict(&s, || Some(me)), LinkVerdict::Trusted);
    }
}
