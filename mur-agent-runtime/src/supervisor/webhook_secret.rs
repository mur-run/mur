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
use secrecy::{ExposeSecret, SecretString};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

/// `SecretRef` schemes `hmac_secret_ref` may use (#2927). `cmd:` is not one:
/// the read runs on a pre-seal leaf thread that must never spawn a child.
const SCHEMES: [&str; 3] = ["env:", "file:", "keychain:"];

/// Parse `hmac_secret_ref`. `env:` / `file:` / `keychain:` are `SecretRef`
/// strings, as every other secret in MUR; anything else is the original
/// `service:account` keychain form, so existing profiles read unchanged.
pub(super) fn parse_ref(secret_ref: &str) -> anyhow::Result<SecretRef> {
    if secret_ref.starts_with("cmd:") {
        anyhow::bail!(
            "transport.webhook.hmac_secret_ref cannot be a `cmd:` ref: the webhook secret is \
             read before the sandbox seal, where no child process may be spawned"
        );
    }
    if SCHEMES.iter().any(|s| secret_ref.starts_with(s)) {
        return secret_ref.parse().map_err(|e: SecretError| {
            anyhow::anyhow!("transport.webhook.hmac_secret_ref `{secret_ref}`: {e}")
        });
    }
    let (service, account) = secret_ref.split_once(':').ok_or_else(|| {
        anyhow::anyhow!(
            "transport.webhook.hmac_secret_ref must be `service:account`, `env:VAR`, \
             `file:/path` or `keychain:service/account`, got `{secret_ref}`",
        )
    })?;
    Ok(SecretRef::Keychain {
        service: service.to_string(),
        account: account.to_string(),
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
    // Errors quote the ref as configured: the operator's own words, and never
    // a `cmd:` line (rejected above), so nothing inline can leak.
    let shown = &profile.inner.transport.webhook.hmac_secret_ref;
    let secret_ref = parse_ref(shown)?;
    // Bounded, on its own thread, through the same `resolve_blocking` path the
    // user secrets in `seal.rs` take: an unauthorised keychain item raises a
    // modal prompt and blocks the read. `env:` / `file:` answer at once.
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
        let _ = tx.send(resolve(secret_ref));
    });
    match rx.recv_timeout(timeout) {
        // An empty key makes every HMAC computable by anyone: a set-but-empty
        // `env:` var or a blank `file:` must not start an open webhook. The
        // message names the ref only, never the value.
        Ok(Ok(v)) if v.expose_secret().trim().is_empty() => anyhow::bail!(
            "read webhook HMAC secret {shown}: the secret is empty — refusing to start a webhook \
             anyone could sign for",
        ),
        Ok(Ok(v)) => Ok(Some(v)),
        // Absent (or a keychain this process may not use): the message the
        // post-seal read gave, naming the command that fixes it.
        Ok(Err(SecretError::KeychainNotFound { .. })) => Err(anyhow::anyhow!(
            "webhook enabled but HMAC secret missing — run `mur agent webhook secret-set {}`",
            profile.inner.name,
        )),
        // Anything else — a backend error, an unset `env:` var, an unreadable
        // `file:` — is reported as itself: `secret-set` writes the keychain,
        // so it is not the fix for these.
        Ok(Err(e)) => Err(report(e, shown)),
        Err(RecvTimeoutError::Timeout) => anyhow::bail!(
            "read webhook HMAC secret {shown}: the keychain did not answer within {timeout:?} \
             — most likely an authorisation prompt nobody is there to click",
        ),
        // The reader died without answering (it panicked): a failed read,
        // not a slow keychain, so it must not be reported as a prompt.
        Err(RecvTimeoutError::Disconnected) => anyhow::bail!(
            "read webhook HMAC secret {shown}: the keychain read failed without an answer"
        ),
    }
}

/// Wrap a read error under the ref as configured. A `file:` path is
/// shell-expanded before it is read, so `FileRead` / `FileMode` /
/// `AgeDecrypt` can carry the EXPANDED path — and `file:/x/${HOOK_KEY}` would
/// put the variable's value into the error chain. Those are rebuilt from the
/// error kind alone and not chained; the rest carry no path and stay chained
/// so callers can still match the `SecretError`.
fn report(e: SecretError, shown: &str) -> anyhow::Error {
    let kind = match &e {
        SecretError::FileRead { source, .. } => {
            format!("cannot read the file ({})", source.kind())
        }
        SecretError::FileMode(_) => "the file's mode is not 0600".to_string(),
        SecretError::AgeDecrypt(_) => "the file could not be decrypted".to_string(),
        SecretError::AgeIdentityRead { source, .. } => {
            format!("cannot read the age identity file ({})", source.kind())
        }
        _ => return anyhow::Error::new(e).context(format!("read webhook HMAC secret {shown}")),
    };
    anyhow::anyhow!("read webhook HMAC secret {shown}: {kind}")
}

#[cfg(test)]
#[path = "webhook_secret_tests.rs"]
mod tests;
