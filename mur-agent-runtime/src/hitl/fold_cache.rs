//! Lookups in the decision log that fold only what was written since the last
//! one. A child of `store` like `shadow_store`.
//!
//! The log only grows, and every gated tool call looks something up in it, so
//! the store keeps the rows of its last fold. The integrity check is not
//! cached: each lookup still reads the whole log and checks it against its
//! signed head. The kept rows count only while the lines they came from chain
//! to the same hash; otherwise the log is folded from the start.

use std::collections::HashMap;
use std::sync::PoisonError;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use mur_channel::ChannelService;
use mur_channel::head::ChainState;

use super::ChannelDecisionStore;
use crate::hitl::integrity;
use crate::hitl::remembered::{LiveDecision, Rows};

/// What the last lookup folded: the first `chain.lines` lines of the log.
pub(super) struct Folded {
    channel_id: String,
    chain: ChainState,
    /// Length of those lines, terminators included.
    bytes: usize,
    rows: Rows,
    at: DateTime<Utc>,
}

impl ChannelDecisionStore {
    /// The live decisions — the same fold the gate and `hitl/list` read.
    pub(super) fn live_all(&self) -> Result<HashMap<String, LiveDecision>> {
        self.live_all_at(Utc::now)
    }

    /// [`Self::live_all`] at the time `clock` gives.
    fn live_all_at(
        &self,
        clock: impl FnOnce() -> DateTime<Utc>,
    ) -> Result<HashMap<String, LiveDecision>> {
        let svc = ChannelService::open(&self.mur_home)?;
        let channel_id = self.channel_id(&svc)?;
        let pubkey = self.identity.verifying_key_bytes();
        // Taken before the append lock: waiting here while holding that one
        // could keep a writer out that this lock's holder is queued behind.
        let mut kept = self.folded.lock().unwrap_or_else(PoisonError::into_inner);
        // Hold the append lock shared across check and read: a reader must not
        // see a line that is written but not sealed yet. A log whose integrity
        // cannot be established yields no decisions at all (#1859) — never the
        // older allow that survived.
        let _guard = integrity::read_lock(&self.mur_home, &channel_id);
        let now = clock();
        // Taken out, so a failure below keeps nothing. If the clock went back,
        // rows already dropped for their age could count again.
        let prior = kept
            .take()
            .filter(|f| f.channel_id == channel_id && f.at <= now);
        let folded_lines = prior.as_ref().map_or(0, |f| f.chain.lines);
        let log = integrity::read_trusted(
            &self.mur_home,
            &self.agent,
            &channel_id,
            &pubkey,
            folded_lines,
        )?;
        let mut fold = prior
            .filter(|f| log.at_mark == Some(f.chain))
            .unwrap_or_else(|| Folded {
                channel_id: channel_id.clone(),
                chain: ChainState::genesis(),
                bytes: 0,
                rows: Rows::default(),
                at: now,
            });
        let added = std::str::from_utf8(&log.bytes[fold.bytes..])
            .with_context(|| format!("decision log {channel_id} is not UTF-8"))?;
        let lines_before = fold.chain.lines as usize;
        svc.store()
            .for_each_event(&channel_id, added, lines_before, |e| {
                fold.rows.push(&channel_id, &e, &pubkey, now);
            })?;
        let live = fold.rows.live(now);
        // The chain does not cover an unterminated last line, so a fold that
        // read one cannot be checked next time.
        if added.is_empty() || added.ends_with('\n') {
            *kept = Some(Folded {
                chain: log.chain,
                bytes: log.bytes.len(),
                at: now,
                ..fold
            });
        }
        Ok(live)
    }
}

#[cfg(test)]
#[path = "fold_equivalence_tests.rs"]
mod equivalence_tests;
#[cfg(test)]
#[path = "fold_cache_tests.rs"]
mod tests;
