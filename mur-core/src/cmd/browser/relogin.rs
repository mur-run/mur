//! Whether replacing a saved login would break an agent that launches with
//! it (#3186). Asked with the captured state in hand and before it is saved:
//! once saved, it is what the next launch merges, whatever the binder says.

use std::path::Path;

use anyhow::{Result, bail};

use super::bind::bound_domains;
use super::bind_plan::{claims, overlap};
use super::live_entry::attached_profiles;
use super::request_card::live_entries;

/// Profiles an agent's entry loses as part of this login, so a conflict with
/// them does not count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Drops {
    pub agent: String,
    /// `None` is `--bind <agent> --replace`: whichever ones conflict.
    pub profiles: Option<Vec<String>>,
}

impl Drops {
    fn covers(&self, agent: &str, profile: &str) -> bool {
        self.agent == agent
            && self
                .profiles
                .as_ref()
                .is_none_or(|p| p.iter().any(|x| x == profile))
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
        for other in attached.into_iter().filter(|o| *o != profile) {
            if drops.is_some_and(|d| d.covers(&agent, other)) {
                continue;
            }
            let Some(theirs) = hosts(other) else { continue };
            let shared = overlap(&mine, &claims(&theirs.declared, &theirs.saved));
            if !shared.is_empty() {
                bail!(
                    "the new login for {profile:?} holds a session for {}, and so does \
                     {other:?}, which {agent} launches with too — one live session cannot \
                     hold two logins for the same host, so {agent}'s browser would not \
                     start. The new login was not saved and the old one is unchanged. \
                     Drop one of the two from {agent} (`/browser live <hosts> --profile \
                     <keep>` in its murmur conversation), then log in again",
                    shared.join(", ")
                );
            }
        }
    }
    Ok(())
}
