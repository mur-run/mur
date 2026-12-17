//! The webhook's HMAC secret, read BEFORE the seal (#2930).
//!
//! Every other keychain read the runtime makes happens pre-seal, because the
//! keychain is not reachable once the sandbox closes (#866, #858). The webhook
//! secret was the one exception: #2913 moved its listener's bind pre-seal but
//! left the secret read in `serve.rs`, after the seal. This reads it here and
//! hands the value to `serve.rs`, which only builds the webhook state from it.
//!
//! The error messages are the ones `serve.rs` used, so a misconfigured or
//! missing secret reads exactly as before; it just fails earlier.

use crate::profile::Profile;
use secrecy::SecretString;
use std::time::Duration;

/// Split `hmac_secret_ref` into the keychain `(service, account)` pair.
pub(super) fn parse_ref(secret_ref: &str) -> anyhow::Result<(&str, &str)> {
    secret_ref.split_once(':').ok_or_else(|| {
        anyhow::anyhow!(
            "transport.webhook.hmac_secret_ref must be `service:account`, got `{secret_ref}`",
        )
    })
}

/// Read the webhook HMAC secret, when the webhook is enabled. `None` when it
/// is not. A missing secret, a backend error, or a keychain that does not
/// answer within `timeout` fails the start: the webhook cannot run without
/// it, and a start that waits forever on a prompt nobody clicks is worse.
pub(super) fn resolve_before_seal(
    profile: &Profile,
    timeout: Duration,
) -> anyhow::Result<Option<SecretString>> {
    // Same rule as the bind, so a bound webhook always has its secret.
    if !super::listener_boot::webhook_enabled(profile) {
        return Ok(None);
    }
    let (svc, acct) = parse_ref(&profile.inner.transport.webhook.hmac_secret_ref)?;
    let r = mur_common::secret::SecretRef::Keychain {
        service: svc.to_string(),
        account: acct.to_string(),
    };
    // Bounded, on its own thread, through the same `resolve_blocking` path the
    // user secrets in `seal.rs` take: an unauthorised keychain item raises a
    // modal prompt and blocks the read.
    // pre-seal leaf thread: must never spawn a child (not under Landlock; see
    // supervisor::seal).
    let (tx, rx) = std::sync::mpsc::channel();
    let probe = r.clone();
    std::thread::spawn(move || {
        let _ = tx.send(probe.resolve_blocking());
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(v)) => Ok(Some(v)),
        // Absent (or a keychain this process may not use): the message the
        // post-seal read gave, naming the command that fixes it.
        Ok(Err(mur_common::secret::SecretError::KeychainNotFound { .. })) => Err(anyhow::anyhow!(
            "webhook enabled but HMAC secret missing — run `mur agent webhook secret-set {}`",
            profile.inner.name,
        )),
        Ok(Err(e)) => {
            Err(anyhow::Error::new(e).context(format!("read webhook HMAC secret {svc}:{acct}")))
        }
        Err(_) => anyhow::bail!(
            "read webhook HMAC secret {svc}:{acct}: the keychain did not answer within {}s \
             — most likely an authorisation prompt nobody is there to click",
            timeout.as_secs(),
        ),
    }
}

#[cfg(test)]
#[path = "webhook_secret_tests.rs"]
mod tests;
