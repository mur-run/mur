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
//!   `chmod u+w` away from rewritable. "The uid" is any of the real,
//!   effective and saved uids: `seteuid` switches between them with no
//!   capability (and the gids likewise).
//! - The superuser can write any file, and so can a Linux process with any
//!   capability in its permitted set: `capset` raises a permitted one into
//!   the effective set at will, and `CAP_SETUID`, `CAP_SYS_ADMIN` and the
//!   like reach a write as surely as `CAP_DAC_OVERRIDE` does.
//! - Otherwise the POSIX group / other write bit decides — unless the file
//!   carries an extended ACL, which may grant more than the mode shows.
//!   Linux reads the ACL xattrs; where they cannot be read (other
//!   platforms, which only run the reach report) the ACL is unknown.
//!
//! Everything unknown refuses (fail closed).
//!
//! The verdict describes the file as it stands when it is asked — at the
//! seal — and nothing earlier. A link count of one proves no second name
//! exists *now*; it does not prove the contents were never rewritten
//! through a name since removed. That is the same trust boundary every
//! literal has (`exec_files`: trusted as it stands when the agent seals):
//! whoever rewrote it before the seal already chose what it runs. What the
//! check closes is a second name that outlives the seal, through which the
//! sealed agent could rewrite the file the allowlisted name passes as.

// Only unix reads a descriptor's owner and mode; elsewhere the answer is "unknown".
#![cfg_attr(not(unix), allow(dead_code))]

use std::fs::File;

/// Write bit of the group / other class in `st_mode`. The owner's is never
/// read: the owner can always set it.
const MODE_WRITE_GROUP: u32 = 0o020;
const MODE_WRITE_OTHER: u32 = 0o002;
/// The uid that writes any file regardless of its mode.
const SUPERUSER: u32 = 0;
/// The `/proc/self/status` field holding the permitted capability set.
#[cfg(any(target_os = "linux", test))]
const CAP_PERMITTED_FIELD: &str = "CapPrm:";
/// The xattrs Linux stores an extended access ACL under (POSIX and NFSv4).
///
/// Network and userspace filesystems (FUSE, CIFS/SMB) may enforce access on
/// the server and report mode bits that do not reflect it, with no ACL xattr
/// to say so. The mode test cannot see that; such a mount is only as
/// trustworthy as the mode bits it reports.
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

/// Every identity the sandboxed agent can act as without a capability.
#[derive(Debug, Clone)]
pub(super) struct Identity {
    /// Real, effective and saved uids (real and effective where the saved
    /// one cannot be read).
    pub uids: Vec<u32>,
    /// Real, effective and saved gids, likewise.
    pub gids: Vec<u32>,
    /// Supplementary groups.
    pub groups: Vec<u32>,
    /// Holds any capability (Linux: a non-empty permitted set).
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
    /// `chmod` it may make; `None` when an ACL it would need is unknown, or
    /// when no real, effective or saved gid is known (supplementary groups
    /// alone do not decide the class).
    /// The owner, the superuser and a privileged process always can; else
    /// the POSIX class each reachable gid puts it in — group (any of its
    /// gids or supplementary groups), else other — decides, unless an
    /// extended ACL may grant more.
    pub(super) fn can_write(&self, st: &FileStat) -> Option<bool> {
        if self.privileged || self.uids.contains(&SUPERUSER) || self.uids.contains(&st.uid) {
            return Some(true);
        }
        // A process always holds a gid; none known means it is unread, and
        // the class it puts the agent in cannot be judged (#2978).
        if self.gids.is_empty() {
            return None;
        }
        // Supplementary groups stay whatever gid it switches to.
        let in_groups = self.groups.contains(&st.gid);
        let as_group = in_groups || self.gids.contains(&st.gid);
        let as_other = !in_groups && self.gids.iter().any(|g| *g != st.gid);
        if (as_group && st.mode & MODE_WRITE_GROUP != 0)
            || (as_other && st.mode & MODE_WRITE_OTHER != 0)
        {
            return Some(true);
        }
        // An ACL can grant this uid write the mode bits do not show.
        st.acl
    }

