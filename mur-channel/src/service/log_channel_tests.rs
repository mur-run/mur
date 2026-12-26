//! #3168: an agent's approval log and start-notice log are channels it
//! writes to itself. Nothing may list them, resume into them or address them
//! as a conversation, including the ones that already exist on disk.

use super::*;
use mur_common::agent::{HITL_CHANNEL_FILE, HITL_HEAD_DIR, START_CHANNEL_FILE};
use tempfile::TempDir;

fn chat(svc: &ChannelService, text: &str) -> String {
    let id = svc
        .create_for_agent("mur", ChannelOwner::Legacy)
        .unwrap()
        .id;
    svc.append_message(
        &id,
        ChannelActor::local_human(),
        EventKind::Message,
        text,
        None,
    )
    .unwrap();
    id
}

/// A chat, then a newer channel holding a stray message, not yet a log.
fn chat_then_newer(home: &Path) -> (ChannelService, String, String) {
    let svc = ChannelService::open(home).unwrap();
    let first = chat(&svc, "hello");
    std::thread::sleep(std::time::Duration::from_millis(2));
    let newer = chat(&svc, "stray");
    assert_eq!(svc.latest_for_agent("mur").unwrap(), Some(newer.clone()));
    (svc, first, newer)
}

fn assert_only_chat(svc: &ChannelService, chat: &str, log: &str) {
    assert_eq!(svc.latest_for_agent("mur").unwrap().as_deref(), Some(chat));
    for active_only in [true, false] {
        let rows = svc
            .list_conversations(crate::summary::ConversationQuery {
                agent: None,
                active_only,
            })
            .unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec![chat], "active_only={active_only}");
    }
    let n = svc.index().ordinal_of(log).unwrap().unwrap();
    assert!(svc.conversation_by_ordinal(n, "mur").unwrap().is_none());
}

#[test]
fn a_channel_a_log_marker_names_is_not_a_conversation() {
    for marker in [HITL_CHANNEL_FILE, START_CHANNEL_FILE] {
        let tmp = TempDir::new().unwrap();
        let (svc, first, log) = chat_then_newer(tmp.path());
        let dir = tmp.path().join("agents").join("mur");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(marker), format!("{log}\n")).unwrap();
        assert_only_chat(&svc, &first, &log);
    }
}

/// A damaged approval log is replaced and its marker moves on; the signed
/// head it leaves behind still says what the old channel was.
#[test]
fn a_replaced_approval_log_is_still_not_a_conversation() {
    let tmp = TempDir::new().unwrap();
    let (svc, first, log) = chat_then_newer(tmp.path());
    let heads = tmp.path().join("agents").join("mur").join(HITL_HEAD_DIR);
    std::fs::create_dir_all(&heads).unwrap();
    std::fs::write(heads.join(format!("{log}.head")), "{}").unwrap();
    assert_only_chat(&svc, &first, &log);
}
