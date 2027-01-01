//! Files that MUR changes and the user edits too.

use anyhow::{Context, Result, bail};
use mur_common::model::retry_permission_denied;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempPath;

/// How often MUR tries before it gives up on a file that keeps changing.
const MAX_ATTEMPTS: usize = 5;

/// How long MUR waits before it believes that a file is empty.
const EMPTY_FILE_WAIT: Duration = Duration::from_millis(100);

/// Digits of the content hash in the name of a copy.
const HASH_LEN: usize = 12;

/// Take the exclusive lock at `path` and hold it until the returned file is
/// dropped. `on_wait` runs first when somebody else holds it.
pub fn lock(path: &Path, on_wait: impl FnOnce()) -> Result<std::fs::File> {
    use fs2::FileExt;
    let locked = || -> io::Result<std::fs::File> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut options = std::fs::OpenOptions::new();
        let file = options
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        if file.try_lock_exclusive().is_err() {
            on_wait();
            file.lock_exclusive()?;
        }
        Ok(file)
    };
    locked().with_context(|| format!("lock {}", path.display()))
}

/// Change the file at `path`. `edit` gets its text, or `None` when there is no
/// such file, and returns the new text, or `None` to leave everything as it is.
/// Returns whether the file was written.
///
/// What someone else saves in the meantime is not replaced: `edit` runs again,
/// on that version. An empty file is read again after [`EMPTY_FILE_WAIT`],
/// because many programs empty a file before they write the new text.
///
/// Two cases are not covered. A program that opens the file just before it is
/// replaced, and writes just after, writes to the old one. If it also emptied the
/// file more than that wait before, `edit` never sees any of the text. And where
/// two files cannot be swapped, see [`rename_unless_changed`].
///
/// Two callers must not do this to the same file at once, so they hold a
/// [`lock`]. Without it, each could put back what the other replaced.
pub fn edit_text(
    path: &Path,
    edit: impl FnMut(Option<&str>) -> Result<Option<String>>,
) -> Result<bool> {
    edit_text_with(path, edit, std::thread::sleep)
}

/// [`edit_text`], with a `sleep` that tests can replace.
fn edit_text_with(
    path: &Path,
    mut edit: impl FnMut(Option<&str>) -> Result<Option<String>>,
    mut sleep: impl FnMut(Duration),
) -> Result<bool> {
    for _ in 0..MAX_ATTEMPTS {
        let mut seen = read_text(path)?;
        if seen.as_deref() == Some("") {
            sleep(EMPTY_FILE_WAIT);
            seen = read_text(path)?;
        }
        let Some(new) = edit(seen.as_deref())? else {
            return Ok(false);
        };
        if seen.as_ref() == Some(&new) {
            return Ok(false);
        }
        let seen = seen.as_deref().map(str::as_bytes);
        if replace_unless_changed(path, seen, new.as_bytes())? {
            return Ok(true);
        }
    }
    bail!("{} keeps changing, so it was left alone", path.display())
}

/// The text of the file at `path`, or `None` when there is no such file.
fn read_text(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        // Any other error is not "there is nothing to lose".
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Save `bytes` in `dir` as `<name>.<hash><ext>`, readable by its owner only,
/// and return the path. No copy is ever replaced: when that name holds something
/// else, such as a copy the user edited, the new one gets a number.
pub fn save_copy(dir: &Path, name: &str, ext: &str, bytes: &[u8]) -> Result<PathBuf> {
    mur_common::hitl::approval_token::create_private_dir(dir)
        .with_context(|| format!("create {}", dir.display()))?;
    let hash = mur_common::skill::hash::sha256_hex(bytes);
    let stem = format!("{name}.{}", &hash[..HASH_LEN]);
    let mut path = dir.join(format!("{stem}{ext}"));
    let mut number = 1;
    loop {
        match create_private(&path, bytes) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if std::fs::read(&path).is_ok_and(|found| found == bytes) {
                    return Ok(path);
                }
                number += 1;
                path = dir.join(format!("{stem}-{number}{ext}"));
            }
            Err(e) => return Err(e).with_context(|| format!("write {}", path.display())),
        }
    }
}

fn create_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    // On disk before the original is replaced.
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    if written.is_err() {
        let _ = std::fs::remove_file(path);
    }
    written
}

