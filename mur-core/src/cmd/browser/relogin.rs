//! Whether replacing a saved login would break an agent that launches with
//! it (#3186). Asked with the captured state in hand and before it is saved:
//! once saved, it is what the next launch merges, whatever the binder says.

use std::path::Path;

use anyhow::{Result, bail};
use mur_common::agent::McpServerEntry;

use super::bind::bound_domains;
use super::bind_plan::{BindPlan, ProfileHosts, claims, overlap, plan_bind, warning};
use super::live_entry::attached_profiles;
use super::request_card::live_entries;

/// The write that follows this login and takes conflicting profiles off an
/// agent's entry. A conflict with a profile it drops does not count, but only
/// when that write would go through: the login is saved first, so a refused
/// write would leave the new login next to the profile it conflicts with.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Drops {
    /// `--bind <agent> --replace`: whichever ones the binder would drop.
    /// `domains` are the hosts the profile is about to be saved with.
    Rebind { agent: String, domains: Vec<String> },
    /// A request card: the profiles it named. Its answer writes only if the
    /// agent's MCP servers are still `snapshot`.
    Card {
        agent: String,
        profiles: Vec<String>,
        snapshot: Vec<McpServerEntry>,
    },
}

impl Drops {
    fn agent(&self) -> &str {
        match self {
            Drops::Rebind { agent, .. } | Drops::Card { agent, .. } => agent,
        }
    }

    /// The profiles that write would take off `entry` once `site` is saved
    /// holding a session for `mine`, or why it would not happen.
    fn dropped(
        &self,
        home: &Path,
        site: &str,
        mine: &[String],
        entry: &McpServerEntry,
    ) -> Result<Vec<String>, String> {
        match self {
            Drops::Rebind { domains, .. } => {
                // `site` as the binder will read it back after the save.
                let on_disk = bound_domains(home);
                let bound = |name: &str| {
                    if name == site {
                        Some(ProfileHosts {
                            declared: domains.clone(),
                            saved: mine.to_vec(),
                        })
                    } else {
                        on_disk(name)
                    }
                };
                match plan_bind(Some(entry), site, domains, &bound, true) {
                    BindPlan::Bind { replaces, .. } => Ok(replaces),
                    refused => Err(warning(&refused).unwrap_or_default()),
                }
            }
            Drops::Card {
                agent,
                profiles,
                snapshot,
            } => match crate::cmd::agent::load_profile_at(home, agent) {
                Ok((_, p)) if p.mcp_servers == *snapshot => Ok(profiles.clone()),
                Ok(_) => Err("its MCP servers changed during the login".into()),
                Err(e) => Err(format!("its profile cannot be read: {e:#}")),
            },
        }
    }
}

/// Refuse `state` as the new login of `profile` if some agent launches with
/// `profile` next to another one holding a session for the same host. Every
/// agent is checked, not only the one asking: the saved login is shared.
/// Profiles whose metadata cannot be read are skipped, as they are flagged
/// by `mur browser status` and no worse off for this login.
pub(crate) fn check(home: &Path, profile: &str, state: &[u8], drops: Option<&Drops>) -> Result<()> {
    let mine = mur_browser::merge::state_hosts(state)?;
    let hosts = bound_domains(home);
    for (agent, entry) in live_entries(home) {
        let attached = attached_profiles(&entry);
        if !attached.contains(&profile) {
            continue;
        }
        let dropped = drops
            .filter(|d| d.agent() == agent)
            .map(|d| d.dropped(home, profile, &mine, &entry));
        for other in attached.into_iter().filter(|o| *o != profile) {
            if let Some(Ok(names)) = &dropped
                && names.iter().any(|n| n == other)
            {
                continue;
            }
            let Some(theirs) = hosts(other) else { continue };
            let shared = overlap(&mine, &claims(&theirs.declared, &theirs.saved));
            if !shared.is_empty() {
                let kept = match &dropped {
                    Some(Err(why)) => {
                        format!(" --replace could not drop {other:?} from {agent}: {why}.")
                    }
                    _ => String::new(),
                };
                bail!(
                    "the new login for {profile:?} holds a session for {}, and so does \
                     {other:?}, which {agent} launches with too — one live session cannot \
                     hold two logins for the same host, so {agent}'s browser would not \
                     start. The new login was not saved and the old one is unchanged.{kept} \
                     Drop one of the two from {agent} (`/browser live <hosts> --profile \
                     <keep>` in its murmur conversation), then log in again",
                    shared.join(", ")
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "relogin_tests.rs"]
mod tests;
