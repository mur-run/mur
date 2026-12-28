//! The HITL approval token — what makes an in-chat `allow` a human's.
//!
//! `tool/hitl_respond` arrives on the agent's own unix socket, and the agent —
//! plus every process it spawns — can dial that socket too. A deny is harmless
//! from anyone; an `allow: true` is honoured only with a proof made from this
//! token (`crate::owner_call`).
//!
//! The token itself is never sent. A client finds an agent's socket in a file
//! the agent can write, so anything a client sends may reach the agent; and
//! one token serves the whole home, so an agent that had it could approve for
//! every agent it can reach.
//!
//! The token lives in `<mur_home>/secrets/` ([`FILE_NAME`]). `secrets/` is
//! denied read AND write to every sealed agent (`mur-agent-runtime`,
//! `sandbox/launch_chain.rs`, `protects_credential`), so the Hub and
//! `mur agent cli` can read it and the agent cannot. The runtime reads it
//! before it seals itself, the same way it resolves provider credentials.
//!
//! One value for the whole home, created on first use and never rotated
//! automatically: a sealed agent cannot learn it, and an agent whose sandbox is
//! not enforcing has every allow refused anyway, token or not. To rotate it,
//! delete the file and restart the agents.
//!
//! [`FILE_NAME`] changed once, which replaced every home's token: a runtime
//! that starts makes a new one and deletes [`RETIRED_FILE_NAME`]. One still
//! running from before holds the retired token, so the dialer sends it nothing
//! that needs the new one (`build::APPROVAL_TOKEN_V2_MIN_PROTO`).

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

/// Directory under the MUR home that sealed agents can neither read nor write.
pub const SECRETS_DIR: &str = "secrets";
/// File name of the token inside [`SECRETS_DIR`].
pub const FILE_NAME: &str = "hitl-approval-token-v2";
/// The token file of earlier versions. Never read, only deleted.
pub const RETIRED_FILE_NAME: &str = "hitl-approval-token";
/// Random bytes in a token. Stored hex-encoded, so the file holds twice this.
const TOKEN_BYTES: usize = 32;

/// Where the token lives for this MUR home.
pub fn path(mur_home: &Path) -> PathBuf {
    mur_home.join(SECRETS_DIR).join(FILE_NAME)
}

/// Read the token, or `Ok(None)` when nothing has created it yet.
///
/// Errors when the file exists but cannot be read, or holds something that is
/// not a token. An empty or short value is never accepted: an empty token would
/// match an empty param, which is the same as having no check at all.
///
/// Private to this crate on purpose: a client never needs the token itself,
/// only a proof made with it (`owner_call`), so none can send it anywhere.
pub(crate) fn read(mur_home: &Path) -> io::Result<Option<String>> {
    let p = path(mur_home);
    match std::fs::read_to_string(&p) {
        Ok(s) => parse(&s, &p).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Read the token, creating it first if it does not exist yet.
///
/// Creation writes a private temp file in `secrets/` and renames it into place
/// without overwriting, so a reader never sees a half-written token and two
/// processes racing to create it both end up holding the winner's value.
pub fn load_or_create(mur_home: &Path) -> io::Result<String> {
    let token = load_or_create_current(mur_home)?;
    // Best effort: nothing accepts the retired token, so a file that cannot
    // be deleted must not stop the agent from taking approvals.
    let retired = mur_home.join(SECRETS_DIR).join(RETIRED_FILE_NAME);
    if let Err(e) = std::fs::remove_file(&retired)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(error = %e, "could not delete the retired approval token");
    }
    Ok(token)
}

fn load_or_create_current(mur_home: &Path) -> io::Result<String> {
    if let Some(t) = read(mur_home)? {
        return Ok(t);
    }
    let dir = mur_home.join(SECRETS_DIR);
    create_private_dir(&dir)?;
    let token = generate();
    // `NamedTempFile` is created 0600 on unix.
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    tmp.write_all(token.as_bytes())?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(path(mur_home)) {
        Ok(_) => Ok(token),
        // Someone else created it between our read and our rename: theirs wins.
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => read(mur_home)?
            .ok_or_else(|| io::Error::other("approval token vanished while being created")),
        Err(e) => Err(e.error),
    }
}

fn generate() -> String {
    use rand_core::RngCore;
    let mut bytes = [0u8; TOKEN_BYTES];
    rand_core::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn parse(raw: &str, p: &Path) -> io::Result<String> {
    let t = raw.trim();
    if t.len() == TOKEN_BYTES * 2 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(t.to_string())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is not a valid approval token; delete it and restart the agents to make a new one",
                p.display()
            ),
        ))
    }
}

