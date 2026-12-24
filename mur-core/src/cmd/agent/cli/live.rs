//! Live tail of the conversation this pane is ON.
//!
//! The pane draws its own turns as they stream, so it never needed to read its
//! channel back. Other writers use the same channel, though: a reminder is
//! delivered to the conversation it was asked in, and the Hub or a second
//! murmur can hold the same conversation open. Without this tail their messages
//! stay on disk until the conversation is reopened.
//!
//! `follow.rs` tails ANOTHER channel into one-line notices. This one shows real
//! messages, and must skip the ones this pane wrote: it already drew those.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

use anyhow::Result;
use mur_channel::ChannelStore;
use mur_common::channel::EventKind;

use super::follow::{POLL_INTERVAL, log_len};
use super::persist::{TurnRecord, event_to_turn};

/// What one poll found.
#[derive(Debug, Default)]
pub struct LiveBatch {
    /// Messages other writers appended, oldest first.
    pub turns: Vec<TurnRecord>,
    /// Seq of the last event read, when anything new was read.
    pub upto: Option<u64>,
}

/// Position in the pane's own channel, and which events there are its own.
#[derive(Debug)]
pub struct LiveTail {
    /// NEXT `seq` to look at. `None` = not tailing: the caller has not said how
    /// much of an existing log is on screen, and guessing would replay it.
    cursor: Option<u64>,
    /// Events at or past the cursor this pane wrote itself. By seq and not by
    /// "everything up to my last write": another writer's event can land just
    /// before one of ours and must still be shown.
    own: BTreeSet<u64>,
    /// Log size at the last read. Unchanged size means nothing to parse.
    last_len: u64,
    next_poll: Instant,
}

impl LiveTail {
    /// For a conversation that starts empty: everything in it is news.
    pub fn fresh() -> Self {
        Self {
            cursor: Some(0),
            ..Self::idle()
        }
    }

    /// For a channel that already has a log, until [`Self::shown_upto`].
    pub fn idle() -> Self {
        Self {
            cursor: None,
            own: BTreeSet::new(),
            last_len: 0,
            next_poll: Instant::now(),
        }
    }

    /// The transcript shows the log up to `seq` (`None` = the log was empty).
    pub fn shown_upto(&mut self, seq: Option<u64>) {
        self.cursor = Some(seq.map_or(0, |s| s + 1));
        self.own.clear();
        self.last_len = 0;
    }

    /// This pane wrote `seq` and draws it itself.
    pub fn wrote(&mut self, seq: u64) {
        self.own.insert(seq);
    }

    /// When to poll next, or `None` when not tailing.
    pub fn next_poll(&self) -> Option<Instant> {
        self.cursor.map(|_| self.next_poll)
    }

    /// Stop tailing; reopening the conversation starts it again.
    pub fn stop(&mut self) {
        self.cursor = None;
    }

    /// Messages other writers appended since the last call.
    ///
    /// Messages only: tool calls, state changes and approvals have their own
    /// surfaces. One that was already withdrawn is skipped, as a reload does.
    pub fn drain(
        &mut self,
        home: &Path,
        channel_id: &str,
        agent: &str,
        now: Instant,
    ) -> Result<LiveBatch> {
        self.next_poll = now + POLL_INTERVAL;
        let Some(cursor) = self.cursor else {
            return Ok(LiveBatch::default());
        };
        let store = ChannelStore::new(home);
        // Measured before the read: an append landing in between changes the
        // size again, so the next poll picks it up.
        let len = log_len(&store, channel_id);
        if len == self.last_len {
            return Ok(LiveBatch::default());
        }
        let events = store.load_events(channel_id)?;
        self.last_len = len;
        let Some(last) = events.last().map(|e| e.seq).filter(|s| *s >= cursor) else {
            return Ok(LiveBatch::default());
        };
        let withdrawn = mur_channel::conversation::retract::scan(&events, agent, u64::MAX).targets;
        let turns = events
            .iter()
            .filter(|e| e.seq >= cursor && e.kind == EventKind::Message)
            .filter(|e| !self.own.contains(&e.seq) && !withdrawn.contains(&e.seq))
            .map(event_to_turn)
            .filter(|t| !t.text.trim().is_empty())
            .collect();
        self.cursor = Some(last + 1);
        self.own = self.own.split_off(&(last + 1));
        Ok(LiveBatch {
            turns,
            upto: Some(last),
        })
    }
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
