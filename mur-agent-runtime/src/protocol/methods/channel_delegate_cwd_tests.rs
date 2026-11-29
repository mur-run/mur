//! Edge shapes of `context.cwd` at the `channel/delegate` seam: paths that
//! look entitled before resolution but are not after it, and inputs that
//! carry no directory at all. Split from `channel_delegate_tests.rs` to keep
//! it under the 800-line limit.

use super::*;

/// A tempdir canonicalized, with an entitled `repo` and an `outside` sibling
/// no grant covers.
fn layout() -> (
    TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let tmp = TempDir::new().unwrap();
    let home = mur_track::turn::canonicalize(tmp.path()).unwrap();
    let repo = home.join("repo");
    let outside = home.join("outside");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    (tmp, home, repo, outside)
}

/// Lexically under the grant, but `..` climbs out of it: the check runs on
/// the resolved path, not the string.
#[tokio::test]
async fn an_absolute_cwd_that_climbs_out_with_dotdot_is_refused() {
    let (_tmp, home, repo, _outside) = layout();
    let climbing = repo.join("..").join("outside");

    assert_refused(
        &climbing.to_string_lossy(),
        &home,
        vec![repo.to_string_lossy().into_owned()],
        "dotdot",
    )
    .await;
}

#[tokio::test]
async fn a_cwd_that_does_not_exist_is_refused() {
    let (_tmp, home, repo, _outside) = layout();
    let gone = repo.join("does-not-exist");

    assert_refused(
        &gone.to_string_lossy(),
        &home,
        vec![repo.to_string_lossy().into_owned()],
        "missing",
    )
    .await;
}

/// A link inside the grant whose target is not: entitlement is judged on
/// the target.
#[cfg(unix)]
#[tokio::test]
async fn a_symlink_in_the_grant_pointing_outside_is_refused() {
    let (_tmp, home, repo, outside) = layout();
    let link = repo.join("escape");
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    assert_refused(
        &link.to_string_lossy(),
        &home,
        vec![repo.to_string_lossy().into_owned()],
        "symlink-outside",
    )
    .await;
}

/// A link inside the grant to a file inside the grant: entitled, but still
/// nothing a turn can run in.
#[cfg(unix)]
#[tokio::test]
async fn a_symlink_to_a_file_is_refused() {
    let (_tmp, home, repo, _outside) = layout();
    let file = repo.join("a.txt");
    std::fs::write(&file, "a\n").unwrap();
    let link = repo.join("to-file");
    std::os::unix::fs::symlink(&file, &link).unwrap();

    assert_refused(
        &link.to_string_lossy(),
        &home,
        vec![repo.to_string_lossy().into_owned()],
        "symlink-file",
    )
    .await;
}

/// `context.cwd: ""` names no directory, so it is treated as absent: no
/// refusal note with an empty path in it.
#[tokio::test]
async fn an_empty_cwd_is_treated_as_absent() {
    let (_tmp, home, repo, _outside) = layout();
    let cwd = crate::tools::fs_policy::SessionCwd::new(home.clone());
    let runner = TaskRunner::new_stub_echo()
        .with_session_cwd(cwd.clone(), vec![repo.to_string_lossy().into_owned()]);
    let handler = delegate_handler(runner, &home);

    let out = handler
        .handle(
            Some(delegate_params("t-empty", Some(""))),
            &RequestContext::none(),
        )
        .await
        .unwrap();

    assert_eq!(cwd.for_turn("t-empty"), home);
    let text = reply_text_from(&out);
    assert!(!text.contains("[cwd]"), "empty is not refused: {text}");
}