/// Put `new` at `path`, unless that is no longer what was read as `seen`
/// (`None`: there was no file). Returns whether it did.
fn replace_unless_changed(path: &Path, seen: Option<&[u8]>, new: &[u8]) -> Result<bool> {
    let now = match std::fs::metadata(path) {
        Ok(meta) => Some(meta),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("look at {}", path.display())),
    };
    if now.is_some() != seen.is_some() {
        return Ok(false);
    }
    let tmp = write_beside(path, now.as_ref(), new)
        .with_context(|| format!("write a new version of {}", path.display()))?;
    let Some(seen) = seen else {
        return match tmp.persist_noclobber(path) {
            Ok(()) => Ok(true),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e.error).with_context(|| format!("write {}", path.display())),
        };
    };
    swap_unless_changed(tmp, path, seen, new, exchange)
}

/// Let `tmp`, which holds `new`, trade places with `path`, unless that is no
/// longer what was read as `seen`. `swap` is [`exchange`], except in tests.
fn swap_unless_changed(
    tmp: TempPath,
    path: &Path,
    seen: &[u8],
    new: &[u8],
    swap: impl Fn(&Path, &Path) -> io::Result<()>,
) -> Result<bool> {
    match swap(&tmp, path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        // Only here, because a rename can lose a save that a swap would not.
        Err(e) if e.kind() == io::ErrorKind::Unsupported => {
            return rename_unless_changed(tmp, path, seen);
        }
        Err(e) => return Err(e).with_context(|| format!("replace {}", path.display())),
    }
    // `tmp` is now whatever was at `path`, which can be a save made after the
    // last look. In that case it goes back.
    let kept = (|| -> io::Result<bool> {
        if std::fs::read(&tmp)? == seen {
            return Ok(true);
        }
        let mut put = new.to_vec();
        for _ in 0..MAX_ATTEMPTS {
            let newest = std::fs::read(&tmp)?;
            swap(&tmp, path)?;
            if std::fs::read(&tmp)? == put {
                return Ok(false);
            }
            // Saved once more between the two swaps.
            put = newest;
        }
        Err(io::Error::other("it keeps changing"))
    })();
    kept.or_else(|e| {
        // It may be the only copy of that save, so it is not removed.
        let left = tmp.keep().map_err(|e| e.error)?;
        Err(e).with_context(|| {
            let (path, left) = (path.display(), left.display());
            format!("{path} was saved while it was being changed, look for that version in {left}")
        })
    })
}

/// A new file next to `path` with the content `new`. It gets the permissions of
/// the one it is going to replace, or else only its owner can read it.
fn write_beside(path: &Path, old: Option<&std::fs::Metadata>, new: &[u8]) -> io::Result<TempPath> {
    let dir = path.parent().unwrap_or(Path::new(""));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut tmp = tempfile::Builder::new()
        .prefix(&format!(".{name}.mur-"))
        .suffix(".tmp")
        .tempfile_in(dir)?;
    tmp.write_all(new)?;
    // Elsewhere the only permission is "read-only", and such a file cannot be
    // replaced anyway.
    #[cfg(unix)]
    if let Some(old) = old {
        tmp.as_file().set_permissions(old.permissions())?;
    }
    #[cfg(not(unix))]
    let _ = old;
    tmp.as_file().sync_all()?;
    Ok(tmp.into_temp_path())
}

/// For systems and filesystems that cannot swap two files. A save between the
/// last look and the rename is lost here. Windows refuses the rename while
/// another program has the file open, so it is tried again, after a new look.
fn rename_unless_changed(tmp: TempPath, path: &Path, seen: &[u8]) -> Result<bool> {
    let replace = |tmp: TempPath| {
        match std::fs::read(path) {
            Ok(found) if found == seen => {}
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err((e, tmp)),
        }
        let replaced = tmp.persist(path).map(|()| true);
        replaced.map_err(|e| (e.error, e.path))
    };
    retry_permission_denied(tmp, replace, std::thread::sleep)
        .with_context(|| format!("replace {}", path.display()))
}

