//! The runtime's memory of proofs it has already accepted, so each one is
//! good for a single call (#2498).

use std::collections::HashMap;
use std::sync::Mutex;

use super::proof::{FUTURE_SKEW_SECS, Stamp, WINDOW_SECS};

/// Stamps accepted within the window. A stamp older than the window is
/// refused as stale by `verify` before it gets here, so forgetting it then
/// is safe. Only proofs that passed the MAC are ever recorded, so the set
/// holds at most (valid owner calls per second) × (`WINDOW_SECS` +
/// `FUTURE_SKEW_SECS`) entries, and the full `retain` on each admit stays
/// cheap at the owner's call rate.
#[derive(Debug, Default)]
pub struct SeenProofs {
    seen: Mutex<HashMap<[u8; 16], u64>>,
}

impl SeenProofs {
    /// Record `stamp` as used at `now`. `false` when it was already used.
    pub fn admit(&self, stamp: &Stamp, now: u64) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        let horizon = WINDOW_SECS + FUTURE_SKEW_SECS;
        seen.retain(|_, issued| now.saturating_sub(*issued) <= horizon);
        if seen.contains_key(&stamp.nonce) {
            return false;
        }
        seen.insert(stamp.nonce, stamp.issued_at);
        true
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}
