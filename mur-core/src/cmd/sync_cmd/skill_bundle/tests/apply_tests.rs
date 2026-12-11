//! Spec §5 steps 4–5 and the §8 install failure rows.

use super::super::apply::{m1_set, write_entries, write_m1};
use super::super::atomic::MAX_TEMP_ATTEMPTS;
use super::super::state::plan_skill;
use super::super::{MANIFEST_FILE, RealFs};
use super::support::*;
use std::collections::BTreeSet;
use std::io::ErrorKind;

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn writes_nested_entries_and_confirms_them() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    let new = [
        entry("scripts/lib/util.sh", b"u"),
        entry("references/a.md", b"a"),
    ];
    let plan = proceed(plan_skill(&RealFs, &d, "s", &new));
    let ok = write_entries(&RealFs, &SeqNamer::new(), &d, "s", &plan);
    assert_eq!(ok, set(&["references/a.md", "scripts/lib/util.sh"]));
    assert_eq!(read_string(&d.join("scripts/lib/util.sh")), "u");
}

#[cfg(unix)]
#[test]
fn scripts_are_installed_0755() {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    let plan = proceed(plan_skill(
        &RealFs,
        &d,
        "s",
        &[entry("scripts/a.sh", b"#!/bin/sh\n")],
    ));
    write_entries(&RealFs, &SeqNamer::new(), &d, "s", &plan);
    let mode = std::fs::metadata(d.join("scripts/a.sh"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o755);
}

#[test]
fn unwritable_destination_dir_skips_that_entry_only() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    let new = [entry("references/a.md", b"a"), entry("scripts/b.sh", b"b")];
    let plan = proceed(plan_skill(&RealFs, &d, "s", &new));
    let fs = FaultFs::new().on(
        Op::CreateDir,
        "references",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    let ok = write_entries(&fs, &SeqNamer::new(), &d, "s", &plan);
    assert_eq!(ok, set(&["scripts/b.sh"]));
    assert!(!d.join("references/a.md").exists());
}

#[test]
fn failed_rewrite_of_an_owned_file_keeps_old_file_and_ownership() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join(MANIFEST_FILE), "references/a.md\n");
    write(&d.join("references/a.md"), "old");
    let plan = proceed(plan_skill(
        &RealFs,
        &d,
        "s",
        &[entry("references/a.md", b"new")],
    ));
    let fs = FaultFs::new().on(
        Op::Rename,
        "references/a.md",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    let ok = write_entries(&fs, &SeqNamer::new(), &d, "s", &plan);
    assert!(ok.is_empty());
    assert_eq!(read_string(&d.join("references/a.md")), "old");
    assert_eq!(
        m1_set(&plan, &ok),
        set(&["references/a.md"]),
        "still listed via old_kept"
    );
}

#[test]
fn failed_new_entry_is_not_in_m1() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    let plan = proceed(plan_skill(&RealFs, &d, "s", &[entry("scripts/a.sh", b"x")]));
    let fs = FaultFs::new().on(
        Op::SetExec,
        // The fault fires on the temp file `scripts/.a.sh<tag>`, so match the file name only.
        "a.sh",
        1,
        Action::Fail(ErrorKind::PermissionDenied),
    );
    let ok = write_entries(&fs, &SeqNamer::new(), &d, "s", &plan);
    assert!(m1_set(&plan, &ok).is_empty());
    assert!(!d.join("scripts/a.sh").exists());
}

#[test]
fn entry_temp_collisions_fail_that_entry_and_the_rest_install() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    std::fs::create_dir_all(d.join("assets")).unwrap();
    for n in 0..u64::from(MAX_TEMP_ATTEMPTS) {
        write(
            &d.join("assets").join(SeqNamer::name_at("a.bin", n)),
            "planted",
        );
    }
    // `writable` follows table order: a.bin tries suffixes 0..MAX, z.md gets the next one.
    let new = [entry("assets/a.bin", b"a"), entry("references/z.md", b"z")];
    let plan = proceed(plan_skill(&RealFs, &d, "s", &new));
    let ok = write_entries(&RealFs, &SeqNamer::new(), &d, "s", &plan);
    assert_eq!(ok, set(&["references/z.md"]));
    assert!(!d.join("assets/a.bin").exists());
}

#[test]
fn m1_is_old_kept_union_confirmed_and_written_sorted() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join(MANIFEST_FILE), "scripts/stale.sh\n");
    write(&d.join("scripts/stale.sh"), "s");
    let plan = proceed(plan_skill(
        &RealFs,
        &d,
        "s",
        &[entry("references/a.md", b"a")],
    ));
    let ok = write_entries(&RealFs, &SeqNamer::new(), &d, "s", &plan);
    let m1 = m1_set(&plan, &ok);
    write_m1(&RealFs, &SeqNamer::new(), &d, &m1).unwrap();
    assert_eq!(
        manifest_lines(&d).unwrap(),
        ["references/a.md", "scripts/stale.sh"]
    );
}

#[test]
fn m1_temp_collisions_retry_then_fail_leaving_old_manifest() {
    let t = tempfile::tempdir().unwrap();
    let d = skill_dir(&t, "s");
    write(&d.join(MANIFEST_FILE), "scripts/stale.sh\n");
    write(&d.join(SeqNamer::name_at(MANIFEST_FILE, 0)), "planted");
    write_m1(&RealFs, &SeqNamer::new(), &d, &set(&["scripts/x.sh"])).unwrap();
    assert_eq!(
        manifest_lines(&d).unwrap(),
        ["scripts/x.sh"],
        "retried with the next suffix"
    );

    write(&d.join(MANIFEST_FILE), "scripts/stale.sh\n");
    for n in 0..u64::from(MAX_TEMP_ATTEMPTS) {
        write(&d.join(SeqNamer::name_at(MANIFEST_FILE, n)), "planted");
    }
    assert!(write_m1(&RealFs, &SeqNamer::new(), &d, &set(&["scripts/x.sh"])).is_err());
    assert_eq!(read_string(&d.join(MANIFEST_FILE)), "scripts/stale.sh\n");
}
