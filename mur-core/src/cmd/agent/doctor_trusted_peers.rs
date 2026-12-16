//! `mur agent doctor`: a `trusted_peers` list the runtime will refuse.
//!
//! A peer's `name` is the identity its Noise tasks are filed under, so a
//! duplicate or empty name stops the agent from starting its TCP transport.
//! Say so here, before the restart does.

use mur_common::bridge::peer::{TrustedPeer, resolve_noise_peers};

/// One warning line per problem, already prefixed with the agent.
pub fn lines(name: &str, peers: &[TrustedPeer]) -> Vec<String> {
    match resolve_noise_peers(peers) {
        Err(e) => vec![format!(
            "  {name}: {e} — the TCP transport will refuse to start; give every \
             trusted_peers entry its own non-empty name and key in profile.yaml"
        )],
        Ok(r) => r
            .invalid
            .into_iter()
            .map(|(peer, err)| {
                format!("  {name}: trusted_peer {peer:?} has an invalid pubkey ({err}) — it cannot connect")
            })
            .collect(),
    }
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

    #[test]
    fn silent_when_there_are_no_peers() {
        assert!(lines("a", &[]).is_empty());
    }

    #[test]
    fn a_duplicate_name_gets_one_line_naming_the_consequence() {
        let out = lines("a", &[peer("x", "k1"), peer("x", "k2")]);
        assert_eq!(out.len(), 1);
        assert!(out[0].contains("\"x\"") && out[0].contains("refuse to start"));
    }

    #[test]
    fn an_invalid_pubkey_is_reported_by_peer_name() {
        let out = lines("a", &[peer("bad", "not-a-key")]);
        assert_eq!(out.len(), 1);
        assert!(out[0].contains("\"bad\"") && out[0].contains("invalid pubkey"));
    }
}
