//! Merge several saved storage states into one launch document (#2263).
//!
//! An agent's live browser may carry more than one saved profile. Playwright
//! takes exactly one `--storage-state` file, so the decrypted states are
//! joined here: cookies and `origins` entries are concatenated.
//!
//! Two profiles for the same host would collide — the browser keeps whichever
//! cookie it sees last, silently picking one identity. The binder refuses
//! that at bind time ([`BindPlan::Overlaps`]) from the profiles' declared
//! domains and the `state_hosts` recorded at each save (#3186); this merge
//! re-checks the same rule on the *saved* state — every cookie domain and
//! every `origins` host, parent and subdomain alike — so
//! profiles that grew a shared domain after binding (a login through one
//! identity provider, say) are all left out and reported, and the rest still
//! launch (#3208). Cookie names and paths are irrelevant to that: a `.idp.example`
//! cookie from either profile reaches the same server.
//!
//! [`BindPlan::Overlaps`]: ../../mur_core/cmd/browser/bind_plan/enum.BindPlan.html

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

/// One decrypted storage state, labelled by the profile it came from.
pub struct Part<'a> {
    pub site: &'a str,
    pub state: &'a [u8],
}

/// Two profiles that hold a session for the same host. Names only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub sites: [String; 2],
    /// A host both sessions would be sent to.
    pub host: String,
}

/// A profile kept out of the merge because of a [`Conflict`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftOut {
    pub site: String,
    /// Every host its saved state covers, as [`state_hosts`] lists them.
    pub hosts: Vec<String>,
}

/// What [`merge_states`] produced.
#[derive(Debug)]
pub struct Merged {
    /// One Playwright storage-state document, without the left-out profiles.
    pub state: Vec<u8>,
    pub conflicts: Vec<Conflict>,
    /// Every profile named in `conflicts`, once each, in the order given.
    pub left_out: Vec<LeftOut>,
}

/// One [`Part`], parsed, with the hosts its state would be sent to.
struct Parsed<'a> {
    site: &'a str,
    cookies: Vec<Value>,
    origins: Vec<Value>,
    hosts: BTreeSet<String>,
}

/// A single Playwright storage-state document holding every part's session,
/// except those of profiles in conflict: each of them is left out, so no
/// identity is picked silently, and the rest still launch (#3208). With every
/// profile in conflict the document is empty. A single part is returned as it
/// was saved, byte for byte.
pub fn merge_states(parts: &[Part<'_>]) -> Result<Merged> {
    match parts {
        [] => bail!("no browser profile state to merge"),
        [one] => {
            return Ok(Merged {
                state: one.state.to_vec(),
                conflicts: Vec::new(),
                left_out: Vec::new(),
            });
        }
        _ => {}
    }
    let mut parsed: Vec<Parsed<'_>> = Vec::new();
    for part in parts {
        let value: Value = serde_json::from_slice(part.state).map_err(|e| {
            anyhow::anyhow!(
                "browser profile {:?}: storage state is not valid JSON: {e}",
                part.site
            )
        })?;
        let obj = value.as_object().ok_or_else(|| {
            anyhow::anyhow!(
                "browser profile {:?}: storage state must be a JSON object",
                part.site
            )
        })?;
        let cookies = array(obj, "cookies", part.site)?.clone();
        let origins = array(obj, "origins", part.site)?.clone();
        let hosts = claimed_hosts(&cookies, &origins);
        parsed.push(Parsed {
            site: part.site,
            cookies,
            origins,
            hosts,
        });
    }
    // A host of one part that is, or is under, a host of another is the
    // collision the bind-time check exists to prevent.
    let mut conflicts = Vec::new();
    for (i, mine) in parsed.iter().enumerate() {
        for theirs in &parsed[..i] {
            if let Some(shared) = mine
                .hosts
                .iter()
                .find(|m| theirs.hosts.iter().any(|t| within(m, t) || within(t, m)))
            {
                conflicts.push(Conflict {
                    sites: [theirs.site.to_owned(), mine.site.to_owned()],
                    host: shared.clone(),
                });
            }
        }
    }
    let mut cookies: Vec<Value> = Vec::new();
    let mut origins: Vec<Value> = Vec::new();
    let mut left_out = Vec::new();
    for part in parsed {
        if conflicts
            .iter()
            .any(|c| c.sites.iter().any(|s| s == part.site))
        {
            left_out.push(LeftOut {
                site: part.site.to_owned(),
                hosts: part.hosts.into_iter().collect(),
            });
        } else {
            cookies.extend(part.cookies);
            origins.extend(part.origins);
        }
    }
    let state = serde_json::to_vec(&json!({ "cookies": cookies, "origins": origins }))?;
    Ok(Merged {
        state,
        conflicts,
        left_out,
    })
}

/// The hosts a saved state would be sent to — every cookie domain and
/// `origins` host, names only. [`merge_states`] claims exactly these, and
/// `meta.yaml` records them so the binder can apply the same rule (#3186).
pub fn state_hosts(state: &[u8]) -> Result<Vec<String>> {
    let value: Value = serde_json::from_slice(state)
        .map_err(|e| anyhow::anyhow!("browser storage state is not valid JSON: {e}"))?;
    let list = |field| {
        value
            .get(field)
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice)
    };
    Ok(claimed_hosts(list("cookies"), list("origins"))
        .into_iter()
        .collect())
}

