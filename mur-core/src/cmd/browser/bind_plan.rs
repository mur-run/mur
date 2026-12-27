//! Whether a saved `mur browser auth` profile may be attached to an agent's
//! live `browser` entry (#2199). Pure: no filesystem, no writes. Both
//! `mur browser status` (warnings) and the binder (PR 3) decide from here, so
//! what status flags and what the binder refuses cannot drift apart.
//!
//! Binding only rewrites `--profile` in the launch argv, never the network
//! policy, so the plan must prove the entry's existing policy already reaches
//! every profile domain. Coverage uses [`host_allowed`], the matcher the
//! egress proxy enforces with — not the two-way overlap the profile
//! recommender uses.
//!
//! One entry may carry several profiles (#2263): their storage states are
//! merged at launch, so a new profile is only added **alongside** the bound
//! ones when no cookie domain is shared — otherwise the merge would silently
//! pick one identity, and the plan is [`BindPlan::Overlaps`] instead.

use mur_browser::auth::ProfileMeta;
use mur_common::agent::{McpNetMode, McpServerEntry};
use mur_common::net::host_allowed;

use super::live_entry::{attached_profiles, norm, within};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BindPlan {
    /// Every profile domain is reachable under the entry's policy. Safe to
    /// write. `alongside` are the profiles already bound that stay; with
    /// `replace`, `replaces` names the ones dropped: those sharing a domain
    /// with `site`, and those whose metadata cannot be read (#2493).
    Bind {
        alongside: Vec<String>,
        replaces: Vec<String>,
    },
    /// A bound profile shares a domain with `site`; adding would merge two
    /// identities for the same host. Never written without `--replace`.
    Overlaps { with: String, domains: Vec<String> },
    /// `Restricted` entry; some profile domains fail `host_allowed`. Never written.
    NeedsHosts {
        current: Vec<String>,
        missing: Vec<String>,
    },
    /// `BroadAudited` entry; some profile domains are in `deny_hosts`. Never written.
    Denied { hosts: Vec<String> },
    /// `network` is `None`, `Inherit`, or `Off`: no host scope to check against.
    NotHostScoped { mode: Option<McpNetMode> },
    /// The agent has no live browser entry.
    NoLiveEntry,
}

/// The hosts a profile is for: its `allow_domains`, or its login URL's host
/// when it has none (the default `mur browser auth` applies). `None` when the
/// metadata names no host at all — such a profile cannot be checked, so it
/// must never reach [`plan_bind`].
pub(crate) fn profile_domains(meta: &ProfileMeta) -> Option<Vec<String>> {
    let domains = if meta.allow_domains.is_empty() {
        vec![url::Url::parse(&meta.url).ok()?.host_str()?.to_owned()]
    } else {
        meta.allow_domains.clone()
    };
    let domains: Vec<String> = domains.iter().map(|d| norm(d)).collect();
    (!domains.is_empty()).then_some(domains)
}

/// What a saved profile's metadata says about its hosts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ProfileHosts {
    /// [`profile_domains`]: what the entry's policy must reach.
    pub declared: Vec<String>,
    /// Hosts of the saved state, as the launch merge claims them (#3186).
    /// For overlap only: a parent-domain cookie must not widen the required
    /// allowlist. Empty for a profile saved before they were recorded.
    pub saved: Vec<String>,
}

impl From<Vec<String>> for ProfileHosts {
    fn from(declared: Vec<String>) -> Self {
        Self {
            declared,
            saved: Vec::new(),
        }
    }
}

/// [`ProfileHosts`] of one `meta.yaml`; `None` as for [`profile_domains`].
pub(crate) fn profile_hosts(meta: &ProfileMeta) -> Option<ProfileHosts> {
    Some(ProfileHosts {
        declared: profile_domains(meta)?,
        saved: meta.state_hosts.iter().map(|h| norm(h)).collect(),
    })
}

/// Every host the overlap rule compares for one profile.
pub(super) fn claims(declared: &[String], saved: &[String]) -> Vec<String> {
    let mut all = declared.to_vec();
    for host in saved {
        if !all.contains(host) {
            all.push(host.clone());
        }
    }
    all
}

