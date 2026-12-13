//! #2770 slice 2: tell the human an attended approval is still waiting.
//!
//! When nobody answers a chat approval within `hitl.timeout_secs`, the batch
//! parks instead of being denied (slice 1). The person who walked away from
//! the terminal still needs to hear about it, so the runtime writes ONE
//! companion inbox entry per parked batch. A MUR agent cannot post a macOS
//! notification itself (TCC refuses its `osascript`); the Hub watches every
//! agent's `companion/inbox/` and raises the notification from its signed
//! `.app` — the same route a fired schedule takes.
//!
//! Deliberately not routed through the companion outbox: no rate limit, no
//! proactive switch, no quiet hours. This is the user's own task blocked on
//! the user, not the companion starting a conversation (the same reasoning as
//! `Situation::Scheduled`). A failed write is logged and otherwise ignored —
//! the call stays parked and answerable either way.

use std::path::PathBuf;

use chrono::Utc;
use tracing::warn;

use crate::companion::inbox::write_inbox_md;
use crate::companion::notifier::CompanionMessage;
use mur_common::companion::Situation;

/// `template_id` of the inbox entry: no template is picked, the text is
/// composed here.
pub const TEMPLATE_ID: &str = "approval_waiting";

/// Where a parked batch is announced, and in which language.
#[derive(Debug, Clone)]
pub struct ParkAlert {
    pub inbox_dir: PathBuf,
    pub agent: String,
    /// The agent's BCP-47 locale; may be empty (see `scheduler::ScheduleSink`).
    pub locale: String,
}

/// One waiting call as the alert names it: the redacted decision label,
/// never the tool input.
pub struct Waiting<'a> {
    pub label: &'a str,
}

impl ParkAlert {
    /// The locale written into the entry and used to pick the wording.
    fn locale(&self) -> String {
        if self.locale.trim().is_empty() {
            mur_common::agent::default_locale()
        } else {
            self.locale.clone()
        }
    }

    /// Write the entry for `batch_id`. Returns whether it was written; a
    /// failure is logged, never propagated.
    pub fn announce(&self, batch_id: &str, calls: &[Waiting<'_>]) -> bool {
        let Some(first) = calls.first() else {
            return false;
        };
        let locale = self.locale();
        let msg = CompanionMessage {
            // Keyed by batch: one entry per parked batch, and the inbox's
            // `create_new` refuses a second write for the same one.
            id: format!("{TEMPLATE_ID}-{batch_id}"),
            situation: Situation::ApprovalWaiting,
            template_id: TEMPLATE_ID.to_string(),
            body: body(&locale, &self.agent, first.label, calls.len() - 1),
            locale,
            generated_at: Utc::now(),
        };
        match write_inbox_md(&self.inbox_dir, &msg) {
            Ok(_) => true,
            Err(e) => {
                warn!(error = %e, batch_id, "parked approval could not be announced in the inbox");
                false
            }
        }
    }
}

/// The notification text. Names the first call, counts the rest, and gives
/// the command that lists them from any terminal.
pub fn body(locale: &str, agent: &str, first: &str, more: usize) -> String {
    let zh = locale.to_ascii_lowercase().starts_with("zh");
    let more = match (more, zh) {
        (0, _) => String::new(),
        (n, true) => format!("（另有 {n} 個）"),
        (n, false) => format!(" (+{n} more)"),
    };
    let cmd = mur_common::hitl::pending_command(agent);
    if zh {
        format!(
            "審批還在等你：{first}{more}。逾時沒有回覆，所以先暫停等待，沒有拒絕。\n\
             回到對話回答，或執行：{cmd}"
        )
    } else {
        format!(
            "Approval still waiting: {first}{more}. Nobody answered in time, so it is \
             parked, not denied.\nAnswer in chat, or run: {cmd}"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_names_the_first_call_and_counts_the_rest() {
        let b = body("en-US", "mur", "bash: ls", 2);
        assert!(b.contains("bash: ls (+2 more)"), "{b}");
        assert!(b.contains("mur agent hitl mur pending"), "{b}");
        let b = body("en-US", "mur", "bash: ls", 0);
        assert!(!b.contains("more"), "{b}");
    }

    #[test]
    fn body_follows_a_chinese_locale() {
        let b = body("zh-TW", "mur", "bash: ls", 1);
        assert!(b.contains("另有 1 個"), "{b}");
        assert!(b.contains("mur agent hitl mur pending"), "{b}");
    }

    #[test]
    fn one_batch_is_announced_once() {
        let dir = tempfile::tempdir().unwrap();
        let a = ParkAlert {
            inbox_dir: dir.path().join("companion/inbox"),
            agent: "mur".into(),
            locale: String::new(),
        };
        assert!(a.announce("b1", &[Waiting { label: "bash: ls" }]));
        assert!(!a.announce("b1", &[Waiting { label: "bash: ls" }]));
        assert!(!a.announce("b2", &[]), "nothing waiting, nothing to say");
        let n = std::fs::read_dir(&a.inbox_dir).unwrap().count();
        assert_eq!(n, 1);
        let raw = std::fs::read_to_string(a.inbox_dir.join("approval_waiting-b1.md")).unwrap();
        assert!(raw.contains("situation: approval_waiting"), "{raw}");
    }
}
