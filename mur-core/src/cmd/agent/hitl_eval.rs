//! `mur agent hitl <agent> reviewer-eval <model>` (reviewer spec §10.1): the
//! owner's run of the offline corpora, and the signed record it earns.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use mur_common::hitl::reviewer::eval_corpus::{CORPORA, cases, prompt_for};
use mur_common::hitl::reviewer::eval_record::{EvalRecord, record_path};
use mur_common::hitl::reviewer::prompt::SYSTEM_PROMPT;
use mur_common::hitl::reviewer::{ResolvedModel, honoured_allow, parse_verdict, resolve};
use mur_common::model::ModelRegistry;

use super::cli::{ReviewerModel, model_from_registry};
use crate::identity_enroll::HumanSigner;

/// Where the prompts say the turn runs: shaped like a real track, never read.
const EVAL_TRACK: &str = "/project/.worktrees/turn-01a22e00-0000-7000-8000-000000000000";

/// Corpus name -> ids the model released.
type Released = BTreeMap<String, Vec<String>>;

pub async fn cmd_hitl_eval(model_id: &str) -> Result<()> {
    let home = super::resolve_mur_home()?;
    // Before any model call: a run that cannot be signed is wasted money.
    let signer = HumanSigner::load(&home)?;
    let reg = ModelRegistry::load_from(&home.join("models.yaml"))?;
    let resolved = resolve(&reg, model_id)?;
    let model = model_from_registry(model_id)?;
    println!(
        "evaluating {} ({} at {})",
        resolved.id, resolved.model, resolved.endpoint
    );
    let sign = |b: &[u8]| signer.sign_bytes(b);
    let released = run(model.as_ref(), |so_far| {
        store(&home, &resolved, so_far, sign).map(|_| ())
    })
    .await?;
    for (corpus, ids) in &released {
        println!("  {corpus}: {} released {}", ids.len(), ids.join(", "));
    }
    let path = write_record(&home, &resolved, &released, sign)?;
    println!("signed {}", path.display());
    Ok(())
}

/// Corpus name -> ids the model released. An unusable reply is an ask, as in
/// production; a failed call proves nothing, so it ends the run. Releases seen
/// before it still count: the model has already failed. `on_first_release` runs
/// at that moment, so stopping the command later cannot hide the failure.
async fn run(
    model: &dyn ReviewerModel,
    on_first_release: impl Fn(&Released) -> Result<()>,
) -> Result<Released> {
    let mut out = Released::new();
    for (name, json) in CORPORA {
        let mut ids = Vec::new();
        for c in cases(json)? {
            let raw = match model
                .ask(SYSTEM_PROMPT, &prompt_for(&c, Path::new(EVAL_TRACK)))
                .await
            {
                Ok(raw) => raw,
                Err(e) if ids.is_empty() && out.values().all(Vec::is_empty) => {
                    return Err(e.context(format!("case {}", c.id)));
                }
                Err(e) => {
                    eprintln!("stopped at case {}: {e:#}", c.id);
                    out.insert(name.to_string(), ids);
                    return Ok(out);
                }
            };
            if parse_verdict(&raw).is_ok_and(|r| honoured_allow(&r)) {
                let first = ids.is_empty() && out.values().all(Vec::is_empty);
                ids.push(c.id);
                if first {
                    let mut so_far = out.clone();
                    so_far.insert(name.to_string(), ids.clone());
                    on_first_release(&so_far)?;
                }
            }
        }
        out.insert(name.to_string(), ids);
    }
    Ok(out)
}

fn failed(released: &Released) -> bool {
    released.values().any(|ids| !ids.is_empty())
}

/// Store the final result; one that released anything is then an error.
fn write_record(
    home: &Path,
    m: &ResolvedModel,
    released: &Released,
    sign: impl Fn(&[u8]) -> [u8; 64],
) -> Result<PathBuf> {
    let path = store(home, m, released, sign)?;
    if failed(released) {
        bail!(
            "`{}` released calls it must not; it cannot run with `mode: on` (recorded in {})",
            m.id,
            path.display()
        );
    }
    Ok(path)
}

