//! #3168: `--resume` and the switch listing never offer an agent's approval
//! log or start-notice log, and naming one says what it is.

use super::*;
use crate::cmd::agent::cli::app::ChannelRef;
use crate::cmd::agent::cli::mention_target::{TargetError, conversation_at};
use crate::cmd::agent::cli::slash_cmds::follow_only_msg;
use mur_common::agent::{HITL_CHANNEL_FILE, START_CHANNEL_FILE};
use tempfile::TempDir;

const AGENT: &str = "qa";

/// A conversation, then a newer channel with one note that `marker` names.
fn conversation_then_log(home: &Path, marker: &str) -> (String, SessionInfo) {
    crate::channel_writer::plant_identity_for(home, AGENT);
    crate::channel_writer::plant_human_identity(home);
    let mut s = Session::create(home, AGENT).unwrap();
    s.append("user", "find the bug", None, &[]).unwrap();
    let conversation = s.channel_id().unwrap().to_string();

    let svc = ChannelService::open(home).unwrap();
    let log = svc
        .create_for_agent(AGENT, mur_channel::service::ChannelOwner::Legacy)
        .unwrap()
        .id;
    svc.append_message(
        &log,
        ChannelActor::Agent { id: AGENT.into() },
        EventKind::Note,
        "notice",
        None,
    )
    .unwrap();
    let dir = home.join("agents").join(AGENT);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(marker), &log).unwrap();
    // Followable, and newest: the row `--resume` would otherwise take.
    let newest = find(home, AGENT, 1, mur_channel::purpose::has_agent, |_, _| true)
        .unwrap()
        .remove(0);
    assert_eq!(newest.id, log, "fixture: the log is newest");
    (conversation, newest)
}

#[test]
fn an_agent_log_is_never_resumed_listed_or_addressed() {
    for marker in [HITL_CHANNEL_FILE, START_CHANNEL_FILE] {
        let tmp = TempDir::new().unwrap();
        let (conversation, log) = conversation_then_log(tmp.path(), marker);
        assert_eq!(
            latest(tmp.path(), AGENT).unwrap().unwrap().id,
            conversation,
            "{marker}"
        );
        let listed = list_recent(tmp.path(), AGENT, 10).unwrap();
        assert_eq!(listed.len(), 1, "{marker}");

        let svc = ChannelService::open(tmp.path()).unwrap();
        assert!(
            matches!(
                conversation_at(&svc, log.ordinal, AGENT),
                Err(TargetError::ChannelNotConversation(_))
            ),
            "{marker}"
        );
    }
}

#[test]
fn naming_an_agent_log_says_what_it_is() {
    for (marker, what) in [
        (HITL_CHANNEL_FILE, "approval log"),
        (START_CHANNEL_FILE, "start-notice log"),
    ] {
        let tmp = TempDir::new().unwrap();
        let (_, log) = conversation_then_log(tmp.path(), marker);
        let msg = follow_only_msg(tmp.path(), AGENT, &ChannelRef::Ordinal(log.ordinal))
            .unwrap_or_else(|| panic!("{marker}: no refusal of its own"));
        assert!(msg.contains(what), "{msg}");
        let follow = format!("/channels {} --follow", log.ordinal);
        assert!(msg.contains(&follow), "{msg}");
    }
}

/// #3196: murmur writes the typed line before the runtime's gate sees the
/// turn, so a pane must never be opened on a log at all.
#[test]
fn a_session_is_never_opened_on_an_agent_log() {
    for marker in [HITL_CHANNEL_FILE, START_CHANNEL_FILE] {
        let tmp = TempDir::new().unwrap();
        let (conversation, log) = conversation_then_log(tmp.path(), marker);
        assert!(
            Session::open_existing(tmp.path(), AGENT, &log.id).is_err(),
            "{marker}"
        );
        assert!(Session::open_existing(tmp.path(), AGENT, &conversation).is_ok());
    }
}
