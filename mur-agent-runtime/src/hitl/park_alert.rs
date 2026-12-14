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
        let Some(body) = body(&locale, &self.agent, first.label, calls.len() - 1) else {
            warn!(
                batch_id,
                "parked approval not announced: no park alert text parses"
            );
            return false;
        };
        let msg = CompanionMessage {
            // Keyed by batch: one entry per parked batch, and the inbox's
            // `create_new` refuses a second write for the same one.
            id: format!("{TEMPLATE_ID}-{batch_id}"),
            situation: Situation::ApprovalWaiting,
            template_id: TEMPLATE_ID.to_string(),
            body,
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

    /// #2839: take back the entry [`Self::announce`] wrote for `batch_id`,
    /// now that no call of the batch is waiting. An entry that is already
    /// gone (a background park writes none; the user may have cleared it) is
    /// fine. A failure only logs: it must never touch the approval outcome.
    pub fn retract(&self, batch_id: &str) {
        let path = self.inbox_dir.join(format!("{TEMPLATE_ID}-{batch_id}.md"));
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                warn!(error = %e, batch_id, "parked approval notice could not be retracted");
            }
        }
    }
}

/// #2839: removes a parked batch's inbox entry when the batch is over, even
/// if the ask is cancelled mid-wait. Created once per `BatchGate::ask`; a batch
/// that never parked wrote no entry, which `retract` treats as nothing to do.
pub struct RetractOnDrop<'a> {
    pub parking: &'a super::parked::Parking,
    pub batch_id: String,
}

impl Drop for RetractOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(alert) = self.parking.alert() {
            alert.retract(&self.batch_id);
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

/// Pick the embedded wording for `locale` from `texts`: exact match, then
/// the same language, then [`FALLBACK_LOCALE`] — the same chain as
/// `mur_common::companion::voice_template::resolve_locale`. A chosen text
/// that does not parse falls back to [`FALLBACK_LOCALE`]; `None` only when
/// that one is missing or broken too, which the tests rule out for the
/// embedded set. Never panics: a broken text costs the notification, not
/// the runtime.
fn text_in(texts: &[(&str, &str)], locale: &str) -> Option<Text> {
    let lang = |l: &str| {
        l.split(['-', '_'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
    };
    let want = lang(locale);
    let parse = |raw: &str, l: &str| match serde_yaml_ng::from_str::<Text>(raw) {
        Ok(t) => Some(t),
        Err(e) => {
            warn!(error = %e, locale = l, "park alert text does not parse");
            None
        }
    };
    let fallback = || {
        texts
            .iter()
            .find(|(l, _)| *l == FALLBACK_LOCALE)
            .and_then(|(l, raw)| parse(raw, l))
    };
    texts
        .iter()
        .find(|(l, _)| l.eq_ignore_ascii_case(locale))
        .or_else(|| texts.iter().find(|(l, _)| lang(l) == want))
        .and_then(|(l, raw)| parse(raw, l))
        .or_else(fallback)
}

/// Expand `{name}` placeholders in ONE left-to-right pass. A substituted
/// value is never scanned again, so caller data (a label, the command, the
/// rendered `more` line) cannot expand a placeholder that happens to appear
/// in it. A `{` that does not open a known `{name}` is copied as-is and the
/// scan resumes right after it, so a nested `{{first}}` keeps only its outer
/// braces: it renders as `{<first>}`. There is no brace escaping; this only
/// applies to the embedded template, never to a substituted value.
fn render(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let tail = &rest[open..];
        let hit = tail.find('}').and_then(|close| {
            let name = &tail[1..close];
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (close, *v))
        });
        match hit {
            Some((close, v)) => {
                out.push_str(v);
                rest = &tail[close + 1..];
            }
            None => {
                out.push('{');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The notification text. Names the first call, counts the rest, and gives
/// the command that lists them from any terminal. `None` only when no
/// embedded text parses (see [`text_in`]).
pub fn body(locale: &str, agent: &str, first: &str, more: usize) -> Option<String> {
    let t = text_in(TEXTS, locale)?;
    let more = match more {
        0 => String::new(),
        n => render(&t.more, &[("n", &n.to_string())]),
    };
    let cmd = mur_common::hitl::pending_command(agent);
    Some(render(
        &t.body,
        &[("first", first), ("more", &more), ("cmd", &cmd)],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body_ok(locale: &str, agent: &str, first: &str, more: usize) -> String {
        body(locale, agent, first, more).expect("embedded text parses")
    }

    #[test]
    fn body_names_the_first_call_and_counts_the_rest() {
        let b = body_ok("en-US", "mur", "bash: ls", 2);
        assert!(b.contains("bash: ls (+2 more)"), "{b}");
        assert!(b.contains("mur agent hitl mur pending"), "{b}");
        let b = body_ok("en-US", "mur", "bash: ls", 0);
        assert!(!b.contains("more"), "{b}");
    }

    #[test]
    fn body_follows_a_chinese_locale() {
        let b = body_ok("zh-TW", "mur", "bash: ls", 1);
        assert!(b.contains("另有 1 個"), "{b}");
        assert!(b.contains("mur agent hitl mur pending"), "{b}");
    }

    #[test]
    fn locale_falls_back_by_language_then_to_english() {
        assert!(body_ok("zh-CN", "mur", "x", 0).starts_with("審批"));
        assert!(body_ok("zh_TW", "mur", "x", 0).starts_with("審批"));
        assert!(body_ok("fr-FR", "mur", "x", 0).starts_with("Approval"));
        assert!(body_ok("", "mur", "x", 0).starts_with("Approval"));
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
        for p in ["{first}", "{more}", "{cmd}", "{n}"] {
            let label = format!("echo {p}");
            for more in [0, 2] {
                let b = body_ok("en-US", "mur", &label, more);
                assert!(b.contains(&label), "{p} in label, more={more}: {b}");
            }
        }
    }

    #[test]
    fn render_never_rescans_a_substituted_value() {
        // A value carrying another placeholder — e.g. a `more` line or a
        // command containing `{first}` — stays literal.
        let vars = [("more", "{first}"), ("cmd", "{more}"), ("first", "X")];
        assert_eq!(render("{first}|{more}|{cmd}", &vars), "X|{first}|{more}");
        assert_eq!(render("a {unknown} {", &vars), "a {unknown} {");
    }

    #[test]
    fn render_keeps_an_unknown_outer_brace_and_expands_the_inner_name() {
        // Documented behaviour for nested braces: the outer pair is not a
        // known name, so it is kept; the inner `{first}` still expands once.
        let vars = [("first", "X"), ("cmd", "{first}")];
        assert_eq!(render("{{first}}", &vars), "{X}");
        assert_eq!(render("{{cmd}}", &vars), "{{first}}");
        assert_eq!(render("{ {first} }", &vars), "{ X }");
    }

    #[test]
    fn a_broken_text_falls_back_and_never_panics() {
        let good = TEXTS.iter().find(|(l, _)| *l == FALLBACK_LOCALE).unwrap().1;
        let broken = [("zh-TW", "body: ["), (FALLBACK_LOCALE, good)];
        let t = text_in(&broken, "zh-TW").expect("falls back to en-US");
        assert!(t.body.starts_with("Approval"), "{}", t.body);
        assert!(text_in(&[("zh-TW", "body: [")], "zh-TW").is_none());
        let both_broken = [("zh-TW", "body: ["), (FALLBACK_LOCALE, "body: [")];
        assert!(text_in(&both_broken, "zh-TW").is_none());
        assert!(text_in(&both_broken, FALLBACK_LOCALE).is_none());
        assert!(text_in(&[], "en-US").is_none());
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