/// Let two files trade places in one step. The error is `Unsupported` where the
/// system or the filesystem cannot do that.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE).map_err(swap_error)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn swap_error(e: rustix::io::Errno) -> io::Error {
    use rustix::io::Errno;
    // A Linux filesystem that does not know the flag says `INVAL`.
    let unsupported = [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP];
    if unsupported.contains(&e) {
        return io::Error::new(io::ErrorKind::Unsupported, e);
    }
    e.into()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn exchange(_a: &Path, _b: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Dir(tempfile::TempDir);

    impl Dir {
        fn with(text: &str) -> Self {
            let dir = Self(tempfile::tempdir().unwrap());
            fs::write(dir.file(), text).unwrap();
            dir
        }
        fn file(&self) -> PathBuf {
            self.0.path().join("rules")
        }
        fn text(&self) -> String {
            fs::read_to_string(self.file()).unwrap()
        }
        fn names(&self) -> Vec<String> {
            let names = fs::read_dir(self.0.path()).unwrap();
            let mut names: Vec<_> = names
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    #[test]
    fn a_save_made_meanwhile_is_edited_instead_of_replaced() {
        let dir = Dir::with("old");
        let mut calls = 0;
        let written = edit_text(&dir.file(), |text| {
            calls += 1;
            if calls == 1 {
                fs::write(dir.file(), "saved meanwhile").unwrap();
            }
            Ok(Some(format!("{} + block", text.unwrap())))
        });
        assert!(written.unwrap());
        assert_eq!(dir.text(), "saved meanwhile + block");
        assert_eq!((calls, dir.names()), (2, vec!["rules".to_string()]));
    }

    /// Many editors empty the file first and then write the new text.
    #[test]
    fn a_file_that_is_empty_during_a_save_is_read_again() {
        let dir = Dir::with("");
        let mut seen = Vec::new();
        let written = edit_text_with(
            &dir.file(),
            |text| {
                seen.push(text.map(str::to_string));
                Ok(Some(format!("{} + block", text.unwrap())))
            },
            |_| fs::write(dir.file(), "saved").unwrap(),
        );
        assert!(written.unwrap());
        assert_eq!(seen, [Some("saved".to_string())]);
        assert_eq!(dir.text(), "saved + block");
    }

    #[test]
    fn a_file_that_disappears_during_the_wait_is_seen_as_missing() {
        let dir = Dir::with("");
        let mut seen = Vec::new();
        let written = edit_text_with(
            &dir.file(),
            |text| {
                seen.push(text.map(str::to_string));
                Ok(None)
            },
            |_| fs::remove_file(dir.file()).unwrap(),
        );
        assert!(!written.unwrap());
        assert_eq!(seen, [None]);
    }

    #[test]
    fn only_an_empty_file_is_waited_for_and_only_once() {
        for (text, expected) in [("", 1), ("text", 0)] {
            let dir = Dir::with(text);
            let mut waits = Vec::new();
            let edit = |_: Option<&str>| Ok(Some("new".to_string()));
            assert!(edit_text_with(&dir.file(), edit, |wait| waits.push(wait)).unwrap());
            assert_eq!(waits, vec![Duration::from_millis(100); expected]);
            assert_eq!(dir.text(), "new");
        }
    }

    #[test]
    fn a_file_that_appears_or_disappears_meanwhile_is_looked_at_again() {
        let dir = Dir::with("old");
        let seen = |remove: bool| {
            let mut seen = Vec::new();
            let written = edit_text(&dir.file(), |text| {
                seen.push(text.map(str::to_string));
                if seen.len() > 1 {
                    return Ok(None);
                }
                match remove {
                    true => fs::remove_file(dir.file()).unwrap(),
                    false => fs::write(dir.file(), "theirs").unwrap(),
                }
                Ok(Some("ours".into()))
            });
            assert!(!written.unwrap());
            seen
        };
        assert_eq!(seen(true), [Some("old".to_string()), None]);
        assert!(dir.names().is_empty(), "not created again");
        assert_eq!(seen(false), [None, Some("theirs".to_string())]);
        assert_eq!(dir.text(), "theirs");
        assert_eq!(dir.names(), ["rules"]);
    }

    #[test]
    fn a_file_that_keeps_changing_is_left_alone() {
        let dir = Dir::with("old");
        let mut saves = 0;
        let result = edit_text(&dir.file(), |_| {
            saves += 1;
            fs::write(dir.file(), format!("save {saves}")).unwrap();
            Ok(Some("ours".into()))
        });
        assert!(result.is_err());
        assert_eq!(dir.text(), format!("save {MAX_ATTEMPTS}"));
        assert_eq!(dir.names(), ["rules"]);
    }

    #[test]
    fn the_same_text_is_not_written_again() {
        let dir = Dir::with("same");
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let file = fs::File::options().write(true).open(dir.file()).unwrap();
        file.set_modified(old).unwrap();
        drop(file);
        assert!(!edit_text(&dir.file(), |_| Ok(Some("same".into()))).unwrap());
        assert_eq!(fs::metadata(dir.file()).unwrap().modified().unwrap(), old);
    }

    #[test]
    fn only_a_missing_swap_leads_to_a_rename() {
        let dir = Dir::with("old");
        let replace = |kind: io::ErrorKind| {
            let tmp = write_beside(&dir.file(), None, b"new").unwrap();
            swap_unless_changed(tmp, &dir.file(), b"old", b"new", |_, _| Err(kind.into()))
        };
        assert!(replace(io::ErrorKind::PermissionDenied).is_err());
        assert_eq!(
            (dir.text(), dir.names()),
            ("old".into(), vec!["rules".into()])
        );
        assert!(!replace(io::ErrorKind::NotFound).unwrap());
        assert_eq!(dir.text(), "old");
        assert!(replace(io::ErrorKind::Unsupported).unwrap());
        assert_eq!(
            (dir.text(), dir.names()),
            ("new".into(), vec!["rules".into()])
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn only_some_errors_mean_that_a_swap_is_missing() {
        use rustix::io::Errno;
        for e in [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP] {
            assert_eq!(swap_error(e).kind(), io::ErrorKind::Unsupported, "{e}");
        }
        for e in [Errno::ACCESS, Errno::PERM, Errno::NOENT, Errno::IO] {
            assert_ne!(swap_error(e).kind(), io::ErrorKind::Unsupported, "{e}");
        }
    }

    /// Somebody saves before each swap. MUR stops, and the last save is kept.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn putting_a_save_back_ends_and_keeps_the_last_one() {
        let dir = Dir::with("old");
        let tmp = write_beside(&dir.file(), None, b"new").unwrap();
        let left = tmp.to_path_buf();
        let saves = std::cell::Cell::new(0);
        let result = swap_unless_changed(tmp, &dir.file(), b"old", b"new", |a, b| {
            saves.set(saves.get() + 1);
            fs::write(dir.file(), format!("save {}", saves.get())).unwrap();
            exchange(a, b)
        });
        let error = result.unwrap_err().to_string();
        assert!(error.contains(&left.display().to_string()), "{error}");
        assert_eq!(saves.get(), MAX_ATTEMPTS + 1);
        let last = format!("save {}", saves.get());
        assert_eq!(fs::read_to_string(left).unwrap(), last);
    }

    /// The way a file is replaced where two cannot trade places.
    #[test]
    fn without_a_swap_a_changed_file_is_not_replaced_either() {
        let dir = Dir::with("old");
        let tmp = || write_beside(&dir.file(), None, b"new").unwrap();
        assert!(!rename_unless_changed(tmp(), &dir.file(), b"older").unwrap());
        assert_eq!(dir.text(), "old");
        assert!(rename_unless_changed(tmp(), &dir.file(), b"old").unwrap());
        assert_eq!(dir.text(), "new");
        fs::remove_file(dir.file()).unwrap();
        assert!(!rename_unless_changed(tmp(), &dir.file(), b"new").unwrap());
        assert!(dir.names().is_empty());
    }

    /// As Windows does while another program has the file open. Here it is the
    /// directory that refuses.
    #[test]
    #[cfg(unix)]
    fn a_refused_rename_is_tried_again() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::with("old");
        let set_mode = |mode| {
            let mode = fs::Permissions::from_mode(mode);
            fs::set_permissions(dir.0.path(), mode).unwrap();
        };
        let tmp = write_beside(&dir.file(), None, b"new").unwrap();
        set_mode(0o500);
        let replaced = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(50));
                set_mode(0o700);
            });
            rename_unless_changed(tmp, &dir.file(), b"old")
        });
        assert!(replaced.unwrap());
        assert_eq!(dir.text(), "new");
    }

    #[test]
    fn no_copy_replaces_another_one() {
        let dir = Dir::with("");
        let copies = dir.0.path().join("copies");
        let save = |text: &str| save_copy(&copies, "app-rules", ".yaml", text.as_bytes()).unwrap();
        let first = save("mine");
        assert_eq!(save("mine"), first, "the same text needs no second copy");
        fs::write(&first, "mine, with a note").unwrap();

        let second = save("mine");
        assert_eq!(save("mine"), second);

        assert_eq!(fs::read_to_string(first).unwrap(), "mine, with a note");
        assert_eq!(fs::read_to_string(second).unwrap(), "mine");
        assert_eq!(fs::read_dir(copies).unwrap().count(), 2);
    }

    #[test]
    #[cfg(unix)]
    fn a_file_keeps_its_mode_and_a_copy_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = Dir::with("old");
        for own in [0o600, 0o664, 0o755] {
            fs::set_permissions(dir.file(), fs::Permissions::from_mode(own)).unwrap();
            assert!(edit_text(&dir.file(), |_| Ok(Some(format!("{own}")))).unwrap());
            assert_eq!(mode(&dir.file()), own);
        }
        // Also in a directory that others may read.
        fs::set_permissions(dir.0.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let copy = save_copy(dir.0.path(), "app-rules", "", b"mine").unwrap();
        assert_eq!(mode(&copy), 0o600);
    }
}
