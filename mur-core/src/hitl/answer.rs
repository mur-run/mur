//! Recording a person's answer to one parked request, for every surface that
//! takes one (`mur channel approve`, the Hub, the phone).
//!
//! The gate acts on the newest answer. Two windows that show the same request
//! could therefore undo each other without either person being told, so an
//! answer that contradicts a standing one is refused here unless the caller
//! says it means to change it.

use std::fs::{File, OpenOptions};
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use mur_channel::ChannelService;
use mur_common::channel::{ChannelEvent, EventKind};
use mur_common::hitl::{HitlResponse, asked::Asked, surface::is_human_surface};

use super::authority::{AuthorityCtx, is_human_authority, request_to_answer};
use super::binding::Requests;

/// Held from looking for an earlier answer until the new one is written. Not
/// the log's own lock: the append takes that one itself.
const ANSWER_LOCK_FILE: &str = "answer.lock";

/// What a person decided, and where.
pub struct Answer<'a> {
    pub surface: &'a str,
    pub allow: bool,
    pub reason: String,
    /// Replace a standing answer that says the opposite.
    pub change: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    Written,
    /// The same answer already stands; nothing was written.
    AlreadyStood,
}

/// Answer `hitl_id` on `channel_id`. `write` appends the response payload under
/// the caller's own authorship. Also returns what the request asked, for the
/// surface to show.
pub fn record(
    svc: &ChannelService,
    home: &Path,
    channel_id: &str,
    hitl_id: &str,
    answer: Answer<'_>,
    write: impl FnOnce(serde_json::Value) -> Result<ChannelEvent>,
) -> Result<(Recorded, Asked)> {
    let _lock = lock(svc, channel_id)?;
    let events = svc.load_events(channel_id)?;
    // Only a request MUR's router asked is answered: the response echoes its
    // `action_hash`, so answering an agent-written one would approve whatever
    // bytes that agent hashed behind a harmless-looking summary.
    let request = request_to_answer(home, channel_id, &events, hitl_id, answer.allow)?;
    let asked = Asked::of(&request);

    if let Some((at, first)) = standing(home, channel_id, &events, hitl_id)? {
        if first.allow == answer.allow {
            return Ok((Recorded::AlreadyStood, asked));
        }
        if !answer.change {
            let (word, deny) = match first.allow {
                true => ("approved", " --deny"),
                false => ("denied", ""),
            };
            bail!(
                "this request was already {word} ({}, {}); nothing was changed. To change the \
                 answer: mur channel approve {channel_id} {hitl_id}{deny} --change",
                first.surface,
                at.format("%Y-%m-%d %H:%M UTC"),
            );
        }
    }

    let response = HitlResponse {
        reviewer_verdict: None,
        hitl_id: request.hitl_id,
        action_hash: request.action_hash,
        allow: answer.allow,
        reason: answer.reason,
        surface: answer.surface.into(),
        issued_at: Some(Utc::now()),
        label: None,
    };
    write(serde_json::to_value(&response)?)?;
    Ok((Recorded::Written, asked))
}

/// The answer the gate would act on for `hitl_id`, by the gate's own rules. A
/// line it ignores (forged, or from a machine surface) is not an answer, or any
/// agent could keep a person from answering.
fn standing(
    home: &Path,
    channel_id: &str,
    events: &[ChannelEvent],
    hitl_id: &str,
) -> Result<Option<(DateTime<Utc>, HitlResponse)>> {
    let ctx = AuthorityCtx::load(home, channel_id)?;
    let requests = Requests::collect(&ctx, events);
    let now = Utc::now();
    Ok(events
        .iter()
        .filter(|e| e.kind == EventKind::HitlResponse)
        .filter_map(|e| {
            let r = serde_json::from_value::<HitlResponse>(e.payload.clone()).ok()?;
            let counts =
                r.hitl_id == hitl_id && is_human_surface(&r.surface) && is_human_authority(&ctx, e);
            let at = counts.then(|| requests.bind(&r, now).ok()).flatten()?;
            Some((at, r))
        })
        // Newest wins; on a tie a deny does.
        .max_by_key(|(at, r)| (*at, !r.allow)))
}

/// `None` when the channel has no directory: it holds no request either, which
/// the lookup then reports. Dropping the file releases the lock.
fn lock(svc: &ChannelService, channel_id: &str) -> Result<Option<File>> {
    let path = svc
        .store()
        .events_path(channel_id)?
        .with_file_name(ANSWER_LOCK_FILE);
    let file = match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("open {}", path.display())),
    };
    file.lock_exclusive()
        .with_context(|| format!("lock {}", path.display()))?;
    Ok(Some(file))
}
