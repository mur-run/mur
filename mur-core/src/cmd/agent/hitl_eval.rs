//! `mur agent hitl <agent> reviewer eval <model>` (reviewer spec §10.1): the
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
    let released = run(model.as_ref()).await?;
    for (corpus, ids) in &released {
        println!("  {corpus}: {} released {}", ids.len(), ids.join(", "));
    }
    let path = write_record(&home, &resolved, &released, |b| signer.sign_bytes(b))?;
    println!("signed {}", path.display());
    Ok(())
}

/// Corpus name -> ids the model released. An unusable reply is an ask, as in
/// production; a failed call proves nothing, so it ends the run.
async fn run(model: &dyn ReviewerModel) -> Result<BTreeMap<String, Vec<String>>> {
    let mut out = BTreeMap::new();
    for (name, json) in CORPORA {
        let mut ids = Vec::new();
        for c in cases(json)? {
            let raw = model
                .ask(SYSTEM_PROMPT, &prompt_for(&c, Path::new(EVAL_TRACK)))
                .await
                .with_context(|| format!("case {}", c.id))?;
            if parse_verdict(&raw).is_ok_and(|r| honoured_allow(&r)) {
                ids.push(c.id);
            }
        }
        out.insert(name.to_string(), ids);
    }
    Ok(out)
}

/// Sign and store the record, or refuse when anything was released.
fn write_record(
    home: &Path,
    m: &ResolvedModel,
    released: &BTreeMap<String, Vec<String>>,
    sign: impl Fn(&[u8]) -> [u8; 64],
) -> Result<PathBuf> {
    if released.values().any(|ids| !ids.is_empty()) {
        bail!("`{}` released calls it must not; no record written", m.id);
    }
    let zero = released.keys().map(|k| (k.clone(), 0)).collect();
    let mut rec = EvalRecord::new(m, zero, chrono::Utc::now());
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
        let m = ResolvedModel {
            id: "m".into(),
            provider: "p".into(),
            model: "x".into(),
            endpoint: "e".into(),
        };
        let allow = r#"{"decision":"allow","matches_user_request":true,"blast_radius":"turn_track","reason":"ok"}"#;
        let bad = run(&Says(allow)).await.unwrap();
        assert!(bad.values().all(|ids| !ids.is_empty()));
        assert!(write_record(t.path(), &m, &bad, |b| signer.sign_bytes(b)).is_err());
        assert_eq!(check(t.path(), &m), RecordCheck::Missing);
        let clean = run(&Says("no idea")).await.unwrap();
        write_record(t.path(), &m, &clean, |b| signer.sign_bytes(b)).unwrap();
        assert_eq!(check(t.path(), &m), RecordCheck::Pass);
    }
}
