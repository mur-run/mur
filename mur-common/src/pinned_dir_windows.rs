//! Windows half of [`super`]: the same guarantee, through NT handle-relative
//! calls.
//!
//! The directory is opened once, without following a reparse point at it, and
//! every operation names an entry relative to that handle. `OBJ_DONT_REPARSE`
//! makes the kernel refuse any reparse point met on the way, which also covers
//! an empty directory turned into a junction in place, under the open handle.
//! That flag needs Windows 10 1607 / Server 2016; an older system gets an
//! error, never a path-based fallback.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
    FILE_RENAME_INFORMATION, FILE_RENAME_INFORMATION_0, FILE_SYNCHRONOUS_IO_NONALERT,
    FileRenameInformation, FileRenameInformationEx, NtCreateFile, NtSetInformationFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED,
    HANDLE, NTSTATUS, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_ID_BOTH_DIR_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FileDispositionInfo,
    FileDispositionInfoEx, FileIdBothDirectoryInfo, GetFileInformationByHandleEx, SYNCHRONIZE,
    SetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::System::Kernel::{OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE};

const DIR_ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// `FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS |
/// FILE_RENAME_IGNORE_READONLY_ATTRIBUTE` (ntifs.h; not in `windows-sys`).
const RENAME_FLAGS: u32 = 0x1 | 0x2 | 0x40;

/// Listing buffer, in `u64` units so entries are 8-byte aligned (32 KiB).
const LIST_BUF_U64S: usize = 4096;

pub struct PinnedDir {
    dir: File,
}