/// Create `dir` (and missing parents) readable by the owner only. The mode
/// rule for everything under [`SECRETS_DIR`].
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        // Applies only to directories this call creates; an existing
        // `secrets/` keeps the mode the user gave it.
        b.mode(0o700);
    }
    b.create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_once_then_returns_the_same_token() {
        let home = tempfile::tempdir().unwrap();
        assert!(read(home.path()).unwrap().is_none());
        let a = load_or_create(home.path()).unwrap();
        assert_eq!(a.len(), TOKEN_BYTES * 2);
        assert_eq!(load_or_create(home.path()).unwrap(), a);
        assert_eq!(read(home.path()).unwrap().as_deref(), Some(a.as_str()));
    }

    #[test]
    fn a_retired_token_is_replaced_and_deleted() {
        let home = tempfile::tempdir().unwrap();
        let old = "ab".repeat(TOKEN_BYTES);
        let retired = home.path().join(SECRETS_DIR).join(RETIRED_FILE_NAME);
        std::fs::create_dir_all(retired.parent().unwrap()).unwrap();
        std::fs::write(&retired, &old).unwrap();
        assert!(read(home.path()).unwrap().is_none(), "never read");
        let new = load_or_create(home.path()).unwrap();
        assert_ne!(new, old);
        assert!(!retired.exists());
        assert_eq!(load_or_create(home.path()).unwrap(), new, "replaced once");
    }

    #[test]
    fn two_homes_get_different_tokens() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        assert_ne!(
            load_or_create(a.path()).unwrap(),
            load_or_create(b.path()).unwrap()
        );
    }

    #[test]
    fn racing_creators_agree_on_one_token() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path().to_path_buf();
        let got: Vec<String> = (0..8)
            .map(|_| {
                let h = h.clone();
                std::thread::spawn(move || load_or_create(&h).unwrap())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|j| j.join().unwrap())
            .collect();
        assert!(got.iter().all(|t| t == &got[0]), "{got:?}");
        assert_eq!(read(&h).unwrap().as_ref(), Some(&got[0]));
    }

    #[test]
    fn a_malformed_file_is_an_error_not_a_token() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(SECRETS_DIR)).unwrap();
        for bad in ["", "   \n", "short", &"z".repeat(TOKEN_BYTES * 2)] {
            std::fs::write(path(home.path()), bad).unwrap();
            let e = read(home.path()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{bad:?}");
            // And it is never silently replaced.
            assert!(load_or_create(home.path()).is_err(), "{bad:?}");
            assert_eq!(std::fs::read_to_string(path(home.path())).unwrap(), bad);
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_token_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        load_or_create(home.path()).unwrap();
        let mode = std::fs::metadata(path(home.path()))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }

    #[test]
    fn signing_an_answer_does_not_create_the_token() {
        use crate::owner_call::{PARAM, attach_answer};
        let home = tempfile::tempdir().unwrap();
        let bare = serde_json::json!({ "hitl_id": "h", "allow": true });
        let mut allow = bare.clone();
        let method = crate::hitl::TOOL_HITL_RESPOND_METHOD;
        attach_answer(&mut allow, home.path(), "a", method).unwrap();
        assert!(allow.get(PARAM).is_none());
        // Creating it is the runtime's job, before it seals itself.
        assert!(!path(home.path()).exists());
    }
}