/// The first two of `sites` that one live session cannot hold together, by
/// the rule [`plan_bind`] applies, with the hosts they share (#3186). A
/// profile whose metadata cannot be read is skipped: `/browser live` may name
/// one before it is saved.
pub(crate) fn conflicting_pair(
    sites: &[String],
    mut hosts: impl FnMut(&str) -> Option<ProfileHosts>,
) -> Option<(String, String, Vec<String>)> {
    let mut seen: Vec<(&String, Vec<String>)> = Vec::new();
    for site in sites {
        let Some(h) = hosts(site) else { continue };
        let mine = claims(&h.declared, &h.saved);
        for (other, theirs) in &seen {
            let shared = overlap(&mine, theirs);
            if !shared.is_empty() {
                return Some(((*other).clone(), site.clone(), shared));
            }
        }
        seen.push((site, mine));
    }
    None
}

/// The hosts of each saved profile, looked up by name by the caller (the
/// planner is pure): the ones already bound to an entry, and the one being
/// added. A profile whose metadata cannot be read maps to `None`: a bound one
/// cannot be checked for overlap, so adding alongside it is refused with
/// `--replace` as the way out.
pub(crate) type BoundDomains<'a> = dyn Fn(&str) -> Option<ProfileHosts> + 'a;

/// Plan attaching profile `site` (whose hosts are `domains`, from
/// [`profile_domains`]) to `entry`. `entry` is the agent's live entry, or
/// `None` when it has none. `bound` resolves the domains of profiles the
/// entry already carries; `replace` drops the ones `site` overlaps instead
/// of refusing, and keeps the rest.
pub(crate) fn plan_bind(
    entry: Option<&McpServerEntry>,
    site: &str,
    domains: &[String],
    bound: &BoundDomains<'_>,
    replace: bool,
) -> BindPlan {
    plan_bind_for(entry, site, domains, &[], bound, replace)
}

/// [`plan_bind`], where the session must also reach `reach` (a browser
/// request's host, #2360 D1). Those hosts are checked against the entry's
/// policy like the profile's domains, but never against the bound profiles
/// for overlap, so `Overlaps { domains }` stays the profile's own hosts.
pub(crate) fn plan_bind_for(
    entry: Option<&McpServerEntry>,
    site: &str,
    domains: &[String],
    reach: &[String],
    bound: &BoundDomains<'_>,
    replace: bool,
) -> BindPlan {
    let Some(entry) = entry else {
        return BindPlan::NoLiveEntry;
    };
    // The added profile's saved hosts count for overlap, never for coverage.
    let mine = claims(domains, &bound(site).unwrap_or_default().saved);
    let bind = |entry: &McpServerEntry| bind(entry, site, domains, &mine, bound, replace);
    // The policy has to hold for the session that results, not just for the
    // profile being added (#2263): a retained profile whose hosts the entry
    // no longer covers would otherwise ride along unreachable. A profile
    // `--replace` drops is not retained, so it is not checked. Unreadable
    // metadata contributes nothing here; `bind` treats it as an overlap.
    let mut checked = domains.to_vec();
    for other in attached_profiles(entry) {
        if other == site {
            continue;
        }
        if let Some(theirs) = bound(other)
            && !(replace && shares(&mine, Some(&theirs)))
        {
            checked.extend(theirs.declared);
        }
    }
    checked.sort();
    checked.dedup();
    for h in reach.iter().map(|h| norm(h)) {
        if !checked.contains(&h) {
            checked.push(h);
        }
    }
    let network = entry.network.as_ref();
    match network.map(|n| n.mode) {
        Some(McpNetMode::Restricted) => {
            let allow = &network.expect("mode came from it").allow_hosts;
            let missing: Vec<String> = checked
                .iter()
                .filter(|d| !host_allowed(d, allow))
                .cloned()
                .collect();
            if missing.is_empty() {
                bind(entry)
            } else {
                BindPlan::NeedsHosts {
                    current: allow.clone(),
                    missing,
                }
            }
        }
        Some(McpNetMode::BroadAudited) => {
            let deny = &network.expect("mode came from it").deny_hosts;
            let hosts: Vec<String> = checked
                .iter()
                .filter(|d| host_allowed(d, deny))
                .cloned()
                .collect();
            if hosts.is_empty() {
                bind(entry)
            } else {
                BindPlan::Denied { hosts }
            }
        }
        mode @ (None | Some(McpNetMode::Inherit) | Some(McpNetMode::Off)) => {
            BindPlan::NotHostScoped { mode }
        }
    }
}