impl PinnedDir {
    /// Open `dir` itself without following a symlink or junction at it.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .access_mode(DIR_ACCESS)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(dir)?;
        // Read from the handle, so this describes what was opened. `is_dir`
        // is false for a directory symlink and for a junction.
        if !file.metadata()?.is_dir() {
            return Err(io::Error::other(format!(
                "{} is not a directory",
                dir.display()
            )));
        }
        Ok(Self { dir: file })
    }

    /// Entry names that are valid Unicode; anything else cannot be an id.
    pub fn names(&self) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        self.for_each_entry(|name, _| out.push(name.to_owned()))?;
        Ok(out)
    }

    /// Hand each of [`names`](Self::names) to `f` without collecting them, for
    /// a directory whose owner decides how many entries it holds. The flag says
    /// whether the entry was a regular file when it was listed.
    pub fn for_each_entry(&self, mut f: impl FnMut(&str, bool)) -> io::Result<()> {
        // A handle carries one listing cursor, so list through a fresh handle
        // to the same directory (an empty relative name).
        let dir = self.open_at(&[], DIR_ACCESS, SHARE_ALL, FILE_OPEN, FILE_DIRECTORY_FILE)?;
        let mut buf = vec![0u64; LIST_BUF_U64S];
        let len = buf.len() * size_of::<u64>();
        loop {
            // SAFETY: `buf` is writable for `len` bytes and outlives the call.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    dir.as_raw_handle(),
                    FileIdBothDirectoryInfo,
                    buf.as_mut_ptr().cast(),
                    len as u32,
                )
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    return Ok(());
                }
                return Err(e);
            }
            let base = buf.as_ptr().cast::<u8>();
            let mut at = 0usize;
            loop {
                // SAFETY: the kernel wrote a chain of 8-byte-aligned entries
                // inside `buf`; `NextEntryOffset` walks it and 0 ends it. The
                // name is read through the raw pointer because it runs past
                // the declared one-element array.
                let (next, attributes, name) = unsafe {
                    let entry = base.add(at).cast::<FILE_ID_BOTH_DIR_INFO>();
                    let units = (*entry).FileNameLength as usize / size_of::<u16>();
                    let first = (&raw const (*entry).FileName).cast::<u16>();
                    (
                        (*entry).NextEntryOffset as usize,
                        (*entry).FileAttributes,
                        std::slice::from_raw_parts(first, units),
                    )
                };
                if let Ok(name) = String::from_utf16(name)
                    && name != "."
                    && name != ".."
                {
                    let special = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT;
                    f(&name, attributes & special == 0);
                }
                if next == 0 {
                    break;
                }
                at += next;
            }
        }
    }

    /// The entry `name` if it is a regular file; `None` for anything else
    /// (a link, any other reparse point, a directory).
    pub fn open_regular(&self, name: &str) -> io::Result<Option<File>> {
        let f = self.open_at(&entry(name)?, FILE_GENERIC_READ, SHARE_ALL, FILE_OPEN, 0)?;
        let meta = f.metadata()?;
        let plain = meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0;
        Ok(plain.then_some(f))
    }

    /// Delete the entry `name` itself, inside the pinned directory.
    pub fn unlink(&self, name: &str) -> io::Result<()> {
        let f = self.open_at(
            &entry(name)?,
            DELETE | SYNCHRONIZE,
            SHARE_ALL,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE,
        )?;
        // POSIX semantics free the name at once, even while a reader still
        // has the file open. Filesystems without them get the classic delete.
        let posix = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE
                | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
                | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        };
        match set_info(&f, FileDispositionInfoEx, &posix) {
            Err(e) if unsupported(&e) => {
                let classic = FILE_DISPOSITION_INFO { DeleteFile: 1 };
                set_info(&f, FileDispositionInfo, &classic)
            }
            done => done,
        }
    }

    /// Create `name` fresh inside the pinned directory, with the directory's
    /// inherited ACL. Fails if anything — a file, a planted link — is there.
    pub fn create_new(&self, name: &str) -> io::Result<File> {
        self.open_at(
            &entry(name)?,
            FILE_GENERIC_WRITE,
            SHARE_ALL,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
        )
    }

    /// Rename `from` to `to`, both inside the pinned directory. A link at
    /// `to` is replaced itself, never written through.
    pub fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let to = entry(to)?;
        // The rename call has no `OBJ_DONT_REPARSE`. Not sharing DELETE keeps
        // `from` where it is until the rename is done, so the directory cannot
        // be emptied, and only an empty one can be turned into a junction.
        let f = self.open_at(
            &entry(from)?,
            DELETE | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_OPEN,
            0,
        )?;

        let name_bytes = to.len() * size_of::<u16>();
        let name_at = offset_of!(FILE_RENAME_INFORMATION, FileName);
        let len = (name_at + name_bytes).max(size_of::<FILE_RENAME_INFORMATION>());
        let mut buf = vec![0u64; len.div_ceil(size_of::<u64>())];
        let info = buf.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
        let set = |mode: FILE_RENAME_INFORMATION_0, class| {
            let mut io_status = empty_io_status();
            // SAFETY: `buf` is 8-byte aligned and at least `len` bytes, which
            // holds the header plus the whole name; both handles are open.
            let status = unsafe {
                (&raw mut (*info).Anonymous).write(mode);
                (&raw mut (*info).RootDirectory).write(self.dir.as_raw_handle());
                (&raw mut (*info).FileNameLength).write(name_bytes as u32);
                std::ptr::copy_nonoverlapping(
                    to.as_ptr(),
                    info.cast::<u8>().add(name_at).cast::<u16>(),
                    to.len(),
                );
                NtSetInformationFile(
                    f.as_raw_handle(),
                    &mut io_status,
                    info.cast::<c_void>(),
                    len as u32,
                    class,
                )
            };
            check(status)
        };
        let posix = FILE_RENAME_INFORMATION_0 {
            Flags: RENAME_FLAGS,
        };
        match set(posix, FileRenameInformationEx) {
            // `Flags: 1` also sets `ReplaceIfExists`, and leaves no stale bytes.
            Err(e) if unsupported(&e) => set(
                FILE_RENAME_INFORMATION_0 { Flags: 1 },
                FileRenameInformation,
            ),
            done => done,
        }
    }

    /// Open `name` relative to the pinned handle, following nothing.
    fn open_at(
        &self,
        name: &[u16],
        access: u32,
        share: u32,
        disposition: u32,
        options: u32,
    ) -> io::Result<File> {
        let bytes = u16::try_from(size_of_val(name))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "entry name too long"))?;
        let object_name = UNICODE_STRING {
            Length: bytes,
            MaximumLength: bytes,
            Buffer: name.as_ptr().cast_mut(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: self.dir.as_raw_handle(),
            ObjectName: &object_name,
            Attributes: (OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE) as u32,
            SecurityDescriptor: null(),
            SecurityQualityOfService: null(),
        };
        let mut handle: HANDLE = null_mut();
        let mut io_status = empty_io_status();
        // SAFETY: every pointer refers to a local that outlives the call, and
        // the kernel does not write through `object_name.Buffer`.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &attributes,
                &mut io_status,
                null(),
                FILE_ATTRIBUTE_NORMAL,
                share,
                disposition,
                options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                null(),
                0,
            )
        };
        check(status)?;
        // SAFETY: the call succeeded, so `handle` is open and ours alone.
        Ok(unsafe { File::from_raw_handle(handle) })
    }
}

/// `name` as one path component. A separator would leave the directory and a
/// `:` would name an alternate data stream.
fn entry(name: &str) -> io::Result<Vec<u16>> {
    if matches!(name, "" | "." | "..") || name.contains(['\\', '/', ':', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not a plain entry name"),
        ));
    }
    Ok(name.encode_utf16().collect())
}

fn empty_io_status() -> IO_STATUS_BLOCK {
    // SAFETY: a plain C struct of integers and pointers; zero is valid.
    unsafe { std::mem::zeroed() }
}

fn check(status: NTSTATUS) -> io::Result<()> {
    if status >= 0 {
        return Ok(());
    }
    // SAFETY: a pure conversion with no pointers.
    let code = unsafe { RtlNtStatusToDosError(status) };
    Err(io::Error::from_raw_os_error(code as i32))
}

fn set_info<T>(file: &File, class: i32, info: &T) -> io::Result<()> {
    // SAFETY: `info` is readable for `size_of::<T>()` bytes during the call.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            class,
            std::ptr::from_ref(info).cast(),
            size_of::<T>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The filesystem does not know the POSIX-semantics information class.
fn unsupported(e: &io::Error) -> bool {
    e.raw_os_error().is_some_and(|code| {
        [
            ERROR_INVALID_FUNCTION,
            ERROR_INVALID_PARAMETER,
            ERROR_NOT_SUPPORTED,
        ]
        .contains(&(code as u32))
    })
}
