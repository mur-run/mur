use super::*;
use std::io::{self, Read, Write};
use std::os::windows::fs::{OpenOptionsExt, symlink_dir, symlink_file};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;

/// `IO_REPARSE_TAG_MOUNT_POINT`.
const MOUNT_POINT_TAG: u32 = 0xA000_0003;

/// Turn the existing empty directory `at` into a junction to `target`.
fn make_junction(at: &Path, target: &Path) -> io::Result<()> {
    let print: Vec<u16> = target.to_str().unwrap().encode_utf16().collect();
    let subst: Vec<u16> = r"\??\"
        .encode_utf16()
        .chain(print.iter().copied())
        .collect();
    let (s, p) = (subst.len() as u16 * 2, print.len() as u16 * 2);
    let mut b = Vec::new();
    b.extend(MOUNT_POINT_TAG.to_le_bytes());
    // Data length: four u16 fields, then both names with their terminators.
    for v in [8 + s + 2 + p + 2, 0, 0, s, s + 2, p] {
        b.extend(v.to_le_bytes());
    }
    for v in subst.iter().chain(&[0]).chain(&print).chain(&[0]) {
        b.extend(v.to_le_bytes());
    }
    let dir = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(at)?;
    let mut returned = 0u32;
    // SAFETY: `b` is readable for its length; no output buffer, no overlapped.
    let ok = unsafe {
        DeviceIoControl(
            dir.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            b.as_ptr().cast(),
            b.len() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn junction(target: &Path, at: &Path) -> io::Result<()> {
    std::fs::create_dir(at)?;
    make_junction(at, target)
}

fn dir_symlink(target: &Path, at: &Path) -> io::Result<()> {
    symlink_dir(target, at)
}

type Link = fn(&Path, &Path) -> io::Result<()>;

struct Fixture {
    tmp: tempfile::TempDir,
    dir: PathBuf,
    outside: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let (dir, outside) = (tmp.path().join("d"), tmp.path().join("outside"));
    std::fs::create_dir(&dir).unwrap();
    std::fs::create_dir(&outside).unwrap();
    Fixture { tmp, dir, outside }
}

/// Swap the path for a link after `open`; none of the five operations follows.
fn swap_is_not_followed(link: Link) {
    let fx = fixture();
    for (dir, body) in [(&fx.dir, "ours"), (&fx.outside, "victim")] {
        std::fs::write(dir.join("a"), body).unwrap();
    }
    std::fs::write(fx.outside.join("only-outside"), "victim").unwrap();
    let pinned = PinnedDir::open(&fx.dir).unwrap();

    let moved = fx.tmp.path().join("moved");
    std::fs::rename(&fx.dir, &moved).unwrap();
    link(&fx.outside, &fx.dir).unwrap();
    // The link works, so by path every operation would reach `outside`.
    assert!(fx.dir.join("only-outside").is_file());

    assert_eq!(pinned.names().unwrap(), ["a"]);
    let mut seen = Vec::new();
    let see = |name: &str, regular| seen.push((name.to_owned(), regular));
    pinned.for_each_entry(see).unwrap();
    assert_eq!(seen, [("a".to_owned(), true)]);
    let mut s = String::new();
    let mut a = pinned.open_regular("a").unwrap().unwrap();
    a.read_to_string(&mut s).unwrap();
    drop(a);
    assert_eq!(s, "ours");
    pinned.create_new(".t").unwrap().write_all(b"x").unwrap();
    assert!(moved.join(".t").is_file());
    pinned.rename(".t", "only-outside").unwrap();
    assert_eq!(std::fs::read(moved.join("only-outside")).unwrap(), b"x");
    pinned.unlink("a").unwrap();
    assert!(!moved.join("a").exists());

    assert_eq!(std::fs::read_dir(&fx.outside).unwrap().count(), 2);
    for name in ["a", "only-outside"] {
        assert_eq!(std::fs::read(fx.outside.join(name)).unwrap(), b"victim");
    }
}

#[test]
fn a_dir_swapped_for_a_junction_after_open_is_not_followed() {
    swap_is_not_followed(junction);
}

#[test]
fn a_dir_swapped_for_a_symlink_after_open_is_not_followed() {
    swap_is_not_followed(dir_symlink);
}

/// No swap of the path at all: the pinned directory itself becomes a junction.
#[test]
fn a_dir_turned_into_a_junction_in_place_is_not_followed() {
    let fx = fixture();
    std::fs::write(fx.outside.join("a"), "victim").unwrap();
    let pinned = PinnedDir::open(&fx.dir).unwrap();
    make_junction(&fx.dir, &fx.outside).unwrap();
    assert!(fx.dir.join("a").is_file(), "the junction works by path");

    assert!(!pinned.names().unwrap_or_default().contains(&"a".to_owned()));
    assert!(!matches!(pinned.open_regular("a"), Ok(Some(_))));
    let _ = pinned.create_new("b");
    let _ = pinned.rename("a", "c");
    let _ = pinned.unlink("a");
    assert_eq!(std::fs::read_dir(&fx.outside).unwrap().count(), 1);
    assert_eq!(std::fs::read(fx.outside.join("a")).unwrap(), b"victim");
}

#[test]
fn open_refuses_a_link_at_the_directory() {
    for link in [junction as Link, dir_symlink] {
        let fx = fixture();
        let at = fx.tmp.path().join("link");
        link(&fx.outside, &at).unwrap();
        assert!(PinnedDir::open(&at).is_err());
    }
}

#[test]
fn a_planted_file_symlink_is_never_written_through() {
    let fx = fixture();
    let victim = fx.outside.join("victim");
    std::fs::write(&victim, "keep").unwrap();
    symlink_file(&victim, fx.dir.join("x")).unwrap();
    let pinned = PinnedDir::open(&fx.dir).unwrap();

    let e = pinned.create_new("x").unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
    assert!(pinned.open_regular("x").unwrap().is_none());
    pinned.create_new(".t").unwrap().write_all(b"new").unwrap();
    pinned.rename(".t", "x").unwrap();
    assert_eq!(std::fs::read(fx.dir.join("x")).unwrap(), b"new");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
}

/// `supersede` deletes a proposal it still has open for reading.
#[test]
fn unlink_and_replace_work_while_a_reader_holds_the_file() {
    let fx = fixture();
    let pinned = PinnedDir::open(&fx.dir).unwrap();
    for name in ["a", "b", ".t"] {
        pinned.create_new(name).unwrap();
    }
    let _a = pinned.open_regular("a").unwrap().unwrap();
    let _b = pinned.open_regular("b").unwrap().unwrap();
    pinned.unlink("a").unwrap();
    pinned.rename(".t", "b").unwrap();
    assert_eq!(pinned.names().unwrap(), ["b"]);
}

/// More entries than one listing buffer holds, listed twice.
#[test]
fn names_lists_everything_every_time() {
    let fx = fixture();
    let pinned = PinnedDir::open(&fx.dir).unwrap();
    let want: Vec<String> = (0..400).map(|i| format!("{i:0>60}.yaml")).collect();
    for name in &want {
        pinned.create_new(name).unwrap();
    }
    for _ in 0..2 {
        let mut got = pinned.names().unwrap();
        got.sort();
        assert_eq!(got, want);
    }
}

#[test]
fn a_name_that_is_not_one_component_is_refused() {
    let fx = fixture();
    let pinned = PinnedDir::open(&fx.dir).unwrap();
    for name in ["", ".", "..", r"..\outside\x", "../outside/x", "x:stream"] {
        let e = pinned.create_new(name).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{name:?}");
    }
    assert_eq!(std::fs::read_dir(&fx.outside).unwrap().count(), 0);
}
