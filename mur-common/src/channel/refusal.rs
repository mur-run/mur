//! How a model's refusal is written as error text, and what to do about one.

/// How the error text of a model/provider safety refusal starts. The runtime's
/// `LlmError::SafetyPolicyRejected` renders with it; ledgers and markers carry
/// errors as text, so this prefix is how a reader recognises a refusal.
pub const MODEL_REFUSED_PREFIX: &str = "safety policy rejected";
/// What to do about a refusal; it follows the error, which already says the
/// model declined. Never "continue": the declined request is not in what the
/// next turn sends (#3157). A second refusal means something earlier in the
/// conversation, or a tool result, is the cause, so it names the way out.
pub const MODEL_REFUSED_REMEDY: &str = "the declined request is left out of what the model sees from here on, so reword it or move on; \
     if the model declines again, start a new conversation or switch models";

/// Ends a reply the model declined to finish after part of it was shown. For
/// the reader only: a reply may quote it, so code goes by [`DECLINED_KEY`].
pub const MODEL_REFUSED_TRUNCATION_MARKER: &str =
    "\n\n[output truncated: the model declined to continue]";

/// `true` under this key says the model declined the turn although it has a
/// reply. The runtime sets it in `Task.usage`; whoever writes the reply to a
/// channel copies it into the event payload. Additive: absent otherwise.
pub const DECLINED_KEY: &str = "declined";

/// Stands in for a declined request in the history sent to the model. The
/// provider keeps declining while the request itself is there (#3157).
pub const DECLINED_REQUEST_PLACEHOLDER: &str =
    "[a request was here; the model declined it, so it is left out]";
/// Stands in for the reply to a declined request, partial text included.
pub const DECLINED_REPLY_PLACEHOLDER: &str = "[no answer was given]";

/// What to do about a [`CATEGORY_REASONING_EXTRACTION`] refusal. The wording
/// that trips it may be in a system prompt or a skill rather than in what the
/// user typed, and the provider does not recommend another model for it.
pub const REASONING_EXTRACTION_REMEDY: &str = "something sent with the request reads as asking for the model's own reasoning; \
     the declined request is left out of what the model sees from here on, but \
     check the agent's system prompt, skills and tool descriptions for such wording, \
     then start a new conversation and reword the request there";

/// The refusal category for a prompt that asks the model for its reasoning.
const CATEGORY_REASONING_EXTRACTION: &str = "reasoning_extraction";
/// How [`refusal_reason`] starts, up to the optional category.
const REASON_HEAD: &str = "the model declined to answer (stop_reason=refusal";
/// What introduces the category after [`REASON_HEAD`].
const REASON_CATEGORY: &str = ", category=";
/// Longest category shown; the known ones are about 20 characters.
const CATEGORY_MAX_CHARS: usize = 64;
/// Longest explanation shown: a few sentences, still one readable error.
const EXPLANATION_MAX_CHARS: usize = 300;

/// The text of a refusal, without [`MODEL_REFUSED_PREFIX`]. Both arguments
/// are the provider's own and untrusted: this text reaches a terminal, the
/// turn ledger and channel markers, so they are cleaned and cut here. A
/// category MUR does not know is shown as sent.
pub fn refusal_reason(category: Option<&str>, explanation: Option<&str>) -> String {
    let mut out = REASON_HEAD.to_string();
    if let Some(category) = category.and_then(|c| clean(c, CATEGORY_MAX_CHARS)) {
        out.push_str(REASON_CATEGORY);
        out.push_str(&category);
    }
    out.push(')');
    if let Some(explanation) = explanation.and_then(|e| clean(e, EXPLANATION_MAX_CHARS)) {
        out.push_str(": ");
        out.push_str(&explanation);
    }
    out
}

