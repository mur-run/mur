//! Atomic replace (spec §5 step 4): `create_new` temp → bytes → mode →
//! `rename`. Readers never see a partial file; a symlink at the destination
//! is replaced, never followed. No fsync (spec §5 crash scope).

use super::MANIFEST_FILE;
use super::fsops::{BundleFs, CreateErr, TempNamer, temp_name};
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

/// Temp-name attempts before an entry fails with `AlreadyExists`.
pub(crate) const MAX_TEMP_ATTEMPTS: u32 = 8;

pub(crate) fn write_atomic(
    fs: &dyn BundleFs,
    namer: &dyn TempNamer,
    dest: &Path,
    bytes: &[u8],
    exec: bool,
) -> io::Result<()> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination has no parent or file name",
        )
    };
    let parent = dest.parent().ok_or_else(invalid)?;
    let file_name = dest
        .file_name()
        .ok_or_else(invalid)?
        .to_string_lossy()
        .into_owned();
    let mut created = None;
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let tmp = parent.join(temp_name(&file_name, &namer.suffix()));
        match fs.write_new(&tmp, bytes) {
            Ok(()) => {
                created = Some(tmp);
                break;
            }
            Err(CreateErr::Exists) => continue,
            Err(CreateErr::Create(e)) => return Err(e),
            Err(CreateErr::Write(e)) => {
                let _ = fs.remove_file(&tmp); // MUR created it
                return Err(e);
            }
        }
    }
    let tmp = created.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{MAX_TEMP_ATTEMPTS} temp names were taken"),
        )
    })?;
    let finish = if exec { fs.set_exec(&tmp) } else { Ok(()) }.and_then(|()| fs.rename(&tmp, dest));
    if finish.is_err() {
        let _ = fs.remove_file(&tmp); // MUR created it
    }
    finish
}

/// Sorted (a `BTreeSet` iterates in order), one relpath per line.
pub(crate) fn render_manifest(set: &BTreeSet<String>) -> String {
    set.iter().map(|p| format!("{p}\n")).collect()
}

pub(crate) fn write_manifest(
    fs: &dyn BundleFs,
    namer: &dyn TempNamer,
    skill_dir: &Path,
    set: &BTreeSet<String>,
) -> io::Result<()> {
    write_atomic(
        fs,
        namer,
        &skill_dir.join(MANIFEST_FILE),
        render_manifest(set).as_bytes(),
        false,
    )
}