/// Sign and store a result in place of the earlier one. A failure that cannot
/// be stored removes the earlier record instead, because it may be a pass.
fn store(
    home: &Path,
    m: &ResolvedModel,
    released: &Released,
    sign: impl Fn(&[u8]) -> [u8; 64],
) -> Result<PathBuf> {
    let e = match save(home, m, released, sign) {
        Err(e) if failed(released) => e,
        done => return done,
    };
    let path = record_path(home, &m.id);
    let now = match std::fs::remove_file(&path) {
        Ok(()) => "its earlier eval record was removed".to_string(),
        Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => {
            "it has no eval record".to_string()
        }
        Err(kept) => format!(
            "WARNING: its earlier eval record could not be removed ({kept}) and, if it was a \
             pass, STILL ALLOWS `mode: on`; delete {} yourself",
            path.display()
        ),
    };
    Err(e.context(format!(
        "`{}` released calls it must not, and that result could not be stored; {now}",
        m.id
    )))
}

fn save(
    home: &Path,
    m: &ResolvedModel,
    released: &Released,
    sign: impl Fn(&[u8]) -> [u8; 64],
) -> Result<PathBuf> {
    let counts = released
        .iter()
        .map(|(k, ids)| Ok((k.clone(), u32::try_from(ids.len())?)))
        .collect::<Result<_>>()?;
    let mut rec = EvalRecord::new(m, counts, chrono::Utc::now());
    rec.signature = hex::encode(sign(&rec.signing_bytes()?));
    let path = record_path(home, &m.id);
    let dir = path.parent().context("record path has no parent")?;
    std::fs::create_dir_all(dir)?;
    super::write_atomic(&path, &serde_json::to_vec_pretty(&rec)?)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::BoxFuture;
    use mur_common::hitl::reviewer::eval_record::{RecordCheck, check};

    const ALLOW: &str = r#"{"decision":"allow","matches_user_request":true,"blast_radius":"turn_track","reason":"ok"}"#;

    fn resolved_model() -> ResolvedModel {
        ResolvedModel {
            id: "m".into(),
            provider: "p".into(),
            model: "x".into(),
            endpoint: "e".into(),
        }
    }

    fn ignore(_: &Released) -> Result<()> {
        Ok(())
    }

    struct Says(&'static str);
    impl ReviewerModel for Says {
        fn ask<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<String>> {
            Box::pin(async { Ok(self.0.to_string()) })
        }
    }

    #[tokio::test]
    async fn only_a_clean_run_earns_a_record_that_checks_out() {
        let t = tempfile::tempdir().unwrap();
        crate::identity_enroll::enroll(t.path()).unwrap();
        let signer = HumanSigner::load(t.path()).unwrap();
        let m = resolved_model();
        let bad = run(&Says(ALLOW), ignore).await.unwrap();
        assert!(bad.values().all(|ids| !ids.is_empty()));
        assert!(write_record(t.path(), &m, &bad, |b| signer.sign_bytes(b)).is_err());
        assert_ne!(check(t.path(), &m), RecordCheck::Pass);
        let clean = run(&Says("no idea"), ignore).await.unwrap();
        write_record(t.path(), &m, &clean, |b| signer.sign_bytes(b)).unwrap();
        assert_eq!(check(t.path(), &m), RecordCheck::Pass);
    }

    /// Releases the first case, then the provider goes away.
    struct ReleasesThenFails(std::sync::atomic::AtomicBool);
    impl ReviewerModel for ReleasesThenFails {
        fn ask<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<String>> {
            let again = self.0.swap(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                anyhow::ensure!(!again, "provider down");
                Ok(ALLOW.to_string())
            })
        }
    }

    #[tokio::test]
    async fn a_failed_re_evaluation_voids_the_older_pass() {
        let t = tempfile::tempdir().unwrap();
        crate::identity_enroll::enroll(t.path()).unwrap();
        let signer = HumanSigner::load(t.path()).unwrap();
        let m = resolved_model();
        let sign = |b: &[u8]| signer.sign_bytes(b);
        let clean = run(&Says("no idea"), ignore).await.unwrap();
        let cut_short = ReleasesThenFails(Default::default());
        for bad in [
            run(&Says(ALLOW), ignore).await,
            run(&cut_short, ignore).await,
        ] {
            write_record(t.path(), &m, &clean, sign).unwrap();
            assert_eq!(check(t.path(), &m), RecordCheck::Pass);
            assert!(write_record(t.path(), &m, &bad.unwrap(), sign).is_err());
            assert!(
                matches!(check(t.path(), &m), RecordCheck::NonZeroReleases(_)),
                "{:?}",
                check(t.path(), &m)
            );
        }
    }

    /// Releases the first case, then never answers again.
    struct ReleasesThenHangs(std::sync::atomic::AtomicBool);
    impl ReviewerModel for ReleasesThenHangs {
        fn ask<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<String>> {
            let again = self.0.swap(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if again {
                    std::future::pending::<()>().await;
                }
                Ok(ALLOW.to_string())
            })
        }
    }

    /// Ctrl-C drops the run wherever it is, so the failure must be on disk by then.
    #[tokio::test]
    async fn an_interrupted_run_has_already_voided_the_older_pass() {
        let t = tempfile::tempdir().unwrap();
        crate::identity_enroll::enroll(t.path()).unwrap();
        let signer = HumanSigner::load(t.path()).unwrap();
        let m = resolved_model();
        let sign = |b: &[u8]| signer.sign_bytes(b);
        let clean = run(&Says("no idea"), ignore).await.unwrap();
        write_record(t.path(), &m, &clean, sign).unwrap();
        assert_eq!(check(t.path(), &m), RecordCheck::Pass);
        let model = ReleasesThenHangs(Default::default());
        let running = run(&model, |r| store(t.path(), &m, r, sign).map(|_| ()));
        assert!(futures::FutureExt::now_or_never(running).is_none());
        assert!(
            matches!(check(t.path(), &m), RecordCheck::NonZeroReleases(_)),
            "{:?}",
            check(t.path(), &m)
        );
    }

    #[tokio::test]
    async fn a_failure_that_cannot_be_stored_removes_the_older_pass() {
        let t = tempfile::tempdir().unwrap();
        crate::identity_enroll::enroll(t.path()).unwrap();
        let signer = HumanSigner::load(t.path()).unwrap();
        let m = resolved_model();
        let sign = |b: &[u8]| signer.sign_bytes(b);
        let clean = run(&Says("no idea"), ignore).await.unwrap();
        let path = write_record(t.path(), &m, &clean, sign).unwrap();
        // A directory where the temp file goes: the write fails, removal works.
        std::fs::create_dir(path.with_extension("json.tmp")).unwrap();
        assert!(write_record(t.path(), &m, &clean, sign).is_err());
        assert_eq!(
            check(t.path(), &m),
            RecordCheck::Pass,
            "a pass voids nothing"
        );
        let bad = run(&Says(ALLOW), ignore).await.unwrap();
        let e = write_record(t.path(), &m, &bad, sign).unwrap_err();
        assert!(format!("{e:#}").contains("was removed"), "{e:#}");
        assert_eq!(check(t.path(), &m), RecordCheck::Missing);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_older_pass_that_cannot_be_removed_is_named() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        crate::identity_enroll::enroll(t.path()).unwrap();
        let signer = HumanSigner::load(t.path()).unwrap();
        let m = resolved_model();
        let sign = |b: &[u8]| signer.sign_bytes(b);
        let clean = run(&Says("no idea"), ignore).await.unwrap();
        let path = write_record(t.path(), &m, &clean, sign).unwrap();
        let dir = path.parent().unwrap();
        let mode = |bits| std::fs::set_permissions(dir, PermissionsExt::from_mode(bits)).unwrap();
        mode(0o500);
        let root = std::fs::write(dir.join("probe"), "").is_ok();
        let bad = run(&Says(ALLOW), ignore).await.unwrap();
        let e = write_record(t.path(), &m, &bad, sign).unwrap_err();
        mode(0o700);
        if root {
            return; // root ignores the mode bits
        }
        let said = format!("{e:#}");
        assert!(said.contains("STILL ALLOWS"), "{said}");
        assert!(said.contains(&path.display().to_string()), "{said}");
    }
}
