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

/// Fallback locale; its text file must always be embedded.
const FALLBACK_LOCALE: &str = "en-US";

/// Every embedded wording, as `(locale, raw yaml)`.
const TEXTS: &[(&str, &str)] = &[
    ("en-US", include_str!("park_alert_text/en-US.yaml")),
    ("zh-TW", include_str!("park_alert_text/zh-TW.yaml")),
];

/// One locale's wording; placeholders are documented in `en-US.yaml`.
#[derive(Debug, serde::Deserialize)]
struct Text {
    body: String,
    more: String,
}

/// Pick the embedded wording for `locale`: exact match, then the same
/// language, then [`FALLBACK_LOCALE`] — the same chain as
/// `mur_common::companion::voice_template::resolve_locale`.
fn text_for(locale: &str) -> Text {
    let lang = |l: &str| {
        l.split(['-', '_'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
    };
    let want = lang(locale);
    let raw = TEXTS
        .iter()
        .find(|(l, _)| l.eq_ignore_ascii_case(locale))
        .or_else(|| TEXTS.iter().find(|(l, _)| lang(l) == want))
        .or_else(|| TEXTS.iter().find(|(l, _)| *l == FALLBACK_LOCALE))
        .map(|(_, raw)| *raw)
        .unwrap_or_default();
    // Embedded and covered by `every_embedded_text_parses`; never fails at runtime.
    serde_yaml_ng::from_str(raw).expect("embedded park alert text is valid")
}

/// The notification text. Names the first call, counts the rest, and gives
/// the command that lists them from any terminal.
pub fn body(locale: &str, agent: &str, first: &str, more: usize) -> String {
    let t = text_for(locale);
    let more = match more {
        0 => String::new(),
        n => t.more.replace("{n}", &n.to_string()),
    };
    // `{first}` last: the label is caller data and must not be re-expanded.
    t.body
        .replace("{more}", &more)
        .replace("{cmd}", &mur_common::hitl::pending_command(agent))
        .replace("{first}", first)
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
    fn locale_falls_back_by_language_then_to_english() {
        assert!(body("zh-CN", "mur", "x", 0).starts_with("審批"));
        assert!(body("zh_TW", "mur", "x", 0).starts_with("審批"));
        assert!(body("fr-FR", "mur", "x", 0).starts_with("Approval"));
        assert!(body("", "mur", "x", 0).starts_with("Approval"));
    }

    #[test]
    fn every_embedded_text_parses_with_all_placeholders() {
        assert!(TEXTS.iter().any(|(l, _)| *l == FALLBACK_LOCALE));
        for (locale, raw) in TEXTS {
            let t: Text = serde_yaml_ng::from_str(raw).unwrap_or_else(|e| panic!("{locale}: {e}"));
            for p in ["{first}", "{more}", "{cmd}"] {
                assert!(t.body.contains(p), "{locale} body lacks {p}");
            }
            assert!(t.more.contains("{n}"), "{locale} more lacks {{n}}");
        }
    }

    #[test]
    fn a_label_is_not_expanded_as_a_placeholder() {
        let b = body("en-US", "mur", "echo {cmd}", 0);
        assert!(b.contains("echo {cmd}"), "{b}");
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
