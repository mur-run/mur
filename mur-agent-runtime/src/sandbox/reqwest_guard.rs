//! Outbound HTTP host enforcement.
//!
//! - [`policy`]: [`HostGuard`], the DNS-resolver guard, and the URL / SSRF
//!   screens it is built from.
//! - [`client`]: [`GuardedHttpClient`], the client that cannot be used
//!   unguarded.
//! - [`redact`]: wording for a failed request, without the URL's secrets.
//! - [`reply`]: reading a reply that may repeat those secrets.
//! - [`refused`]: wording for a redirect that was not followed.

mod client;
mod policy;
mod redact;
mod refused;
mod reply;

pub use client::{GuardedHttpClient, may_follow, same_origin_redirect_policy};
pub(crate) use policy::screened_socket_addrs;
pub use policy::{HostGuard, check_request_url, host_allowed, host_matches_pattern};
pub use redact::{error_body, error_with_origin, url_origin};
pub use refused::refused_redirect;
pub use reply::{error_reply, json_reply};
