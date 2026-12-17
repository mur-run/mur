//! The agent's TCP (Noise) and webhook listeners, bound BEFORE the seal (#2890).
//!
//! With `network.outbound.mode: restricted` the Linux Landlock seal handles
//! every `AccessNet` right but grants only `ConnectTcp`, so a `bind` after the
//! seal fails with `Permission denied (os error 13)`. Binding here, while the
//! process is still unconfined, needs no new grant and leaves the seal as
//! strict as before; the seal does not revoke an already-bound socket. A bind
//! that fails here fails the start, loudly, instead of a `ready` agent with no
//! listener. This is the TCP counterpart of the unix socket's
//! [`super::socket_boot`] (#2422).

use crate::profile::Profile;

/// Listeners bound before the seal, served after it.
#[derive(Default)]
pub(super) struct PreBoundListeners {
    /// The Noise-XK TCP listener, when `transport.tcp` is enabled.
    pub(super) tcp: Option<std::net::TcpListener>,
    /// The C5 webhook listener, when `transport.webhook` is enabled.
    pub(super) webhook: Option<std::net::TcpListener>,
}

/// Whether the profile asks for a TCP transport listener.
pub(super) fn tcp_enabled(profile: &Profile) -> bool {
    let t = &profile.inner.transport.tcp;
    t.enabled && !t.bind.is_empty()
}

/// Whether the profile asks for a webhook listener.
pub(super) fn webhook_enabled(profile: &Profile) -> bool {
    let w = &profile.inner.transport.webhook;
    w.enabled && !w.bind.is_empty()
}

/// Bind a listener the runtime can adopt: non-blocking, as
/// `tokio::net::TcpListener::from_std` requires.
pub(crate) fn bind_std(addr: &str) -> std::io::Result<std::net::TcpListener> {
    let listener = std::net::TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Bind every listener the profile enables. Nothing enabled → nothing bound.
pub(super) fn bind_before_seal(profile: &Profile) -> anyhow::Result<PreBoundListeners> {
    let mut bound = PreBoundListeners::default();
    if tcp_enabled(profile) {
        // The entitlement gate runs first, so a misconfigured port keeps its
        // own error rather than reading as a failed bind.
        if let Err(e) = super::validate_tcp_entitlement(&profile.inner) {
            anyhow::bail!("TCP transport misconfigured: {e}");
        }
        let addr = &profile.inner.transport.tcp.bind;
        bound.tcp = Some(bind_std(addr).map_err(|e| {
            anyhow::anyhow!(
                "cannot bind the agent's TCP listener at {addr} (transport.tcp.bind): {e}"
            )
        })?);
    }
    if webhook_enabled(profile) {
        let cfg = &profile.inner.transport.webhook;
        let addr = format!("{}:{}", cfg.bind, cfg.port);
        bound.webhook = Some(bind_std(&addr).map_err(|e| {
            anyhow::anyhow!(
                "cannot bind the agent's webhook listener at {addr} (transport.webhook): {e}"
            )
        })?);
    }
    Ok(bound)
}

#[cfg(test)]
#[path = "listener_boot_tests.rs"]
mod tests;
