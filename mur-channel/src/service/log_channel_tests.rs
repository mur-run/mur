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

/// #3196: a caller holding a log's id cannot put a chat line in it. The Hub
/// and the phone write here without passing the runtime's gate, and murmur
/// writes the typed line before the gate runs.
#[test]
fn a_typed_message_is_refused_by_an_agents_log() {
    use super::test_home::{Home, open_gate, say};
    for marker in [HITL_CHANNEL_FILE, START_CHANNEL_FILE] {
        let h = Home::new();
        let svc = h.svc();
        let log = h.legacy_channel(0);
        let chat = h.legacy_channel(0);
        let dir = h.path().join("agents").join("qa");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(marker), &log).unwrap();
        let unsigned = |id: &str, actor, kind| svc.append_message(id, actor, kind, "x", None);

        let human = ChannelActor::local_human;
        assert!(
            unsigned(&log, human(), EventKind::Message).is_err(),
            "{marker}"
        );
        assert!(say(&h, &log, &open_gate(), "x").is_err(), "{marker}");
        // Refused before the owner record too, not just before the line.
        assert_eq!(h.log(&log), "", "{marker}: nothing was written");

        // The log's own writes, and an answer to an approval, still land.
        let agent = ChannelActor::Agent { id: "qa".into() };
        unsigned(&log, agent, EventKind::Note).unwrap();
        unsigned(&log, ChannelActor::System, EventKind::HitlRequest).unwrap();
        unsigned(&log, human(), EventKind::HitlResponse).unwrap();
        // And an ordinary chat takes both.
        unsigned(&chat, human(), EventKind::Message).unwrap();
        say(&h, &chat, &open_gate(), "x").unwrap();
    }
}
