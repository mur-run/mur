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
use mur_common::secret::{SecretError, SecretRef};
use secrecy::SecretString;
use std::sync::mpsc::RecvTimeoutError;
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
    resolve_with(profile, timeout, |r| r.resolve_blocking())
}

/// [`resolve_before_seal`] with the read itself injected, so tests can drive
/// every outcome (found, absent, backend error, slow, panicking) without a
/// real keychain.
fn resolve_with<F>(
    profile: &Profile,
    timeout: Duration,
    resolve: F,
) -> anyhow::Result<Option<SecretString>>
where
    F: FnOnce(SecretRef) -> Result<SecretString, SecretError> + Send + 'static,
{
    // Same rule as the bind (and as `serve.rs`), so a bound webhook always
    // has its secret.
    if !super::listener_boot::webhook_enabled(profile) {
        return Ok(None);
    }
    let (svc, acct) = parse_ref(&profile.inner.transport.webhook.hmac_secret_ref)?;
    let keychain_ref = SecretRef::Keychain {
        service: svc.to_string(),
        account: acct.to_string(),
    };
    // Bounded, on its own thread, through the same `resolve_blocking` path the
    // user secrets in `seal.rs` take: an unauthorised keychain item raises a
    // modal prompt and blocks the read.
    //
    // On timeout the thread is left behind, still blocked in the read. That
    // is bounded by construction: this runs once per process, and every error
    // here propagates out of `prepare_and_seal` (`seal.rs`), through
    // `entrypoint` (`mod.rs`), to `main`, which exits — taking the thread
    // with it. Nothing retries in-process. Any
    // answer the keychain gives later goes to a dropped receiver and is lost,
    // so it can never let a failed start carry on.
    //
    // pre-seal leaf thread: must never spawn a child (not under Landlock; see
    // supervisor::seal).
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(resolve(keychain_ref));
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(v)) => Ok(Some(v)),
        // Absent (or a keychain this process may not use): the message the
        // post-seal read gave, naming the command that fixes it.
        Ok(Err(SecretError::KeychainNotFound { .. })) => Err(anyhow::anyhow!(
            "webhook enabled but HMAC secret missing — run `mur agent webhook secret-set {}`",
            profile.inner.name,
        )),
        Ok(Err(e)) => {
            Err(anyhow::Error::new(e).context(format!("read webhook HMAC secret {svc}:{acct}")))
        }
        Err(RecvTimeoutError::Timeout) => anyhow::bail!(
            "read webhook HMAC secret {svc}:{acct}: the keychain did not answer within {timeout:?} \
             — most likely an authorisation prompt nobody is there to click",
        ),
        // The reader died without answering (it panicked): a failed read,
        // not a slow keychain, so it must not be reported as a prompt.
        Err(RecvTimeoutError::Disconnected) => anyhow::bail!(
            "read webhook HMAC secret {svc}:{acct}: the keychain read failed without an answer"
        ),
    }
}

#[cfg(test)]
#[path = "webhook_secret_tests.rs"]
mod tests;