/// Whether `entry` reaches `host` on its own, for a request that needs no
/// login (#2360 D7). Nothing is attached, so bound profiles are not checked.
pub(crate) fn plan_reach(entry: Option<&McpServerEntry>, host: &str) -> BindPlan {
    plan_bind_for(
        entry,
        "",
        &[],
        &[host.to_owned()],
        &|_: &str| Some(ProfileHosts::default()),
        false,
    )
}

fn bind(
    entry: &McpServerEntry,
    site: &str,
    domains: &[String],
    mine: &[String],
    bound: &BoundDomains<'_>,
    replace: bool,
) -> BindPlan {
    let others: Vec<String> = attached_profiles(entry)
        .into_iter()
        .filter(|old| *old != site)
        .map(str::to_owned)
        .collect();
    if replace {
        // Drop what the overlap rule below would refuse, and nothing else:
        // a disjoint profile merges cleanly, so it stays (#2493).
        let (replaces, alongside) = others
            .into_iter()
            .partition(|other| shares(mine, bound(other).as_ref()));
        return BindPlan::Bind {
            alongside,
            replaces,
        };
    }
    for other in &others {
        let shared = match bound(other) {
            // Unreadable metadata: treat as overlapping everything, since
            // nothing proves the two logins are for different hosts.
            None => domains.to_vec(),
            Some(theirs) => overlap(mine, &claims(&theirs.declared, &theirs.saved)),
        };
        if !shared.is_empty() {
            return BindPlan::Overlaps {
                with: other.clone(),
                domains: shared,
            };
        }
    }
    BindPlan::Bind {
        alongside: others,
        replaces: Vec::new(),
    }
}

/// Whether a profile claiming `mine` cannot be merged with a bound one whose
/// hosts are `theirs`. `None` is unreadable metadata, which counts as
/// overlapping: nothing proves the two logins are for different hosts.
fn shares(mine: &[String], theirs: Option<&ProfileHosts>) -> bool {
    theirs.is_none_or(|t| !overlap(mine, &claims(&t.declared, &t.saved)).is_empty())
}

/// Domains of `a` that a cookie for some domain of `b` would also be sent to
/// (either is the other or a subdomain of it): `deepseek.com` and
/// `chat.deepseek.com` overlap; `deepseek.com` and `gitea.example` do not.
pub(super) fn overlap(a: &[String], b: &[String]) -> Vec<String> {
    a.iter()
        .filter(|x| b.iter().any(|y| within(x, y) || within(y, x)))
        .cloned()
        .collect()
}

/// One-line reason a plan is not `Bind`, for status warnings. `None` for `Bind`.
pub(crate) fn warning(plan: &BindPlan) -> Option<String> {
    match plan {
        BindPlan::Bind { .. } => None,
        BindPlan::Overlaps { with, domains } => Some(format!(
            "shares {} with bound profile {with:?}",
            domains.join(", ")
        )),
        BindPlan::NeedsHosts { missing, .. } => {
            Some(format!("allow_hosts lacks {}", missing.join(", ")))
        }
        BindPlan::Denied { hosts } => Some(format!("deny_hosts blocks {}", hosts.join(", "))),
        BindPlan::NotHostScoped { mode } => Some(format!(
            "network mode {} is not host-scoped",
            mode.map_or("unset".into(), |m| format!("{m:?}").to_ascii_lowercase())
        )),
        BindPlan::NoLiveEntry => Some("no live browser entry".into()),
    }
}

#[cfg(test)]
#[path = "bind_plan_tests.rs"]
mod tests;
