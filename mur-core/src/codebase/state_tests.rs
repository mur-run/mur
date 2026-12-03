use super::*;

use mur_common::test_env::EnvGuard;

/// An index whose state files live under a throwaway `MUR_HOME`. The guard is
/// returned so the caller keeps the environment lock (and the override) for
/// the whole test — the real `~/.mur` is never touched.
fn index_in(home: &Path) -> (EnvGuard, CodebaseIndex) {
    let guard = EnvGuard::set([("MUR_HOME", home)]);
    let idx = CodebaseIndex::new("proj", &home.join("proj"));
    assert!(
        idx.meta_path().starts_with(home),
        "meta must live under the temp MUR_HOME, got {}",
        idx.meta_path().display()
    );
    (guard, idx)
}

fn tagged(tag: &str) -> IndexMetadata {
    IndexMetadata {
        last_indexed: tag.into(),
        ..IndexMetadata::default()
    }
}

#[test]
fn legacy_meta_without_indexed_head_deserializes_to_none() {
    let legacy = r#"{"project_path":"/p","files":{},"last_indexed":"2026-01-01T00:00:00Z"}"#;
    let meta: IndexMetadata = serde_json::from_str(legacy).unwrap();
    assert_eq!(meta.indexed_head, None);
    let stamped = IndexMetadata {
        indexed_head: Some("abc123".into()),
        ..IndexMetadata::default()
    };
    let back: IndexMetadata =
        serde_json::from_str(&serde_json::to_string(&stamped).unwrap()).unwrap();
    assert_eq!(back.indexed_head.as_deref(), Some("abc123"));
}

#[test]
fn save_meta_roundtrips_and_leaves_no_temp_file() {
    let t = tempfile::tempdir().unwrap();
    let (_env, idx) = index_in(t.path());
    idx.save_meta(&tagged("one")).unwrap();
    assert_eq!(idx.load_meta().unwrap().last_indexed, "one");
    let dir = idx.meta_path().parent().unwrap().to_path_buf();
    let leftovers: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "temp file left behind: {leftovers:?}");
}

/// A crash between temp write and rename leaves only a stray temp file; the
/// reader must still see the previous, intact meta.
#[test]
fn torn_temp_write_is_never_observable() {
    let t = tempfile::tempdir().unwrap();
    let (_env, idx) = index_in(t.path());
    idx.save_meta(&tagged("old")).unwrap();

    // Simulate the interrupted writer: half a JSON document in the temp file.
    let mut torn = idx.meta_path().into_os_string();
    torn.push(format!(".tmp-{}", std::process::id()));
    std::fs::write(&torn, r#"{"project_path":"/p","fi"#).unwrap();
    assert_eq!(idx.load_meta().unwrap().last_indexed, "old");

    // A subsequent save replaces the target wholesale (and reuses the temp).
    idx.save_meta(&tagged("new")).unwrap();
    assert_eq!(idx.load_meta().unwrap().last_indexed, "new");
    assert!(!Path::new(&torn).exists(), "stale temp must be consumed");
}

/// Concurrent readers hammering while a writer alternates must only ever parse
/// a complete old or new document.
#[test]
fn concurrent_reader_never_sees_a_partial_meta() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let t = tempfile::tempdir().unwrap();
    let (_env, idx) = index_in(t.path());
    let idx = Arc::new(idx);
    let big = |tag: &str| IndexMetadata {
        project_path: "x".repeat(64 * 1024),
        ..tagged(tag)
    };
    idx.save_meta(&big("a")).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let reader = {
        let (idx, stop) = (Arc::clone(&idx), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut reads = 0u32;
            while !stop.load(Ordering::Relaxed) {
                let m = idx
                    .read_meta()
                    .unwrap_or_else(|e| panic!("torn or missing meta observed: {e}"));
                assert!(matches!(m.last_indexed.as_str(), "a" | "b"));
                reads += 1;
            }
            reads
        })
    };
    for i in 0..200 {
        idx.save_meta(&big(if i % 2 == 0 { "b" } else { "a" }))
            .unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    assert!(reader.join().unwrap() > 0);
}

