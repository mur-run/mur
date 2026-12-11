//! Test seams: fault injection and kill simulation (plan assumption A2).

use super::super::MANIFEST_FILE;
use super::super::fsops::{BundleFs, CreateErr, FileKind, RealFs, TempNamer, temp_name};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Lstat,
    CreateDir,
    WriteNew,
    /// Fault fires after `write_new` created the file (empty), before its bytes.
    WriteBytes,
    SetExec,
    Rename,
    RemoveFile,
    RemoveDir,
    Read,
    OpenLock,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Action {
    /// Return an injected error of this kind instead of doing the call.
    Fail(io::ErrorKind),
    /// Simulate a process kill: panic with `KillMarker` before the call.
    Kill,
}

/// Panic payload of a simulated kill.
pub(crate) struct KillMarker;

struct Rule {
    op: Op,
    needle: String,
    nth: usize,
    action: Action,
    seen: usize,
}

/// Wraps `RealFs`; a rule fires once, on the `nth` (1-based) call of `op`
/// whose path contains `needle`. For `rename` the matched path is `to`.
pub(crate) struct FaultFs {
    real: RealFs,
    rules: Mutex<Vec<Rule>>,
    calls: Mutex<Vec<(Op, PathBuf)>>,
}

impl FaultFs {
    pub(crate) fn new() -> Self {
        Self {
            real: RealFs,
            rules: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn on(self, op: Op, needle: &str, nth: usize, action: Action) -> Self {
        self.rules.lock().unwrap().push(Rule {
            op,
            needle: needle.to_string(),
            nth,
            action,
            seen: 0,
        });
        self
    }

    /// Number of calls of `op` whose path contains `needle`.
    pub(crate) fn count(&self, op: Op, needle: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(o, p)| *o == op && slashed(p).contains(needle))
            .count()
    }

    fn hit(&self, op: Op, p: &Path) -> io::Result<()> {
        self.calls.lock().unwrap().push((op, p.to_path_buf()));
        let fired = {
            let mut rules = self.rules.lock().unwrap();
            let mut fired = None;
            for r in rules.iter_mut().filter(|r| r.op == op) {
                if slashed(p).contains(&r.needle) {
                    r.seen += 1;
                    if r.seen == r.nth && fired.is_none() {
                        fired = Some(r.action);
                    }
                }
            }
            fired
        }; // guard dropped here so a Kill panic never poisons the mutex
        match fired {
            None => Ok(()),
            Some(Action::Fail(kind)) => Err(io::Error::new(kind, "injected by FaultFs")),
            Some(Action::Kill) => std::panic::panic_any(KillMarker),
        }
    }
}

/// The path with `/` separators, so needles like `references/` match on Windows too.
fn slashed(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

impl BundleFs for FaultFs {
    fn lstat(&self, p: &Path) -> io::Result<FileKind> {
        self.hit(Op::Lstat, p)?;
        self.real.lstat(p)
    }
    fn create_dir(&self, p: &Path) -> io::Result<()> {
        self.hit(Op::CreateDir, p)?;
        self.real.create_dir(p)
    }
    fn write_new(&self, p: &Path, bytes: &[u8]) -> Result<(), CreateErr> {
        self.hit(Op::WriteNew, p).map_err(CreateErr::Create)?;
        if let Err(e) = self.hit(Op::WriteBytes, p) {
            self.real.write_new(p, b"")?;
            return Err(CreateErr::Write(e));
        }
        self.real.write_new(p, bytes)
    }
    fn set_exec(&self, p: &Path) -> io::Result<()> {
        self.hit(Op::SetExec, p)?;
        self.real.set_exec(p)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.hit(Op::Rename, to)?;
        self.real.rename(from, to)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.hit(Op::RemoveFile, p)?;
        self.real.remove_file(p)
    }
    fn remove_dir(&self, p: &Path) -> io::Result<()> {
        self.hit(Op::RemoveDir, p)?;
        self.real.remove_dir(p)
    }
    fn read(&self, p: &Path) -> io::Result<Vec<u8>> {
        self.hit(Op::Read, p)?;
        self.real.read(p)
    }
    fn open_lock_file(&self, p: &Path) -> io::Result<std::fs::File> {
        self.hit(Op::OpenLock, p)?;
        self.real.open_lock_file(p)
    }
}

/// Deterministic suffixes `t-0`, `t-1`, … so a test can plant at the next name.
pub(crate) struct SeqNamer(AtomicU64);

impl SeqNamer {
    pub(crate) fn new() -> Self {
        Self(AtomicU64::new(0))
    }
    /// The temp name attempt `n` will use for `file_name`.
    pub(crate) fn name_at(file_name: &str, n: u64) -> String {
        temp_name(file_name, &format!("t-{n}"))
    }
}

impl TempNamer for SeqNamer {
    fn suffix(&self) -> String {
        format!("t-{}", self.0.fetch_add(1, Ordering::Relaxed))
    }
}

/// Run `f`, require that it was killed by `Action::Kill`.
pub(crate) fn expect_kill<R>(f: impl FnOnce() -> R) {
    let err = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(_) => panic!("expected a simulated kill, but the call returned"),
        Err(e) => e,
    };
    assert!(
        err.downcast_ref::<KillMarker>().is_some(),
        "panicked, but not with KillMarker"
    );
}

pub(crate) fn write(p: &Path, s: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, s).unwrap();
}

pub(crate) fn read_string(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

/// Lines of the skill's manifest, or `None` when there is no manifest.
pub(crate) fn manifest_lines(dir: &Path) -> Option<Vec<String>> {
    std::fs::read_to_string(dir.join(MANIFEST_FILE))
        .ok()
        .map(|s| s.lines().map(str::to_string).collect())
}

/// `<tmp>/skills/<name>`, created (the parent always exists in production).
pub(crate) fn skill_dir(t: &tempfile::TempDir, name: &str) -> PathBuf {
    let d = t.path().join("skills").join(name);
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub(crate) fn entry(rel: &'static str, bytes: &'static [u8]) -> super::super::BundleEntry {
    super::super::BundleEntry {
        relpath: rel,
        bytes,
        is_exec: rel.starts_with("scripts/"),
    }
}

pub(crate) fn proceed(s: super::super::state::Step3) -> super::super::state::Plan {
    match s {
        super::super::state::Step3::Proceed(p) => p,
        super::super::state::Step3::Skip(why) => panic!("expected Proceed, got Skip({why})"),
    }
}

#[test]
fn temp_name_is_hidden_and_tagged() {
    assert_eq!(
        temp_name("new-spec.sh", "12-3"),
        ".new-spec.sh.mur-tmp-12-3"
    );
}

#[cfg(unix)]
#[test]
fn write_new_never_follows_a_planted_symlink() {
    let t = tempfile::tempdir().unwrap();
    write(&t.path().join("target"), "keep");
    std::os::unix::fs::symlink(t.path().join("target"), t.path().join("link")).unwrap();
    assert!(matches!(
        RealFs.write_new(&t.path().join("link"), b"x"),
        Err(CreateErr::Exists)
    ));
    assert_eq!(read_string(&t.path().join("target")), "keep");
}

#[test]
fn kill_fires_before_the_call_and_only_once() {
    let t = tempfile::tempdir().unwrap();
    let fs = FaultFs::new().on(Op::CreateDir, "a", 1, Action::Kill);
    expect_kill(|| fs.create_dir(&t.path().join("a")));
    assert!(
        !t.path().join("a").exists(),
        "the killed call must not happen"
    );
    fs.create_dir(&t.path().join("a")).unwrap();
    assert!(t.path().join("a").is_dir());
}