    /// The running process's identity; `None` where it cannot be read.
    #[cfg(unix)]
    pub(super) fn current() -> Option<Self> {
        let (uids, gids) = ids()?;
        // SAFETY: a zero-length request only returns the group count and
        // never writes through the null pointer.
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        let mut groups = vec![0; usize::try_from(count).ok()?];
        // SAFETY: `groups` holds `count` writable `gid_t`s, the length passed.
        let got = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
        groups.truncate(usize::try_from(got).ok()?);
        Some(Self {
            uids,
            gids,
            groups,
            privileged: privileged()?,
        })
    }

    #[cfg(not(unix))]
    pub(super) fn current() -> Option<Self> {
        None
    }
}

/// Real, effective and saved uids and gids; `None` where they cannot be read.
#[cfg(target_os = "linux")]
fn ids() -> Option<(Vec<u32>, Vec<u32>)> {
    let (mut ru, mut eu, mut su) = (0, 0, 0);
    let (mut rg, mut eg, mut sg) = (0, 0, 0);
    // SAFETY: each call writes three ids through valid, exclusive pointers.
    let ok = unsafe {
        libc::getresuid(&mut ru, &mut eu, &mut su) == 0
            && libc::getresgid(&mut rg, &mut eg, &mut sg) == 0
    };
    ok.then(|| (vec![ru, eu, su], vec![rg, eg, sg]))
}

/// Real and effective ids. The saved ones are not read here; only the reach
/// report runs on these platforms, and the unknown ACL already refuses any
/// multi-name file the uid does not own.
#[cfg(all(unix, not(target_os = "linux")))]
fn ids() -> Option<(Vec<u32>, Vec<u32>)> {
    // SAFETY: these take no arguments, touch no memory and cannot fail.
    let ids = unsafe {
        (
            vec![libc::getuid(), libc::geteuid()],
            vec![libc::getgid(), libc::getegid()],
        )
    };
    Some(ids)
}

/// Whether the process holds any capability, from `/proc/self/status`;
/// `None` where it cannot be read.
#[cfg(target_os = "linux")]
fn privileged() -> Option<bool> {
    parse_caps(&std::fs::read_to_string("/proc/self/status").ok()?)
}

