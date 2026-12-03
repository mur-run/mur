//! Agent Shared Area §4/§7: the `ask` pre-send path check.

use super::*;
use precheck::{MAX_CANDIDATES, MAX_NAMED, extract_paths};

fn mur_home(w: &World) -> PathBuf {
    std::fs::canonicalize(w.home()).unwrap()
}

fn file_in(root: &Path, rel: &str) -> PathBuf {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, "x").unwrap();
    p
}

#[test]
fn extracts_absolute_and_tilde_paths_only() {
    let q = "see /srv/a/b.md, `~/notes/x.txt`, (/etc/hosts). Not and/or, not rel/path, \
             not https://example.com/p, again /srv/a/b.md.";
    assert_eq!(
        extract_paths(q),
        vec!["/srv/a/b.md", "~/notes/x.txt", "/etc/hosts"]
    );
    assert!(extract_paths("no paths here").is_empty());
}

#[test]
fn extraction_is_bounded() {
    let q: String = (0..100).map(|i| format!("/p/{i} ")).collect();
    assert_eq!(extract_paths(&q).len(), MAX_CANDIDATES);
}

/// The asker's private artifacts are unreadable to the recipient: reject,
/// post nothing, and name the asker's shared dir.
/// Unix-only: `extract_paths` recognises `/` and `~/` paths, so a Windows
/// `C:\...` temp path is never a candidate and the check has nothing to judge.
#[cfg(unix)]
#[tokio::test]
async fn a_private_path_is_rejected_with_the_shared_path_suggested() {
    let w = World::new();
    let home = mur_home(&w);
    let private = file_in(&home, "artifacts/pm/report.md");
    let err = w
        .tool(&["*"])
        .execute(json!({
            "to": "tech-writer",
            "question": format!("review {}", private.display()),
        }))
        .await
        .unwrap_err();
    let ToolError::InvalidInput(msg) = &err else {
        panic!("{err:?}")
    };
    assert!(msg.contains("not sent"), "{msg}");
    assert!(msg.contains(&private.display().to_string()), "{msg}");
    let shared = mur_common::paths::agent_shared_dir(w.home(), "pm");
    assert!(msg.contains(&shared.display().to_string()), "{msg}");
    assert!(
        !w.home().join("agents/pm").join(ASK_CHANNEL_FILE).exists(),
        "nothing may be posted"
    );
}

/// A path under the shared area is readable by every agent: sent unchanged.
#[test]
fn a_shared_path_passes_without_warning() {
    let w = World::new();
    let home = mur_home(&w);
    let shared = file_in(&home, "shared/pm/run1/report.md");
    let warnings = precheck::precheck(
        w.home(),
        "pm",
        "tech-writer",
        &format!("review {}", shared.display()),
    )
    .expect("a shared path must not block the ask");
    assert!(warnings.is_empty(), "{warnings:?}");
}

/// A path that does not exist is warned about, never a block.
#[test]
fn a_nonexistent_path_warns_but_is_sent() {
    let w = World::new();
    let warnings = precheck::precheck(
        w.home(),
        "pm",
        "tech-writer",
        "does /no/such/file.md still exist?",
    )
    .expect("an unresolvable path must not block the ask");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("/no/such/file.md"), "{warnings:?}");
    assert!(warnings[0].contains("does not exist"), "{warnings:?}");
}

/// An unloadable recipient policy is "unknown", never "denied".
/// Unix-only: `extract_paths` recognises `/` and `~/` paths, so a Windows
/// `C:\...` temp path is never a candidate and the check has nothing to judge.
#[cfg(unix)]
#[test]
fn an_unloadable_recipient_policy_warns_but_is_sent() {
    let w = World::new();
    let home = mur_home(&w);
    let private = file_in(&home, "artifacts/pm/report.md");
    std::fs::remove_file(w.home().join("agents/tech-writer/profile.yaml")).unwrap();
    let warnings = precheck::precheck(
        w.home(),
        "pm",
        "tech-writer",
        &format!("review {}", private.display()),
    )
    .expect("unknown must not block");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

/// The check never copies: the file stays where it was and nothing appears
/// in the shared area.
#[test]
fn rejecting_a_path_copies_nothing() {
    let w = World::new();
    let home = mur_home(&w);
    let private = file_in(&home, "artifacts/pm/report.md");
    let _ = precheck::precheck(
        w.home(),
        "pm",
        "tech-writer",
        &private.display().to_string(),
    );
    assert!(private.exists());
    assert!(!home.join("shared").exists(), "no auto-publish");
}

/// Unix-only: `extract_paths` recognises `/` and `~/` paths, so a Windows
/// `C:\...` temp path is never a candidate and the check has nothing to judge.
#[cfg(unix)]
#[test]
fn many_refused_paths_are_summarised() {
    let w = World::new();
    let home = mur_home(&w);
    let q: String = (0..MAX_NAMED + 3)
        .map(|i| {
            format!(
                "{} ",
                file_in(&home, &format!("artifacts/pm/f{i}")).display()
            )
        })
        .collect();
    let msg = precheck::precheck(w.home(), "pm", "tech-writer", &q).unwrap_err();
    assert!(msg.contains("and 3 more"), "{msg}");
}
