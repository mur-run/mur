//! Events → the history a channel conversation replays (§3.4).
use std::collections::HashSet;

use mur_common::channel::{
    ChannelActor, ChannelEvent, DECLINED_REPLY_PLACEHOLDER, DECLINED_REQUEST_PLACEHOLDER,
    EventKind, is_declined_reply,
};

use super::{ProjectedMessage, Role};

/// Which events become history: `Message` by `Human` or `Agent{self}`, plus
/// (assumption S1) the `System` `Note` murmur persists for a `!cmd` card,
/// folded as a user turn so the reply after it has one. The repair record is
/// also a `System` `Note`, but it is the chain's bookkeeping, not a turn, so
/// it is skipped. Every other kind/actor is skipped, and so is a message a
/// valid `Retract` below `before` withdrew (see [`super::retract`]). Only
/// `seq < before`.
///
/// A turn the model declined is projected as placeholders (#3157): the log
/// keeps the words for the user, the model must not be sent them again.
pub fn project(events: &[ChannelEvent], agent: &str, before: u64) -> Vec<ProjectedMessage> {
    let withdrawn = super::retract::scan(events, agent, before).targets;
    let mut out: Vec<ProjectedMessage> = events
        .iter()
        .filter(|e| e.seq < before && !withdrawn.contains(&e.seq))
        .filter_map(|e| {
            let text = e.payload.get("text").and_then(|t| t.as_str())?.to_string();
            let role = match (&e.actor, e.kind) {
                (ChannelActor::Human { .. }, EventKind::Message) => Role::User,
                (ChannelActor::Agent { id }, EventKind::Message) if id == agent => Role::Agent,
                (ChannelActor::System, EventKind::Note)
                    if !crate::repair_record::is_repair_record(e) =>
                {
                    Role::User
                }
                _ => return None,
            };
            Some(ProjectedMessage {
                seq: e.seq,
                reply_to_seq: (role == Role::Agent)
                    .then(|| mur_common::channel::reply_to_seq(&e.payload))
                    .flatten(),
                role,
                text,
                untrusted: false,
            })
        })
        .collect();
    let declined: HashSet<u64> = events
        .iter()
        .filter(|e| is_declined_reply(&e.payload))
        .map(|e| e.seq)
        .collect();
    leave_out_declined(&mut out, &declined);
    out
}

/// Replace each declined turn's request and reply. The reply names its
/// request; one from an older writer answers the message right before it.
fn leave_out_declined(messages: &mut [ProjectedMessage], declined: &HashSet<u64>) {
    for i in 0..messages.len() {
        let reply = &messages[i];
        if reply.role != Role::Agent || !declined.contains(&reply.seq) {
            continue;
        }
        let request = match reply.reply_to_seq {
            Some(seq) => messages.iter().position(|m| m.seq == seq),
            None => i.checked_sub(1),
        };
        messages[i].text = DECLINED_REPLY_PLACEHOLDER.into();
        if let Some(r) = request.filter(|&r| messages[r].role == Role::User) {
            messages[r].text = DECLINED_REQUEST_PLACEHOLDER.into();
        }
    }
}
