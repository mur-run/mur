//! Boot-time construction of the layer-3 intent checker
//! (`profile.yaml hitl.intent_check`).

use std::path::Path;
use std::sync::Arc;

use crate::hitl::intent::IntentChecker;
use crate::profile::Profile;

/// The checker this profile asks for, or `None` when it asks for none or the
/// named model cannot be built. A build failure is a warning, not a boot
/// failure: without the checker the gate decides on the static tier, which
/// is exactly what it did before layer 3 existed — never less strict.
pub(crate) async fn intent_checker(
    profile: &Profile,
    mur_home: &Path,
    telemetry: Option<tokio::sync::mpsc::Sender<crate::telemetry_writer::Event>>,
) -> Option<Arc<IntentChecker>> {
    let cfg = profile.inner.hitl.intent_check.as_ref()?;
    match build(cfg, profile, mur_home).await {
        Ok((client, provider)) => {
            tracing::info!(model_ref = %cfg.model_ref, "hitl intent check on (raise-only)");
            Some(Arc::new(
                IntentChecker::new(client, cfg.timeout()).with_telemetry(telemetry, provider),
            ))
        }
        Err(e) => {
            tracing::warn!(
                model_ref = %cfg.model_ref,
                error = %format!("{e:#}"),
                "hitl intent check NOT active: model did not build; static tiers only"
            );
            None
        }
    }
}

/// The checker's client and its provider name.
async fn build(
    cfg: &mur_common::hitl::intent::IntentCheckConfig,
    profile: &Profile,
    mur_home: &Path,
) -> anyhow::Result<(Arc<dyn crate::llm::LlmClient>, String)> {
    let reg = mur_common::model::ModelRegistry::load_from(
        &mur_common::model::ModelRegistry::default_path()?,
    )?;
    let entry = reg
        .models
        .get(&cfg.model_ref)
        .ok_or_else(|| anyhow::anyhow!("model_ref {:?} not in registry", cfg.model_ref))?;
    let client =
        crate::llm::client_builder::build_client_from_entry(entry, profile, mur_home).await?;
    // Keyed so its usage is priced under the checker's own `models.yaml`
    // entry, never the main model's (#2083).
    Ok((
        crate::llm::keyed::KeyedLlmClient::wrap(client, &cfg.model_ref),
        entry.provider.clone(),
    ))
}