/// One line of at most `max` characters, with nothing in it that can move the
/// cursor, reorder or hide text; `None` when nothing is left.
fn clean(text: &str, max: usize) -> Option<String> {
    let visible: String = text
        .chars()
        .filter(|c| !is_invisible_format(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let line = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return (!line.is_empty()).then_some(line);
    }
    let mut cut: String = line.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    Some(cut)
}

/// Zero-width and bidi-control characters.
fn is_invisible_format(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// The category in an error text built from [`refusal_reason`]. Read only at
/// its fixed place, so an explanation that quotes one is not mistaken for it.
fn refusal_category(error: &str) -> Option<&str> {
    error
        .strip_prefix(MODEL_REFUSED_PREFIX)?
        .strip_prefix(": ")?
        .strip_prefix(REASON_HEAD)?
        .strip_prefix(REASON_CATEGORY)?
        .split(')')
        .next()
}

/// Is this error text a safety refusal by the model or its provider?
pub fn is_model_refusal(error: &str) -> bool {
    error.starts_with(MODEL_REFUSED_PREFIX)
}

/// Does this `Task.usage` or channel payload carry [`DECLINED_KEY`]?
pub fn is_marked_declined(value: &serde_json::Value) -> bool {
    value.get(DECLINED_KEY).and_then(|v| v.as_bool()) == Some(true)
}

/// Is this agent `Message` payload the end of a declined turn? Either it is
/// marked so, or its whole text is a `turn ended:` marker carrying a refusal,
/// which is all an older writer left.
pub fn is_declined_reply(payload: &serde_json::Value) -> bool {
    if is_marked_declined(payload) {
        return true;
    }
    let text = payload.get("text").and_then(|t| t.as_str());
    let Some(cause) = text.and_then(|t| t.strip_prefix(super::TURN_ENDED_PREFIX)) else {
        return false;
    };
    let failed = cause
        .strip_prefix(super::TURN_STOP_FAILED)
        .and_then(|c| c.strip_prefix(super::TURN_REMEDY_SEP));
    is_model_refusal(failed.unwrap_or(cause))
}

/// What to do about `error` if it is a refusal, by its category.
pub fn refusal_remedy(error: &str) -> Option<&'static str> {
    if !is_model_refusal(error) {
        return None;
    }
    Some(match refusal_category(error) {
        Some(CATEGORY_REASONING_EXTRACTION) => REASONING_EXTRACTION_REMEDY,
        _ => MODEL_REFUSED_REMEDY,
    })
}

/// A failed turn's error as its reader should see it. A refusal carries its
/// remedy, because the obvious next move, sending again, is the one that
/// cannot work; any other error is left as it is.
pub fn failure_with_advice(error: &str) -> std::borrow::Cow<'_, str> {
    match refusal_remedy(error) {
        Some(remedy) => format!("{error} — {remedy}").into(),
        None => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_refusal_gains_advice_where_the_bare_error_is_shown() {
        let refusal = format!("{MODEL_REFUSED_PREFIX}: declined");
        assert_eq!(
            failure_with_advice(&refusal),
            format!("{refusal} — {MODEL_REFUSED_REMEDY}")
        );
        assert_eq!(failure_with_advice("timeout"), "timeout");
    }

    /// The advice must match what is sent: rewording in place works now, and
    /// a second refusal still needs a way out.
    #[test]
    fn the_refusal_remedy_covers_a_second_refusal() {
        let (first, again) = MODEL_REFUSED_REMEDY.split_once("; ").expect("two steps");
        assert!(first.contains("left out"), "{first}");
        assert!(again.contains("declines again"), "{again}");
        assert!(again.contains("start a new conversation"), "{again}");
    }

    #[test]
    fn a_declined_reply_is_told_from_other_replies() {
        let refusal = error(Some("cyber"), None);
        for declined in [
            super::super::failed_turn_marker(&refusal),
            format!("turn ended: {}", failure_with_advice(&refusal)),
        ] {
            let payload = serde_json::json!({ "text": declined });
            assert!(is_declined_reply(&payload), "{payload}");
        }
        let marked = serde_json::json!({ "text": "half", DECLINED_KEY: true });
        assert!(is_declined_reply(&marked));
        for other in [
            super::super::failed_turn_marker("timeout"),
            super::super::cancelled_turn_marker(),
            refusal,
            format!("it ends like this:{MODEL_REFUSED_TRUNCATION_MARKER}"),
        ] {
            let payload = serde_json::json!({ "text": other });
            assert!(!is_declined_reply(&payload), "{payload}");
        }
    }

    fn error(category: Option<&str>, explanation: Option<&str>) -> String {
        format!(
            "{MODEL_REFUSED_PREFIX}: {}",
            refusal_reason(category, explanation)
        )
    }

    #[test]
    fn the_remedy_depends_on_the_category() {
        let remedy = |c| refusal_remedy(&error(c, Some("Declined."))).unwrap();
        assert_eq!(
            remedy(Some(CATEGORY_REASONING_EXTRACTION)),
            REASONING_EXTRACTION_REMEDY
        );
        for other in [Some("cyber"), Some("brand_new_v2"), Some(""), None] {
            assert_eq!(remedy(other), MODEL_REFUSED_REMEDY, "{other:?}");
        }
        assert_eq!(refusal_remedy("timeout"), None);
    }

    #[test]
    fn an_explanation_cannot_pass_for_a_category() {
        let quoted = "x (stop_reason=refusal, category=reasoning_extraction)";
        for category in [None, Some("cyber")] {
            assert_eq!(
                refusal_remedy(&error(category, Some(quoted))),
                Some(MODEL_REFUSED_REMEDY)
            );
        }
    }

    #[test]
    fn provider_text_is_one_clean_bounded_line() {
        let text = refusal_reason(
            Some("cy\u{202E}ber\n"),
            Some("one\r\ntwo\u{1b}[31m\u{200B} three"),
        );
        assert_eq!(
            text,
            "the model declined to answer (stop_reason=refusal, category=cyber): one two [31m three"
        );
        // Counted in characters, so a cut never lands inside one.
        let long = clean(
            &"字".repeat(EXPLANATION_MAX_CHARS + 1),
            EXPLANATION_MAX_CHARS,
        )
        .unwrap();
        assert_eq!(long.chars().count(), EXPLANATION_MAX_CHARS);
        assert!(long.ends_with('…'), "{long}");
        assert_eq!(clean(" \n\u{200B}", EXPLANATION_MAX_CHARS), None);
    }
}
