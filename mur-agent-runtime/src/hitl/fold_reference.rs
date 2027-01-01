//! The decision lookup as it was before the store kept the rows of its last
//! fold: check the whole log, parse all of it, fold all of it. It hashes with
//! this crate's own `sha2`, an older one than `mur-channel` uses. The tests
//! hold the real lookup to its answers, so do not change it to match.

use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use mur_channel::ChannelStore;
use mur_channel::head_io::read_head;
use mur_common::channel::{ChannelEvent, EventKind};
use mur_common::hitl::surface::{TEST_SURFACE, is_human_surface};
use mur_common::hitl::{APPROVAL_TTL_SECS, HitlResponse, HitlRevocation, check_fresh};
use sha2::{Digest, Sha256};

use crate::hitl::integrity::heads_dir;
use crate::hitl::remembered::LiveDecision;

/// The live decisions, or the reason the integrity check gave for having none.
/// `None` is a log that passed the check but is not text.
pub(super) type Answer = Result<HashMap<String, LiveDecision>, Option<String>>;

pub(super) fn live_all(
    home: &Path,
    agent: &str,
    channel_id: &str,
    pubkey: &[u8; 32],
    now: DateTime<Utc>,
) -> Answer {
    let log = read_log(home, channel_id);
    verify(home, agent, channel_id, pubkey, &log).map_err(Some)?;
    let text = String::from_utf8(log).map_err(|_| None)?;
    let events: Vec<ChannelEvent> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    Ok(live_decisions(channel_id, &events, pubkey, now))
}

/// Lines and hash the seal hook puts in the head after `added` bytes were
/// appended, or `None` when it must not seal.
pub(super) fn seal(
    home: &Path,
    agent: &str,
    channel_id: &str,
    pubkey: &[u8; 32],
    added: usize,
) -> Option<(u64, String)> {
    let log = read_log(home, channel_id);
    let whole = match read_head(&heads_dir(home, agent), channel_id).ok()? {
        Some(h) => h.verify(pubkey) && prefix_hash(&log, h.lines) == Some(h.chain_hash),
        None => log.len() == added,
    };
    let lines = log.iter().filter(|&&b| b == b'\n').count() as u64;
    whole.then(|| (lines, prefix_hash(&log, lines).unwrap()))
}

fn read_log(home: &Path, channel_id: &str) -> Vec<u8> {
    let path = ChannelStore::new(home).events_path(channel_id).unwrap();
    match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => panic!("read the log: {e}"),
    }
}

fn verify(
    home: &Path,
    agent: &str,
    channel_id: &str,
    pubkey: &[u8; 32],
    log: &[u8],
) -> Result<(), String> {
    if mur_channel::repair_marker::is_pending(home, channel_id) {
        return Err("a channel repair began and did not finish".into());
    }
    let head = read_head(&heads_dir(home, agent), channel_id)
        .map_err(|e| format!("head unreadable: {e:#}"))?;
    let Some(head) = head else {
        return if log.is_empty() {
            Ok(())
        } else {
            Err("log has records but no signed head".into())
        };
    };
    if head.channel_id != channel_id {
        return Err("head belongs to another channel".into());
    }
    if !head.verify(pubkey) {
        return Err("head signature does not verify".into());
    }
    if prefix_hash(log, head.lines).is_none_or(|h| h != head.chain_hash) {
        return Err(format!(
            "the last seal covered {} lines and the log no longer contains them unchanged; a record was removed or altered",
            head.lines
        ));
    }
    Ok(())
}

/// Chain hash of the first `lines` terminated lines, `None` if there are fewer.
pub(super) fn prefix_hash(log: &[u8], lines: u64) -> Option<String> {
    let mut hash = [0u8; 32];
    let mut rest = log;
    for _ in 0..lines {
        let nl = rest.iter().position(|&b| b == b'\n')?;
        let line = Sha256::new().chain_update(hash).chain_update(&rest[..nl]);
        hash = line.finalize().into();
        rest = &rest[nl + 1..];
    }
    Some(hex::encode(hash))
}

fn live_decisions(
    channel_id: &str,
    events: &[ChannelEvent],
    pubkey: &[u8; 32],
    now: DateTime<Utc>,
) -> HashMap<String, LiveDecision> {
    let verified = |e: &ChannelEvent| mur_channel::sign::verify_one(channel_id, e, pubkey, true);

    let revocations: Vec<HitlRevocation> = events
        .iter()
        .filter(|e| e.kind == EventKind::Note)
        .filter_map(|e| HitlRevocation::from_payload(&e.payload).filter(|_| verified(e)))
        .collect();
    let revoked = |hash: &str, at: DateTime<Utc>| {
        revocations
            .iter()
            .any(|r| r.covers(hash) && at <= r.issued_at)
    };

    let mut live: HashMap<String, LiveDecision> = HashMap::new();
    for e in events.iter().filter(|e| e.kind == EventKind::HitlResponse) {
        let Ok(r) = serde_json::from_value::<HitlResponse>(e.payload.clone()) else {
            continue;
        };
        if !is_human_surface(&r.surface) && r.surface != TEST_SURFACE {
            continue;
        }
        let Some(at) = r.issued_at else { continue };
        if check_fresh(at, now).is_err() || revoked(&r.action_hash, at) || !verified(e) {
            continue;
        }
        let newer = live
            .get(&r.action_hash)
            .is_none_or(|cur| at > cur.issued_at || (at == cur.issued_at && cur.allow && !r.allow));
        if newer {
            live.insert(
                r.action_hash.clone(),
                LiveDecision {
                    expires_at: at + chrono::Duration::seconds(APPROVAL_TTL_SECS),
                    action_hash: r.action_hash,
                    allow: r.allow,
                    issued_at: at,
                    label: r.label,
                    surface: r.surface,
                },
            );
        }
    }
    live
}
