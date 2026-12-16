use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One pubkey of a bridge (or other LLM-less peer) that this agent will accept
/// signed envelopes from.
///
/// `key_version` is an optional pin: when `Some(N)`, only envelopes with
/// `key_version == N` are accepted; when `None`, any `key_version` is accepted
/// as long as the pubkey matches. Pins let an operator quarantine a specific
/// rotation without removing the peer entirely.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedPeer {
    pub pubkey_multibase: String,
    pub name: String,
    /// Optional version pin. None = any key_version with matching pubkey.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_version: Option<u32>,
}

/// X25519 static key (what Noise-XK authenticates) → the peer's `name`.
pub type NoisePeerNames = HashMap<[u8; 32], String>;

/// Why a `trusted_peers` list cannot name its peers unambiguously.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrustedPeerError {
    #[error("trusted_peers[{index}] has an empty name")]
    EmptyName { index: usize },
    #[error("trusted_peers name {name:?} is used by more than one entry")]
    DuplicateName { name: String },
    #[error("trusted_peers {first:?} and {second:?} carry the same key")]
    DuplicateKey { first: String, second: String },
}

/// The resolved peer table plus the entries whose pubkey did not decode.
#[derive(Debug, Default)]
pub struct ResolvedPeers {
    pub names: NoisePeerNames,
    /// `(name, error)` for each entry skipped because its pubkey is invalid.
    pub invalid: Vec<(String, String)>,
}

/// Resolve `trusted_peers` into one key → name table, the single source for
/// both the Noise allowlist and the identity a peer's tasks are filed under.
///
/// The name IS the identity a submitted task is bound to, so two entries
/// sharing one (or an empty one) would let distinct keys act on each other's
/// tasks: that is an error, not a warning. A pubkey that does not decode is
/// skipped and reported — it cannot complete a handshake, so dropping it is
/// already fail-closed.
pub fn resolve_noise_peers(peers: &[TrustedPeer]) -> Result<ResolvedPeers, TrustedPeerError> {
    let mut seen_names = std::collections::HashSet::new();
    for (index, p) in peers.iter().enumerate() {
        if p.name.trim().is_empty() {
            return Err(TrustedPeerError::EmptyName { index });
        }
        if !seen_names.insert(p.name.as_str()) {
            return Err(TrustedPeerError::DuplicateName {
                name: p.name.clone(),
            });
        }
    }
    let mut out = ResolvedPeers::default();
    for p in peers {
        match crate::identity::x25519_pub_from_multibase(&p.pubkey_multibase) {
            Ok(k) => {
                if let Some(first) = out.names.insert(k, p.name.clone()) {
                    return Err(TrustedPeerError::DuplicateKey {
                        first,
                        second: p.name.clone(),
                    });
                }
            }
            Err(e) => out.invalid.push((p.name.clone(), e.to_string())),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(name: &str, key: &str) -> TrustedPeer {
        TrustedPeer {
            pubkey_multibase: key.into(),
            name: name.into(),
            key_version: None,
        }
    }

    fn key(seed: u8) -> String {
        let sk = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        crate::identity::encode_pubkey(&sk.verifying_key())
    }

    #[test]
    fn distinct_peers_resolve_one_name_per_key() {
        let r = resolve_noise_peers(&[peer("a", &key(1)), peer("b", &key(2))]).unwrap();
        assert_eq!(r.names.len(), 2);
        let mut names: Vec<_> = r.names.values().cloned().collect();
        names.sort();
        assert_eq!(names, ["a", "b"]);
        assert!(r.invalid.is_empty());
    }

    #[test]
    fn two_keys_sharing_a_name_are_refused() {
        let e = resolve_noise_peers(&[peer("a", &key(1)), peer("a", &key(2))]).unwrap_err();
        assert_eq!(e, TrustedPeerError::DuplicateName { name: "a".into() });
    }

    #[test]
    fn an_empty_or_blank_name_is_refused() {
        for n in ["", "  "] {
            let e = resolve_noise_peers(&[peer("a", &key(1)), peer(n, &key(2))]).unwrap_err();
            assert_eq!(e, TrustedPeerError::EmptyName { index: 1 });
        }
    }

    #[test]
    fn one_key_under_two_names_is_refused() {
        let e = resolve_noise_peers(&[peer("a", &key(1)), peer("b", &key(1))]).unwrap_err();
        assert_eq!(
            e,
            TrustedPeerError::DuplicateKey {
                first: "a".into(),
                second: "b".into()
            }
        );
    }

    #[test]
    fn an_undecodable_key_is_skipped_and_reported() {
        let r = resolve_noise_peers(&[peer("a", &key(1)), peer("bad", "not-a-key")]).unwrap();
        assert_eq!(r.names.len(), 1);
        assert_eq!(r.invalid.len(), 1);
        assert_eq!(r.invalid[0].0, "bad");
    }

    #[test]
    fn a_duplicate_name_is_refused_even_when_its_key_is_invalid() {
        let e = resolve_noise_peers(&[peer("a", &key(1)), peer("a", "junk")]).unwrap_err();
        assert!(matches!(e, TrustedPeerError::DuplicateName { .. }));
    }
    #[test]
    fn round_trip() {
        let p = TrustedPeer {
            pubkey_multibase: "z6Mk".into(),
            name: "tg_bridge".into(),
            key_version: Some(3),
        };
        let s = serde_yaml_ng::to_string(&p).unwrap();
        assert_eq!(serde_yaml_ng::from_str::<TrustedPeer>(&s).unwrap(), p);
    }
}
