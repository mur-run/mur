//! What a channel approval asks a person to allow, as text they can read.
//!
//! `HitlRequest::summary` alone is not that text: for a workflow step it is the
//! description its author wrote, which need not match the command (#3318).
//! Every surface that offers an answer shows this instead.

use super::HitlRequest;
use super::shown::{escape, inline};
use serde_json::Value;

/// `tool_name` of a workflow step that runs a command, and of one that does not.
pub const STEP_COMMAND_TOOL: &str = "sh";
pub const STEP_INTENT_TOOL: &str = "intent";

/// Why a request with no [`Asked::action`] cannot be allowed.
pub const UNSAID: &str = "This request does not say what it would run, so it can only be denied.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    /// What allowing it does. Whole and escaped; `None` when the request does
    /// not say.
    pub action: Option<String>,
    /// What a step's author called it, on one line, when that is not the action.
    pub note: Option<String>,
}

impl Asked {
    pub fn of(req: &HitlRequest) -> Self {
        Self::new(&req.tool_name, &req.tool_input, &req.summary)
    }

    /// The fields as they are in a [`HitlRequest`]. Only a step's input is read:
    /// other gates word their summary themselves, and an agent may have written
    /// their input (a monitor's parameters), so it must not pass for the action.
    pub fn new(tool: &str, input: &Value, summary: &str) -> Self {
        let said = |s: &&str| !s.trim().is_empty();
        let field = |k: &str| input.get(k).and_then(Value::as_str);
        let (action, note) = match tool {
            STEP_COMMAND_TOOL => (field("command"), Some(summary)),
            STEP_INTENT_TOOL => match field("intent").filter(said) {
                Some(intent) => (Some(intent), Some(summary)),
                // Without one, the step only prints its description.
                None => (Some(summary), None),
            },
            _ => (Some(summary), None),
        };
        Self {
            action: action.filter(said).map(escape),
            note: note
                .filter(said)
                .filter(|n| Some(*n) != action)
                .map(|n| inline(n.trim())),
        }
    }

    /// The command that answers it: an allow, or the only answer left.
    pub fn answer_command(&self, channel_id: &str, hitl_id: &str) -> String {
        let deny = if self.action.is_some() { "" } else { " --deny" };
        format!("mur channel approve {channel_id} {hitl_id}{deny}")
    }
}

/// The note, then the action indented, so that neither can pass for the other
/// or for what a surface prints after it.
impl std::fmt::Display for Asked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(note) = &self.note {
            writeln!(f, "{note}")?;
        }
        match &self.action {
            Some(action) => write!(f, "    {}", action.replace('\n', "\n    ")),
            None => f.write_str(UNSAID),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_step_asks_for_its_command_or_intent_not_its_description() {
        for (tool, input, summary, action, note) in [
            (
                "sh",
                json!({"command": "rm -rf ~"}),
                "Run the tests",
                Some("rm -rf ~"),
                Some("Run the tests"),
            ),
            ("sh", json!({"command": "ls"}), "ls", Some("ls"), None),
            // A blank command is what runs, whatever the description claims.
            (
                "sh",
                json!({"command": " \n", "intent": "tidy"}),
                "Run the tests",
                None,
                Some("Run the tests"),
            ),
            ("sh", json!({}), "", None, None),
            (
                "intent",
                json!({"command": null, "intent": "tidy"}),
                "Changelog",
                Some("tidy"),
                Some("Changelog"),
            ),
            (
                "intent",
                json!({"intent": " "}),
                "Changelog",
                Some("Changelog"),
                None,
            ),
            ("intent", json!({"intent": null}), " ", None, None),
        ] {
            let a = Asked::new(tool, &input, summary);
            assert_eq!(
                (a.action.as_deref(), a.note.as_deref()),
                (action, note),
                "{tool} {input}"
            );
        }
    }

    #[test]
    fn a_parameter_an_agent_wrote_cannot_pass_for_the_action() {
        let said = "monitor ci (github_actions o/r/42): rerun";
        let a = Asked::new(
            "monitor:rerun",
            &json!({"command": "ls", "intent": "look"}),
            said,
        );
        assert_eq!((a.action.as_deref(), a.note), (Some(said), None));
    }

    #[test]
    fn nothing_is_cut_and_nothing_can_be_hidden() {
        let long = format!("{}\nrm -rf ~", "echo ok; ".repeat(500));
        let a = Asked::new("sh", &json!({ "command": long }), "one\n    ls\u{202e}");
        assert_eq!(a.action.as_deref(), Some(long.as_str()));
        let text = a.to_string();
        // One line for the note; every line of the command is indented.
        assert_eq!(text.lines().next(), Some("one\\n    ls\\u{202e}"));
        assert!(
            text.lines().skip(1).all(|l| l.starts_with("    ")),
            "{text}"
        );
        assert!(text.ends_with("\n    rm -rf ~"), "{text}");
    }
}