/// Whether a `/proc/<pid>/status` text has a non-empty permitted set.
/// Permitted, not effective: `capset` raises any permitted capability into
/// the effective set without asking.
#[cfg(any(target_os = "linux", test))]
fn parse_caps(status: &str) -> Option<bool> {
    let hex = status
        .lines()
        .find_map(|l| l.strip_prefix(CAP_PERMITTED_FIELD))?;
    let permitted = u64::from_str_radix(hex.trim(), 16).ok()?;
    Some(permitted != 0)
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
            uids: vec![AGENT_UID; 3],
            gids: vec![AGENT_GID; 3],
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
            uids: vec![ROOT_UID; 3],
            gids: vec![ROOT_UID; 3],
            groups: Vec::new(),
            privileged: false,
        };
        // Owned by someone else, so only the superuser rule can grant it.
        let s = st(2, AGENT_UID, AGENT_GID, 0o100_555);
        assert_eq!(
            link_verdict(&s, || Some(root)),
            LinkVerdict::WritableHardLink
        );
    }

    /// #2931 qa re-review: `seteuid` reaches the real and saved uids with no
    /// capability, so a file any of them owns is the uid's own. Each slot
    /// (real, effective, saved) is varied on its own.
    #[test]
    fn a_file_any_uid_slot_owns_is_refused() {
        const OWNER_UID: u32 = 4000;
        let s = st(2, OWNER_UID, OTHER_GID, 0o100_555);
        for (slot, uids) in [
            ("real", vec![OWNER_UID, AGENT_UID, AGENT_UID]),
            ("effective", vec![AGENT_UID, OWNER_UID, AGENT_UID]),
            ("saved", vec![AGENT_UID, AGENT_UID, OWNER_UID]),
        ] {
            let id = Identity { uids, ..agent() };
            assert_eq!(
                link_verdict(&s, || Some(id)),
                LinkVerdict::WritableHardLink,
                "{slot} uid owns the file"
            );
        }
        // No slot owns it and the mode has no write bit: still trusted.
        assert_eq!(link_verdict(&s, || Some(agent())), LinkVerdict::Trusted);
    }

    /// Likewise a reachable gid, whichever slot holds it: group class through
    /// that gid, and other class through any gid that is not the file's.
    #[test]
    fn every_reachable_gid_picks_its_class() {
        let id = |gids: Vec<u32>| Identity {
            gids,
            groups: Vec::new(),
            ..agent()
        };
        let group_w = st(2, ROOT_UID, OTHER_GID, 0o100_775);
        for (slot, gids) in [
            ("real", vec![OTHER_GID, AGENT_GID, AGENT_GID]),
            ("effective", vec![AGENT_GID, OTHER_GID, AGENT_GID]),
            ("saved", vec![AGENT_GID, AGENT_GID, OTHER_GID]),
        ] {
            assert_eq!(
                link_verdict(&group_w, || Some(id(gids.clone()))),
                LinkVerdict::WritableHardLink,
                "{slot} gid is the file's group"
            );
        }
        let other_w = st(2, ROOT_UID, OTHER_GID, 0o100_757);
        // One slot is not the file's gid while the others are: that gid
        // reaches the other class.
        for (slot, gids) in [
            ("real", vec![AGENT_GID, OTHER_GID, OTHER_GID]),
            ("effective", vec![OTHER_GID, AGENT_GID, OTHER_GID]),
            ("saved", vec![OTHER_GID, OTHER_GID, AGENT_GID]),
        ] {
            assert_eq!(
                link_verdict(&other_w, || Some(id(gids.clone()))),
                LinkVerdict::WritableHardLink,
                "{slot} gid is not the file's group"
            );
        }
        // Only the file's gid, and the group class is not writable.
        assert_eq!(
            link_verdict(&other_w, || Some(id(vec![OTHER_GID; 3]))),
            LinkVerdict::Trusted
        );
    }

    /// No gid known at all is unknown, whichever class bit is set: the
    /// unread gid may be the file's group or not (#2978). The owner, the
    /// superuser and a privileged process are still judged without one.
    #[test]
    fn an_empty_gid_list_is_unknown() {
        let id = |uids: Vec<u32>| Identity {
            uids,
            gids: Vec::new(),
            groups: Vec::new(),
            ..agent()
        };
        for mode in [0o100_775, 0o100_757, 0o100_755] {
            assert_eq!(
                link_verdict(&st(2, ROOT_UID, OTHER_GID, mode), || Some(id(
                    vec![AGENT_UID; 3]
                ))),
                LinkVerdict::Unknown,
                "mode {mode:o}"
            );
        }
        let owned = st(2, AGENT_UID, OTHER_GID, 0o100_755);
        assert_eq!(
            link_verdict(&owned, || Some(id(vec![AGENT_UID; 3]))),
            LinkVerdict::WritableHardLink
        );
        // The superuser on a file it does not own: only that rule grants it.
        assert_eq!(
            link_verdict(&owned, || Some(id(vec![ROOT_UID; 3]))),
            LinkVerdict::WritableHardLink
        );
        // Supplementary groups do not stand in for the unread gids: one
        // holding the file's group, with the group class writable, is still
        // unknown, not writable (#2979 review).
        let with_groups = Identity {
            groups: vec![SUPP_GID],
            ..id(vec![AGENT_UID; 3])
        };
        assert_eq!(
            link_verdict(&st(2, ROOT_UID, SUPP_GID, 0o100_775), || Some(with_groups)),
            LinkVerdict::Unknown
        );
        let root_owned = st(2, ROOT_UID, OTHER_GID, 0o100_755);
        let privileged = Identity {
            privileged: true,
            ..id(vec![AGENT_UID; 3])
        };
        assert_eq!(
            link_verdict(&root_owned, || Some(privileged)),
            LinkVerdict::WritableHardLink
        );
    }

    /// The permitted set decides, not the effective one: `capset` raises a
    /// permitted capability at will. Missing or malformed is unknown.
    #[test]
    fn caps_are_read_from_the_permitted_set() {
        let status = |eff: &str, prm: &str| {
            format!("Name:\tx\nCapInh:\t0\nCapPrm:\t{prm}\nCapEff:\t{eff}\n")
        };
        assert_eq!(
            parse_caps(&status("0000000000000000", "0000000000000000")),
            Some(false)
        );
        assert_eq!(
            parse_caps(&status("0000000000000000", "0000000000000080")),
            Some(true)
        );
        assert_eq!(
            parse_caps(&status("000001ffffffffff", "000001ffffffffff")),
            Some(true)
        );
        assert_eq!(parse_caps("Name:\tx\nCapEff:\t0\n"), None);
        assert_eq!(parse_caps(&status("0", "not-hex")), None);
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
        assert!(id.uids.contains(&unsafe { libc::geteuid() }));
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

    /// A fresh file carries no ACL: the real `fgetxattr` path answers a
    /// known `false`, not unknown, so the mode test still decides.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_plain_file_reads_as_no_acl() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        std::fs::write(&a, b"x").unwrap();
        assert_eq!(extended_acl(&File::open(&a).unwrap()), Some(false));
    }

    /// With `setfacl` on the host, an ACL entry reads as present. Skipped
    /// where the tool or the filesystem's ACL support is missing.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_with_an_acl_entry_reads_as_acl() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        std::fs::write(&a, b"x").unwrap();
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        let entry = format!("u:{}:rw", unsafe { libc::geteuid() });
        let set = std::process::Command::new("setfacl")
            .arg("-m")
            .arg(&entry)
            .arg(&a)
            .status();
        if !set.is_ok_and(|s| s.success()) {
            eprintln!("skip: setfacl unavailable or unsupported here");
            return;
        }
        assert_eq!(extended_acl(&File::open(&a).unwrap()), Some(true));
    }

    /// The positive control the owned-file tests cannot give: a real
    /// multi-name file another uid owns and the agent cannot write stays
    /// trusted through the real `fstat`, `fgetxattr` and `/proc` reads.
    /// Runs only as a non-root, capability-free uid where such a file
    /// exists (git's libexec on most distributions); skipped otherwise.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_real_root_owned_multi_name_file_is_trusted() {
        use std::os::unix::fs::MetadataExt;
        const DIRS: [&str; 3] = ["/usr/lib/git-core", "/usr/libexec/git-core", "/usr/bin"];
        let Some(me) = Identity::current() else {
            panic!("identity unreadable");
        };
        if me.privileged || me.uids.contains(&SUPERUSER) {
            eprintln!("skip: running privileged");
            return;
        }
        let found = DIRS
            .iter()
            .filter_map(|d| std::fs::read_dir(d).ok())
            .flatten()
            .filter_map(Result::ok)
            .find(|e| {
                e.metadata().is_ok_and(|m| {
                    m.is_file() && m.nlink() > 1 && m.uid() == SUPERUSER && m.mode() & 0o022 == 0
                })
            });
        let Some(entry) = found else {
            eprintln!("skip: no root-owned multi-name file here");
            return;
        };
        let f = File::open(entry.path()).unwrap();
        let s = file_stat(&f).unwrap();
        if s.acl != Some(false) {
            eprintln!(
                "skip: {} has an ACL or an unreadable one",
                entry.path().display()
            );
            return;
        }
        assert_eq!(
            link_verdict(&s, || Some(me)),
            LinkVerdict::Trusted,
            "{}",
            entry.path().display()
        );
    }
}
