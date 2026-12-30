//! `mur model role`: which registry model a feature uses.

use std::path::Path;

use clap::Subcommand;
use mur_agent_runtime::llm::local_media::{LocalMediaError, LocalMediaModel};
use mur_common::model::{MEDIA_ROLE, ModelRegistry, RoleEntry, TRIAGE_ROLE};

use crate::conversations::backend::factory::UnsupportedProvider;
use crate::executor::triage_model::TriageModel;

#[derive(Subcommand, Debug)]
pub enum RoleSubCmd {
    /// Assign a model to a role.
    Set {
        /// Role name. `media`: co-watching, screen explanation and video
        /// analysis; needs a model that runs on this machine and accepts
        /// pictures. `triage`: the check before a fleet dispatches a task.
        role: String,
        /// Primary model ID from the registry.
        model: String,
        /// Fallback model ID, used when the primary is not in the registry.
        #[arg(long)]
        fallback: Option<String>,
        /// Daily cost budget in USD.
        #[arg(long)]
        budget: Option<f64>,
        /// `triage` only: refuse a model that does not run on this machine.
        /// `media` always does.
        #[arg(long)]
        privacy_local_only: bool,
        /// Routing policy: auto, prefer-local, force-local, or
        /// force-frontier:<model-id>.
        #[arg(long)]
        route_policy: Option<String>,
        /// `media` only: do not ask the model about a test picture first. That
        /// it runs on this machine is checked anyway.
        #[arg(long)]
        no_check: bool,
    },
    /// List configured roles.
    List,
}

pub(crate) async fn cmd_role(
    sub: RoleSubCmd,
    reg: &ModelRegistry,
    path: &Path,
) -> anyhow::Result<()> {
    match sub {
        RoleSubCmd::Set {
            role,
            model,
            fallback,
            budget,
            privacy_local_only,
            route_policy,
            no_check,
        } => {
            let entry = RoleEntry {
                primary: model.clone(),
                fallback,
                cost_budget_per_day_usd: budget,
                privacy_local_only,
                route_policy: route_policy
                    .as_deref()
                    .map(super::model::parse_route_policy)
                    .transpose()?,
            };
            for warning in set_role(path, &role, entry, !no_check).await? {
                eprintln!("warning: {warning}");
            }
            println!("Role {role} → {model}");
            if let Some(ref p) = route_policy {
                println!("  route policy: {p}");
            }
        }
        RoleSubCmd::List => {
            if reg.roles.is_empty() {
                println!("(no roles configured)");
                return Ok(());
            }
            println!("{:<15} {:<25} {:<25}", "ROLE", "PRIMARY", "FALLBACK");
            for (name, entry) in &reg.roles {
                println!(
                    "{:<15} {:<25} {:<25}",
                    name,
                    entry.primary,
                    entry.fallback.as_deref().unwrap_or("-"),
                );
            }
        }
    }
    Ok(())
}

/// Save `entry` as `role` in the registry at `path`. A role naming an unknown
/// model is refused, and so is a `media` or `triage` model that cannot do that
/// job. Where the model must run on this machine, the server is asked too,
/// because the entry does not show that Ollama runs the model in its cloud.
/// `ask` = also show the `media` models a picture, which loads them.
///
/// Returns what the user should know although the role was saved.
pub async fn set_role(
    path: &Path,
    role: &str,
    entry: RoleEntry,
    ask: bool,
) -> anyhow::Result<Vec<String>> {
    let reg = ModelRegistry::load_from(path)?;
    known(&reg, &entry)?;
    let mut warnings = Vec::new();
    match role {
        MEDIA_ROLE => {
            let must_answer = ask.then_some(&entry.primary);
            let models = check_local(path, &reg, &entry, must_answer, &mut warnings).await?;
            for (id, model) in models.into_iter().filter(|_| ask) {
                eprintln!("Asking `{id}` about a test picture. The first time can take a minute.");
                model.check_vision().await.map_err(|e| match e {
                    // Most servers refuse a picture their model cannot read.
                    LocalMediaError::Failed { .. } => anyhow::anyhow!(
                        "{e}\nThe model may not accept pictures. Choose another one, or save \
                         this one without the test: add --no-check"
                    ),
                    e => e.into(),
                })?;
            }
        }
        TRIAGE_ROLE if entry.privacy_local_only => {
            check_local(path, &reg, &entry, None, &mut warnings).await?;
        }
        TRIAGE_ROLE => {
            for id in ids(&entry) {
                let Err(e) = TriageModel::from_entry(&reg.models[id]) else {
                    continue;
                };
                anyhow::ensure!(
                    !e.is::<UnsupportedProvider>(),
                    "model `{id}` cannot be used for triage: {:#}",
                    e.root_cause()
                );
                // Only a warning: the key may be readable where the fleet runs.
                warnings.push(format!("this model cannot be used from here: {e:#}"));
            }
        }
        _ if entry.privacy_local_only => warnings.push(format!(
            "--privacy-local-only has no effect on `{role}`; only `{TRIAGE_ROLE}` uses it"
        )),
        _ => {}
    }
    ModelRegistry::update(path, |fresh| {
        // The test above can take a minute; the model may be gone by now, or
        // no longer be the one that was tested.
        known(fresh, &entry)?;
        for id in ids(&entry) {
            anyhow::ensure!(
                fresh.models[id] == reg.models[id],
                "model `{id}` was changed in the registry meanwhile. Run the command again"
            );
        }
        fresh.roles.insert(role.to_owned(), entry);
        Ok(())
    })?;
    Ok(warnings)
}

/// Refuse the role unless its models run on this machine. Returns those whose
/// server answered. One that is down is only a warning, because it is checked
/// again before it is sent anything; `must_answer` is not let off.
async fn check_local<'a>(
    path: &Path,
    reg: &ModelRegistry,
    entry: &'a RoleEntry,
    must_answer: Option<&String>,
    warnings: &mut Vec<String>,
) -> anyhow::Result<Vec<(&'a String, LocalMediaModel)>> {
    let mur_home = path.parent().unwrap_or(Path::new("."));
    let mut answered = Vec::new();
    for id in ids(entry) {
        let model = LocalMediaModel::from_entry(id, &reg.models[id], mur_home)?;
        match model.check().await {
            Err(e @ LocalMediaError::Unreachable { .. }) if must_answer != Some(id) => {
                warnings.push(format!("`{id}` was not checked: {e}"));
            }
            checked => {
                checked?;
                answered.push((id, model));
            }
        }
    }
    Ok(answered)
}

fn ids(entry: &RoleEntry) -> impl Iterator<Item = &String> {
    std::iter::once(&entry.primary).chain(&entry.fallback)
}

fn known(reg: &ModelRegistry, entry: &RoleEntry) -> anyhow::Result<()> {
    for id in ids(entry) {
        anyhow::ensure!(
            reg.models.contains_key(id),
            "model `{id}` is not in the registry. `mur model list` shows the ids you can use"
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "model_role_tests.rs"]
mod tests;