fn claimed_hosts(cookies: &[Value], origins: &[Value]) -> BTreeSet<String> {
    let mut hosts: BTreeSet<String> = cookies
        .iter()
        .map(|c| norm_domain(&str_field(c, "domain")))
        .chain(origins.iter().map(|o| origin_host(&str_field(o, "origin"))))
        .collect();
    hosts.remove("");
    hosts
}

pub(crate) fn array<'v>(
    obj: &'v Map<String, Value>,
    field: &str,
    site: &str,
) -> Result<&'v Vec<Value>> {
    obj.get(field).and_then(Value::as_array).ok_or_else(|| {
        anyhow::anyhow!(
            "browser profile {site:?}: storage state must contain an array field {field:?}"
        )
    })
}

/// Cookie domain as the browser matches it: no leading dot, lower-case.
pub(crate) fn norm_domain(domain: &str) -> String {
    domain.trim_start_matches('.').to_ascii_lowercase()
}

/// Host of a storage-state `origin` (`https://chat.x.example:8443` →
/// `chat.x.example`). An origin that is not a URL is kept as written. A
/// bracketed IPv6 literal keeps its address (`http://[::1]:3000` → `::1`);
/// splitting on the first `:` used to cut it to `[` (#2360).
pub(crate) fn origin_host(origin: &str) -> String {
    let rest = origin.split_once("://").map_or(origin, |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    if let Some(v6) = host.strip_prefix('[') {
        return v6.split(']').next().unwrap_or(v6).to_ascii_lowercase();
    }
    norm_domain(host.split(':').next().unwrap_or(host))
}

/// `a` is `b` or a subdomain of it — the same rule the binder applies to
/// declared domains (`mur_core::cmd::browser::live_entry::within`).
pub(crate) fn within(a: &str, b: &str) -> bool {
    a == b || a.strip_suffix(b).is_some_and(|p| p.ends_with('.'))
}

pub(crate) fn str_field(v: &Value, field: &str) -> String {
    v.get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(cookies: &[(&str, &str)], origins: &[(&str, &[(&str, &str)])]) -> Vec<u8> {
        let cookies: Vec<Value> = cookies
            .iter()
            .map(|(name, domain)| {
                json!({ "name": name, "value": "v", "domain": domain, "path": "/" })
            })
            .collect();
        let origins: Vec<Value> = origins
            .iter()
            .map(|(origin, items)| {
                let items: Vec<Value> = items
                    .iter()
                    .map(|(n, v)| json!({ "name": n, "value": v }))
                    .collect();
                json!({ "origin": origin, "localStorage": items })
            })
            .collect();
        serde_json::to_vec(&json!({ "cookies": cookies, "origins": origins })).unwrap()
    }

    fn parts<'a>(v: &'a [(&'a str, Vec<u8>)]) -> Vec<Part<'a>> {
        v.iter().map(|(site, state)| Part { site, state }).collect()
    }

    /// Both parts are left out, for a host containing `host`.
    fn assert_conflict(v: &[(&str, Vec<u8>)], host: &str) {
        let out = merge_states(&parts(v)).unwrap();
        let [c] = out.conflicts.as_slice() else {
            panic!("{:?}", out.conflicts);
        };
        assert_eq!(c.sites, [v[0].0, v[1].0]);
        assert!(c.host.contains(host), "{c:?}");
        let sites: Vec<&str> = out.left_out.iter().map(|l| l.site.as_str()).collect();
        assert_eq!(sites, [v[0].0, v[1].0]);
        assert_eq!(out.state, state(&[], &[]), "no login is picked silently");
    }

    #[test]
    fn a_single_part_is_returned_verbatim() {
        let a = state(&[("sid", ".a.example")], &[]);
        let v = vec![("a", a.clone())];
        let out = merge_states(&parts(&v)).unwrap();
        assert_eq!(out.state, a);
        assert!(out.conflicts.is_empty() && out.left_out.is_empty());
    }

    #[test]
    fn disjoint_profiles_keep_every_cookie_and_origin() {
        let a = state(
            &[("sid", ".a.example")],
            &[("https://a.example", &[("token", "1")])],
        );
        let b = state(
            &[("sess", "b.example"), ("pref", "cdn.b.example")],
            &[("https://b.example", &[("jwt", "2")])],
        );
        let v = vec![("a", a), ("b", b)];
        let out: Value = serde_json::from_slice(&merge_states(&parts(&v)).unwrap().state).unwrap();
        let cookies = out["cookies"].as_array().unwrap();
        assert_eq!(cookies.len(), 3);
        let origins = out["origins"].as_array().unwrap();
        assert_eq!(origins.len(), 2, "{origins:?}");
        assert_eq!(origins[0]["origin"], "https://a.example");
        assert_eq!(origins[1]["origin"], "https://b.example");
    }

    #[test]
    fn the_same_cookie_from_two_profiles_leaves_out_both() {
        let a = state(&[("sid", ".shared.example")], &[]);
        let b = state(&[("sid", "shared.example")], &[]);
        let v = vec![("one", a), ("two", b)];
        assert_conflict(&v, "shared.example");
    }

    #[test]
    fn different_cookies_on_a_shared_domain_conflict() {
        // Two sites that both log in through one identity provider: the
        // cookie names differ, so a duplicate-identity check passes, but the
        // browser would send both to `idp.example` and pick one login.
        let a = state(&[("sid", "a.example"), ("idp_a", ".idp.example")], &[]);
        let b = state(
            &[("sess", "b.example"), ("idp_b", "login.idp.example")],
            &[],
        );
        let v = vec![("a", a), ("b", b)];
        assert_conflict(&v, "idp.example");
    }

    #[test]
    fn a_cookie_on_a_parent_domain_of_the_other_profile_conflicts() {
        let a = state(&[("sid", ".corp.example")], &[]);
        let b = state(&[("jwt", "chat.corp.example")], &[]);
        let v = vec![("one", a), ("two", b)];
        assert_conflict(&v, "corp.example");
    }

    #[test]
    fn a_shared_origin_local_storage_conflicts_and_is_not_folded() {
        // Disjoint cookies, but both profiles hold localStorage for one
        // origin: that is session state too (JWTs live there), and keeping
        // only the first silently drops the other login.
        let a = state(
            &[("sid", "a.example")],
            &[("https://x.example", &[("k", "first")])],
        );
        let b = state(
            &[("sess", "b.example")],
            &[("https://x.example", &[("k", "second")])],
        );
        let v = vec![("a", a), ("b", b)];
        assert_conflict(&v, "x.example");
    }

    #[test]
    fn only_the_profiles_in_a_conflict_are_left_out() {
        let v = vec![
            ("a", state(&[("s", "a.example"), ("i", "idp.example")], &[])),
            ("c", state(&[("s", "c.example")], &[])),
            ("b", state(&[("s", "b.example"), ("j", "idp.example")], &[])),
        ];
        let out = merge_states(&parts(&v)).unwrap();
        assert_eq!(out.state, state(&[("s", "c.example")], &[]));
        assert_eq!(out.conflicts.len(), 1);
        assert_eq!(out.conflicts[0].sites, ["a", "b"]);
        assert_eq!(out.left_out[0].hosts, ["a.example", "idp.example"]);
    }

    #[test]
    fn a_profile_in_two_conflicts_is_left_out_once() {
        let v = vec![
            ("a", state(&[("s", "one.example")], &[])),
            (
                "b",
                state(&[("s", "one.example"), ("t", "two.example")], &[]),
            ),
            ("c", state(&[("t", "two.example")], &[])),
        ];
        let out = merge_states(&parts(&v)).unwrap();
        assert_eq!(out.conflicts.len(), 2, "{:?}", out.conflicts);
        assert_eq!(out.left_out.len(), 3, "{:?}", out.left_out);
    }

    #[test]
    fn origin_host_strips_scheme_port_and_dot() {
        assert_eq!(origin_host("https://Chat.X.example:8443"), "chat.x.example");
        assert_eq!(origin_host("http://x.example/"), "x.example");
        assert_eq!(norm_domain(".X.example"), "x.example");
    }

    #[test]
    fn origin_host_keeps_a_bracketed_ipv6_address() {
        assert_eq!(origin_host("http://[::1]:3000"), "::1");
        assert_eq!(origin_host("https://[2001:DB8::1]/x"), "2001:db8::1");
    }

    #[test]
    fn a_malformed_part_names_its_profile() {
        let v = vec![("good", state(&[], &[])), ("bad", b"{}".to_vec())];
        let err = merge_states(&parts(&v)).unwrap_err().to_string();
        assert!(err.contains("\"bad\"") && err.contains("cookies"), "{err}");
    }

    #[test]
    fn nothing_to_merge_is_an_error() {
        assert!(merge_states(&[]).is_err());
    }
}