/// Sharing and lock violations reach std as `Uncategorized`; they must still
/// be retried like `PermissionDenied`. So must the not-found a reader sees
/// while `rename` replaces the file. Anything else fails at once (#2481).
#[cfg(windows)]
#[test]
fn rename_window_read_errors_are_transient() {
    use super::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, is_transient_read_error};
    use std::io::{Error, ErrorKind};
    /// `ERROR_FILE_NOT_FOUND`: std maps it to `ErrorKind::NotFound`, which is
    /// what production matches on, so the raw code lives only here.
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    /// `ERROR_INVALID_NAME`: a non-transient failure that must not be retried.
    const ERROR_INVALID_NAME: i32 = 123;
    assert!(is_transient_read_error(&Error::from_raw_os_error(
        ERROR_SHARING_VIOLATION
    )));
    assert!(is_transient_read_error(&Error::from_raw_os_error(
        ERROR_LOCK_VIOLATION
    )));
    assert!(is_transient_read_error(&Error::from(
        ErrorKind::PermissionDenied
    )));
    assert!(is_transient_read_error(&Error::from_raw_os_error(
        ERROR_FILE_NOT_FOUND
    )));
    assert!(!is_transient_read_error(&Error::from_raw_os_error(
        ERROR_INVALID_NAME
    )));
}

/// A missing file surfaces its I/O reason rather than a bare `None`.
#[test]
fn read_meta_reports_the_underlying_error() {
    let t = tempfile::tempdir().unwrap();
    let (_env, idx) = index_in(t.path());
    let err = idx.read_meta().unwrap_err();
    assert!(err.contains("kind=NotFound"), "{err}");
    std::fs::create_dir_all(idx.meta_path().parent().unwrap()).unwrap();
    std::fs::write(idx.meta_path(), "{").unwrap();
    assert!(idx.read_meta().unwrap_err().starts_with("parse failed"));
}

/// The retry stops on a deadline, not after a count: an attempt that itself
/// outlasts the budget is never repeated, where a count-based loop would run
/// it again and again (#2693).
#[test]
fn retry_within_stops_at_the_deadline_not_a_count() {
    use std::io::{Error, ErrorKind};
    use std::time::Duration;
    let mut attempts = 0;
    let res: std::io::Result<()> = super::retry_within(
        Duration::from_millis(10),
        Duration::from_millis(1),
        || {
            attempts += 1;
            std::thread::sleep(Duration::from_millis(30));
            Err(Error::from(ErrorKind::NotFound))
        },
        |_| true,
    );
    assert_eq!(res.unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(attempts, 1);
}

/// A transient failure keeps retrying until the budget is spent, and gives
/// back the last error rather than swallowing it.
#[test]
fn retry_within_waits_out_the_budget_on_persistent_transient_errors() {
    use std::io::{Error, ErrorKind};
    use std::time::{Duration, Instant};
    let budget = Duration::from_millis(20);
    let start = Instant::now();
    // No attempt count is asserted: a runner that stalls this thread past the
    // budget legitimately ends after one attempt. Retrying until success is
    // covered by `retry_within_returns_success_and_non_transient_errors_promptly`.
    let res: std::io::Result<()> = super::retry_within(
        budget,
        Duration::from_millis(2),
        || Err(Error::from(ErrorKind::NotFound)),
        |_| true,
    );
    assert_eq!(res.unwrap_err().kind(), ErrorKind::NotFound);
    assert!(start.elapsed() >= budget, "{:?}", start.elapsed());
}

/// Success after a transient failure is returned; a non-transient error is
/// returned at once without retrying.
#[test]
fn retry_within_returns_success_and_non_transient_errors_promptly() {
    use std::io::{Error, ErrorKind};
    use std::time::Duration;
    let budget = Duration::from_secs(60);
    let pause = Duration::from_millis(1);
    let mut attempts = 0;
    let ok = super::retry_within(
        budget,
        pause,
        || {
            attempts += 1;
            if attempts < 3 {
                Err(Error::from(ErrorKind::NotFound))
            } else {
                Ok(attempts)
            }
        },
        |e| e.kind() == ErrorKind::NotFound,
    );
    assert_eq!(ok.unwrap(), 3);

    let mut attempts = 0;
    let err: std::io::Result<()> = super::retry_within(
        budget,
        pause,
        || {
            attempts += 1;
            Err(Error::from(ErrorKind::InvalidData))
        },
        |e| e.kind() == ErrorKind::NotFound,
    );
    assert_eq!(err.unwrap_err().kind(), ErrorKind::InvalidData);
    assert_eq!(attempts, 1);
}
