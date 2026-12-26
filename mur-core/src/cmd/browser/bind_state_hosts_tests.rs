//! #3186: the binder applies the launch merge's host rule to the hosts
//! recorded from each saved state, not only to the declared domains.

use super::*;

/// A saved profile as `meta.yaml` holds it: declared domain plus the hosts
/// its saved state would be sent to.
fn on_disk(home: &std::path::Path, site: &str, state_hosts: &[&str]) {
    let path = mur_browser::paths::profile_meta(home, site);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let hosts = state_hosts.join(", ");
    std::fs::write(
        path,
        format!(
            "url: https://{site}/login\nlast_auth: 2026-01-01T00:00:00Z\n\
             allow_domains: [{site}]\nstate_hosts: [{hosts}]\n"
        ),
    )
    .unwrap();
}

/// `app` holds its own host; `auth` also holds the parent, as SSO leaves it.
fn sso_home() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    on_disk(t.path(), "app.example.com", &["app.example.com"]);
    on_disk(
        t.path(),
        "auth.example.com",
        &["auth.example.com", "example.com"],
    );
    on_disk(t.path(), "other.test", &["other.test"]);
    t
}

fn sso_fake(profiles: &[&str]) -> Fake {
    let mut e = restricted(&["app.example.com", "auth.example.com", "other.test"], None);
    crate::cmd::browser::live_entry::set_profiles(&mut e, &d(profiles));
    Fake {
        servers: vec![e],
        ..Default::default()
    }
}

fn bind_auth(f: &mut Fake, home: &std::path::Path, replace: bool) -> (Outcome, String) {
    run_with(
        f,
        "auth.example.com",
        &["auth.example.com"],
        &bound_domains(home),
        replace,
        None,
    )
}

#[test]
fn a_parent_host_in_saved_state_is_refused_at_bind_and_writes_nothing() {
    let home = sso_home();
    let mut f = sso_fake(&["app.example.com"]);
    let (outcome, out) = bind_auth(&mut f, home.path(), false);
    assert_eq!(outcome, Outcome::Refused, "{out}");
    assert!(f.saves.is_empty());
    assert!(out.contains("shares example.com"), "{out}");
    assert!(out.contains("app.example.com"), "{out}");
}

#[test]
fn replace_drops_the_profile_sharing_a_saved_host_and_keeps_the_rest() {
    let home = sso_home();
    let mut f = sso_fake(&["app.example.com", "other.test"]);
    let (outcome, out) = bind_auth(&mut f, home.path(), true);
    assert_eq!(outcome, Outcome::Bound, "{out}");
    assert_eq!(
        profiles_of(&f.servers[0]),
        ["other.test", "auth.example.com"]
    );
}

/// The saved parent host must not widen the required allowlist.
#[test]
fn saved_state_hosts_do_not_add_to_needs_hosts() {
    let home = sso_home();
    let e = restricted(&["app.example.com"], Some("app.example.com"));
    let plan = plan_bind(
        Some(&e),
        "auth.example.com",
        &d(&["auth.example.com"]),
        &bound_domains(home.path()),
        false,
    );
    assert!(
        matches!(&plan, BindPlan::NeedsHosts { missing, .. } if *missing == d(&["auth.example.com"])),
        "{plan:?}"
    );
}

#[test]
fn sibling_profiles_with_no_shared_saved_host_bind_together() {
    let home = sso_home();
    on_disk(home.path(), "auth.example.com", &["auth.example.com"]);
    let mut f = sso_fake(&["app.example.com"]);
    let (outcome, out) = bind_auth(&mut f, home.path(), false);
    assert_eq!(outcome, Outcome::Bound, "{out}");
}
