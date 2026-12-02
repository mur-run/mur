//! The v2 owner proof: an HMAC under the home's approval token over the
//! target agent, the method, the exact params, and a fresh stamp (#2498).
//!
//! Wire form, carried in [`super::PARAM`]:
//!
//! ```text
//! v2.<issued_at unix secs>.<nonce, 32 hex>.<mac, 64 hex>
//! mac = HMAC-SHA256(token, DOMAIN || lp(agent) || lp(method)
//!                          || issued_at (u64 BE) || nonce || lp(canonical(params)))
//! ```
//!
//! `lp` is a u64 big-endian length prefix. `params` are the call's params with
//! the proof itself removed, encoded by [`canonical`]: compact JSON with every
//! object's keys sorted, so the sender and the runtime agree on the bytes
//! whatever map order either side's `serde_json` keeps.

use hmac::{Hmac, Mac};
use rand_core::RngCore;
use serde_json::Value;
use sha2::Sha256;
use subtle::ConstantTimeEq;

/// Domain separator. Versioned, so a v1 proof (agent and method only) can
/// never be read as a v2 one.
const DOMAIN: &[u8] = b"mur-owner-call-v2\0";

/// Leading tag of the wire form.
const VERSION_TAG: &str = "v2";

/// How long after it was made a proof is accepted. Sender and runtime share
/// one machine and one clock, so this only has to cover the dial itself.
pub const WINDOW_SECS: u64 = 60;

/// How far ahead of the runtime's clock a stamp may be. Same clock, so this
/// is only rounding at a second boundary.
pub const FUTURE_SKEW_SECS: u64 = 5;

const NONCE_LEN: usize = 16;

/// When a proof was made, and the nonce that makes it one of a kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Stamp {
    pub issued_at: u64,
    pub nonce: [u8; NONCE_LEN],
}

impl Stamp {
    /// A stamp for now, with a random nonce.
    pub fn fresh() -> Self {
        let mut nonce = [0u8; NONCE_LEN];
        rand_core::OsRng.fill_bytes(&mut nonce);
        Self {
            issued_at: now_secs(),
            nonce,
        }
    }
}

/// Why a presented proof was not accepted. The `Display` text goes back to
/// the caller, so it names the fix and never echoes the proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Not a proof of any version.
    Malformed,
    /// A v1 proof, from a `mur` or Hub older than this runtime.
    Outdated,
    /// Older than the window, or from the future.
    Stale,
    /// Made for another agent, method, params, or MUR home.
    Mismatch,
    /// Already used once.
    Replayed,
    /// The runtime has no approval token to check against.
    NoToken,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Malformed => "the owner proof is malformed",
            Self::Outdated => {
                "the owner proof is the old v1 format; update the Hub and the `mur` CLI \
                 to the version this agent runs"
            }
            Self::Stale => "the owner proof has expired; send the call again",
            Self::Mismatch => "the owner proof does not match this call or this MUR home",
            Self::Replayed => "the owner proof was already used; send the call again",
            Self::NoToken => {
                "the agent could not load the approval token when it started; \
                 check the agent log, then restart the agent"
            }
        })
    }
}

/// The proof for calling `method` on `agent` with `params`, at `stamp`.
pub fn proof(token: &str, agent: &str, method: &str, params: &Value, stamp: &Stamp) -> String {
    let tag = mac(token, agent, method, params, stamp)
        .finalize()
        .into_bytes();
    format!(
        "{VERSION_TAG}.{}.{}.{}",
        stamp.issued_at,
        hex::encode(stamp.nonce),
        hex::encode(tag)
    )
}

/// A proof made now, with a random nonce.
pub fn mint(token: &str, agent: &str, method: &str, params: &Value) -> String {
    proof(token, agent, method, params, &Stamp::fresh())
}

/// Check `presented` against this exact call, at time `now` (unix secs).
///
/// Returns the proof's stamp, which the caller must still run through
/// [`super::SeenProofs`] — this function has no memory, so on its own it
/// accepts the same proof any number of times inside the window.
pub fn verify(
    token: &str,
    agent: &str,
    method: &str,
    params: &Value,
    presented: &str,
    now: u64,
) -> Result<Stamp, Refusal> {
    let (stamp, tag) = parse(presented)?;
    let expected = mac(token, agent, method, params, &stamp)
        .finalize()
        .into_bytes();
    if !bool::from(expected.as_slice().ct_eq(&tag)) {
        return Err(Refusal::Mismatch);
    }
    // Freshness only after the MAC: a forged stamp says nothing.
    if stamp.issued_at > now.saturating_add(FUTURE_SKEW_SECS)
        || now.saturating_sub(stamp.issued_at) > WINDOW_SECS
    {
        return Err(Refusal::Stale);
    }
    Ok(stamp)
}

fn parse(presented: &str) -> Result<(Stamp, [u8; 32]), Refusal> {
    let mut parts = presented.split('.');
    let (Some(tag), Some(ts), Some(nonce), Some(mac), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        // A v1 proof is a bare 64-char hex MAC.
        let v1 = presented.len() == 64 && presented.bytes().all(|b| b.is_ascii_hexdigit());
        return Err(if v1 {
            Refusal::Outdated
        } else {
            Refusal::Malformed
        });
    };
    if tag != VERSION_TAG || ts.is_empty() || !ts.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Refusal::Malformed);
    }
    let issued_at = ts.parse().map_err(|_| Refusal::Malformed)?;
    let mut n = [0u8; NONCE_LEN];
    hex::decode_to_slice(nonce, &mut n).map_err(|_| Refusal::Malformed)?;
    let mut m = [0u8; 32];
    hex::decode_to_slice(mac, &mut m).map_err(|_| Refusal::Malformed)?;
    Ok((
        Stamp {
            issued_at,
            nonce: n,
        },
        m,
    ))
}

fn mac(token: &str, agent: &str, method: &str, params: &Value, stamp: &Stamp) -> Hmac<Sha256> {
    let mut m =
        Hmac::<Sha256>::new_from_slice(token.as_bytes()).expect("HMAC accepts a key of any length");
    m.update(DOMAIN);
    let mut body = Vec::new();
    canonical(params, &mut body);
    let lp = |m: &mut Hmac<Sha256>, field: &[u8]| {
        m.update(&(field.len() as u64).to_be_bytes());
        m.update(field);
    };
    lp(&mut m, agent.as_bytes());
    lp(&mut m, method.as_bytes());
    m.update(&stamp.issued_at.to_be_bytes());
    m.update(&stamp.nonce);
    lp(&mut m, &body);
    m
}

/// Compact JSON with object keys sorted at every depth.
pub(super) fn canonical(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push(b'{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_scalar(&Value::String(k.clone()), out);
                out.push(b':');
                canonical(&map[k], out);
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                canonical(item, out);
            }
            out.push(b']');
        }
        scalar => write_scalar(scalar, out),
    }
}

fn write_scalar(v: &Value, out: &mut Vec<u8>) {
    serde_json::to_writer(out, v).expect("serializing a JSON scalar into a Vec cannot fail");
}

/// The current unix time in seconds.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
