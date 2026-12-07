//! Shadow-skip spec §8: the in-scope gates the shadow reviewer did not judge,
//! as a coverage line under `releases --shadow` and as their own list under
//! `releases --shadow --skipped`.
//!
//! The coverage denominator is the gates that reached a record. A gate no
//! TUI recorded (an older CLI, a failed dial, a headless turn) is not in it.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use mur_common::channel::{ChannelEvent, EventKind};
use mur_common::hitl::reviewer::{HitlShadowSkip, SHADOW_SKIP_PAYLOAD_KEY};
use serde::Serialize;

use super::{NO_ANSWER, human, human_answers, printable, signed, yes_no};

pub(super) const UNREADABLE_SKIP_NOTES: &str = "warning: {n} signed shadow skip record(s) could \
                                                not be read by this version of MUR and are not \
                                                counted";
/// The DETAIL cell of a record without one.
const NO_DETAIL: &str = "-";
const NO_SKIP_ROWS: &str = "no shadow skip records yet\n";

/// One skip / not-eligible record joined to the human's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkipRow {
    pub hitl_id: String,
    pub at: DateTime<Utc>,
    /// `skipped` (the CLI did not judge it) or `not_eligible` (the gate
    /// excluded it).
    pub stage: &'static str,
    pub reason: &'static str,
    /// The gate's detail within `reason` (e.g. `segment_head:cd`), when the
    /// runtime recorded one. Absent from older notes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub label: Option<String>,
    pub human: Option<bool>,
}

/// Every signed skip record, newest first.
pub(super) fn skip_rows(
    channel_id: &str,
    events: &[ChannelEvent],
    pubkey: &[u8; 32],
) -> Vec<SkipRow> {
    let answers = human_answers(channel_id, events, pubkey);
    let mut notes: Vec<(&ChannelEvent, HitlShadowSkip)> = signed(channel_id, events, pubkey)
        .filter(|e| e.kind == EventKind::Note)
        .filter_map(|e| HitlShadowSkip::from_payload(&e.payload).map(|s| (e, s)))
        .collect();
    notes.sort_by_key(|(e, _)| std::cmp::Reverse((e.ts, e.seq)));
    notes
        .into_iter()
        .map(|(e, s)| {
            let answer = answers.get(&s.hitl_id);
            SkipRow {
                at: e.ts,
                stage: s.outcome.stage(),
                reason: s.outcome.code(),
                detail: s.detail,
                label: answer.and_then(|a| a.label.clone()),
                human: answer.map(|a| a.allow),
                hitl_id: s.hitl_id,
            }
        })
        .collect()
}

/// Signed notes under the skip key that this build cannot parse (a newer
/// reason code, say). Counted, not silently dropped.
pub(super) fn unreadable_skip_notes(
    channel_id: &str,
    events: &[ChannelEvent],
    pubkey: &[u8; 32],
) -> usize {
    signed(channel_id, events, pubkey)
        .filter(|e| e.kind == EventKind::Note)
        .filter(|e| e.payload.get(SHADOW_SKIP_PAYLOAD_KEY).is_some())
        .filter(|e| HitlShadowSkip::from_payload(&e.payload).is_none())
        .count()
}

/// `judged 1 / 3 · skipped: untrusted_origin 1 · not eligible: unparsed_command 1`.
/// Codes by count, most first, then by name. Raw counts only: a percentage
/// over a handful of gates reads as more certain than it is.
pub(super) fn coverage_line(judged: usize, skips: &[SkipRow]) -> String {
    let total = judged + skips.len();
    let mut out = format!("judged {judged} / {total}");
    for (stage, title) in [("skipped", "skipped"), ("not_eligible", "not eligible")] {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for s in skips.iter().filter(|s| s.stage == stage) {
            *counts.entry(s.reason).or_default() += 1;
        }
        if counts.is_empty() {
            continue;
        }
        let mut by_count: Vec<(&str, usize)> = counts.into_iter().collect();
        by_count.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let parts: Vec<String> = by_count.iter().map(|(r, n)| format!("{r} {n}")).collect();
        out += &format!(" · {title}: {}", parts.join(", "));
    }
    out
}

pub(super) fn render_skipped(rows: &[SkipRow], now: DateTime<Utc>) -> String {
    if rows.is_empty() {
        return NO_SKIP_ROWS.into();
    }
    let mut out = format!(
        "{:<8}  {:<12}  {:<18}  {:<22}  {:<5}  WHAT\n",
        "WHEN", "STAGE", "REASON", "DETAIL", "YOU"
    );
    for r in rows {
        out += &format!(
            "{:<8}  {:<12}  {:<18}  {:<22}  {:<5}  {}\n",
            format!("{} ago", human(now - r.at)),
            r.stage,
            r.reason,
            printable(r.detail.as_deref().unwrap_or(NO_DETAIL)),
            r.human.map(yes_no).unwrap_or(NO_ANSWER),
            printable(r.label.as_deref().unwrap_or(&r.hitl_id)),
        );
    }
    out
}
