//! What a fleet's `done_when` string means.
//!
//! Three policies answer one question — "when is this fleet finished?" — and
//! the stored form is a single string so `fleet.yaml` keeps one field per
//! question. Parsing lives here rather than in `loop_run.rs` so the read side
//! (lenient: an unrecognised value means "ask the router", which keeps legacy
//! fleets loading) and the write side (strict: `settings.rs` rejects anything
//! outside the three forms) share one vocabulary.

use mur_common::fleet::Fleet;

/// The `done_when` sentinel selecting [`DonePolicy::QueueEmpty`].
pub const DONE_WHEN_QUEUE_EMPTY: &str = "queue-empty";

/// Prefix selecting [`DonePolicy::Marker`].
pub(crate) const MARKER_PREFIX: &str = "marker:";

/// How the guarded loop decides a fleet's goal is achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DonePolicy<'a> {
    /// Ask the router DONE/CONTINUE each iteration. The fallback: an empty
    /// criterion, or any legacy free-text one.
    Router,
    /// Stop as soon as an iteration finds no queued job. Deterministic and
    /// needs no cooperation from any agent. A run given its own goal does that
    /// once first, after the queued jobs.
    QueueEmpty,
    /// Converge when an agent emits this text as a whole line.
    Marker(&'a str),
}

/// The marker that ends a research run. A fleet that converges on it promises
/// a sourced report, so a report citing numbers it never lists does not count.
pub const RESEARCH_MARKER: &str = "RESEARCH_COMPLETE";

/// The citation numbers that keep `text` from ending a run on `marker`.
/// Always empty for any marker but [`RESEARCH_MARKER`]: other fleets' reports
/// make no promise about sources.
pub(crate) fn unsourced_citations(text: &str, marker: &str) -> Vec<u32> {
    if marker == RESEARCH_MARKER {
        super::citations::missing_sources(text)
    } else {
        Vec::new()
    }
}

/// Classify a stored `done_when`. Unrecognised values are [`DonePolicy::Router`]
/// rather than an error: `mur-common`'s own serde fixture carries
/// `done_when: 'all_tasks_done'`, and fleets written before this vocabulary
/// existed must keep loading.
pub fn done_policy(done_when: &str) -> DonePolicy<'_> {
    if let Some(marker) = done_marker(done_when) {
        return DonePolicy::Marker(marker);
    }
    if done_when.trim() == DONE_WHEN_QUEUE_EMPTY {
        return DonePolicy::QueueEmpty;
    }
    DonePolicy::Router
}

/// What is wrong with the `done_when` of a fleet the daemon would start on a
/// schedule, or `None` when nothing is, or when it has no schedule. With
/// nobody watching, the loop must be able to check the rule itself instead of
/// asking a model whether the work is finished (#3312).
///
/// Judged on the rule a run would really use: a deep-research fleet that
/// leaves it empty runs on the research marker, so it passes.
pub(crate) fn unchecked_schedule(fleet: &Fleet) -> Option<String> {
    let mut fleet = fleet.clone();
    crate::cmd::deep_research::setup::default_run_done_when(&mut fleet);
    let lc = fleet.loop_cfg?;
    let scheduled = lc.trigger.starts_with("cron:") || lc.trigger.starts_with("interval:");
    if !scheduled || done_policy(&lc.done_when) != DonePolicy::Router {
        return None;
    }
    Some(match lc.done_when.trim() {
        "" => "done_when is empty".to_string(),
        other => format!("done_when {other:?} is not a rule the loop can check"),
    })
}

/// Why the daemon will not start `fleet` on its schedule, with the command
/// that fixes it. `None` when its `done_when` does not stand in the way.
pub fn autorun_refusal(fleet: &Fleet) -> Option<String> {
    let problem = unchecked_schedule(fleet)?;
    Some(format!(
        "{problem}, so only a model could decide when it is finished. Fix: `mur fleet set-loop {} \
         --done-when {MARKER_PREFIX}DONE`, or `--done-when {DONE_WHEN_QUEUE_EMPTY}` if it only runs \
         queued jobs{}",
        fleet.name,
        short_report_note(fleet)
    ))
}

/// The catch in choosing a marker, worded to follow that choice: a final report
/// under the fleet's minimum length does not end the run, so a fleet that
/// reports briefly can pay for the same work until a limit stops it. Empty when
/// the fleet has that check turned off.
pub(super) fn short_report_note(fleet: &Fleet) -> String {
    match super::loop_run::synth::min_synthesis_chars(fleet) {
        0 => String::new(),
        min => format!(
            ". With a marker, a final report under {min} characters does not end the run, which \
             can then repeat until a limit stops it: add `--min-synthesis-chars 0` if its reports \
             are that short"
        ),
    }
}

/// [`autorun_refusal`] as one line, for a command that saves a fleet as it was
/// given: an import or an accepted proposal keeps such a schedule, so it says
/// that nothing will start.
pub(super) fn schedule_warning(fleet: &Fleet) -> Option<String> {
    autorun_refusal(fleet).map(|why| format!("⚠ its schedule will not start it: {why}"))
}

/// A structured `done_when` marker predicate: `marker:<TEXT>` means "converge
/// when a member emits `<TEXT>` as a sentinel (its own line) in the channel".
/// Returns the (trimmed, non-empty) marker text, or None for an empty /
/// non-`marker:` criterion (→ router fallback).
/// Machine-checkable convergence: deterministic and LLM-independent, vs. trusting
/// the router's free-text self-assessment.
///
/// Strips the prefix from the *trimmed* input — a hand-edited
/// `done_when: " marker:X"` must classify the same way here as it does in the
/// Hub's `parseDonePolicy` (which trims first), or the UI shows a policy the
/// loop isn't actually using.
pub fn done_marker(done_when: &str) -> Option<&str> {
    done_when
        .trim()
        .strip_prefix(MARKER_PREFIX)
        .map(str::trim)
        .filter(|m| !m.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn done_marker_parses_structured_criterion() {
        assert_eq!(done_marker("marker:FLEET_DONE"), Some("FLEET_DONE"));
        assert_eq!(done_marker("marker:  SHIPPED  "), Some("SHIPPED")); // trimmed
        assert_eq!(done_marker("marker:"), None); // empty
        assert_eq!(done_marker("marker:   "), None); // whitespace only
        assert_eq!(done_marker("all tasks closed"), None); // free text → router fallback
        assert_eq!(done_marker(""), None);
        // Leading whitespace before the prefix (a hand-edited fleet.yaml) must
        // still classify as a marker — matches the Hub's `parseDonePolicy`,
        // which trims before checking the prefix.
        assert_eq!(done_marker("  marker:FLEET_DONE"), Some("FLEET_DONE"));
    }

    #[test]
    fn done_policy_maps_the_three_forms_and_treats_legacy_values_as_router() {
        assert_eq!(done_policy("marker:DONE"), DonePolicy::Marker("DONE"));
        assert_eq!(done_policy(DONE_WHEN_QUEUE_EMPTY), DonePolicy::QueueEmpty);
        assert_eq!(done_policy("  queue-empty  "), DonePolicy::QueueEmpty);
        assert_eq!(done_policy(""), DonePolicy::Router);
        // mur-common's serde fixture carries exactly this shape; it must keep
        // meaning "ask the router" rather than erroring or half-matching.
        assert_eq!(done_policy("all_tasks_done"), DonePolicy::Router);
    }

    fn fleet(name: &str, rest: &str) -> Fleet {
        serde_yaml_ng::from_str(&format!("name: {name}\nchannel_id: c\n{rest}")).unwrap()
    }

    #[test]
    fn a_schedule_needs_a_done_when_the_loop_can_check() {
        for trigger in ["cron:0 9 * * *", "interval:30m"] {
            for bad in ["", "  ", "all_tasks_done", "marker:"] {
                let yaml = format!("loop: {{trigger: '{trigger}', done_when: '{bad}'}}\n");
                let why = autorun_refusal(&fleet("docs", &yaml))
                    .unwrap_or_else(|| panic!("{trigger} with {bad:?} must be refused"));
                assert!(
                    why.contains("`mur fleet set-loop docs --done-when marker:DONE`"),
                    "the fix must be a command to copy: {why}"
                );
                // Fixed steps do not help: the router is still asked whether
                // to go round again.
                let steps = "procedure:\n  - {id: s, member: a, task: one}\n";
                assert!(autorun_refusal(&fleet("docs", &format!("{yaml}{steps}"))).is_some());
            }
            for good in ["marker:DONE", "queue-empty"] {
                let yaml = format!("loop: {{trigger: '{trigger}', done_when: '{good}'}}\n");
                assert_eq!(autorun_refusal(&fleet("docs", &yaml)), None);
            }
        }
    }

    /// Copying the fix must not swap one run that never ends for another.
    #[test]
    fn the_fix_says_how_long_a_marker_report_must_be() {
        let why = |min: &str| {
            let yaml = format!("loop: {{trigger: 'interval:30m'{min}}}\n");
            autorun_refusal(&fleet("docs", &yaml)).unwrap()
        };
        let default = why("");
        assert!(default.contains("under 200 characters"), "{default}");
        assert!(default.contains("`--min-synthesis-chars 0`"), "{default}");
        assert!(why(", min_synthesis_chars: 500").contains("under 500 characters"));
        assert!(!why(", min_synthesis_chars: 0").contains("--min-synthesis-chars"));
    }

    #[test]
    fn a_fleet_nothing_starts_on_its_own_is_not_refused() {
        assert_eq!(autorun_refusal(&fleet("docs", "")), None);
        assert_eq!(
            autorun_refusal(&fleet("docs", "loop: {trigger: manual}\n")),
            None
        );
    }

    /// A run gives this fleet the research marker when it has no rule of its
    /// own, so refusing it would stop a schedule that ends properly.
    #[test]
    fn an_empty_done_when_on_the_research_fleet_is_judged_as_its_run_would_be() {
        let yaml = "loop: {trigger: 'cron:0 9 * * *'}\n";
        assert_eq!(autorun_refusal(&fleet("deep-research", yaml)), None);
        let free_text = "loop: {trigger: 'cron:0 9 * * *', done_when: when it looks finished}\n";
        assert!(autorun_refusal(&fleet("deep-research", free_text)).is_some());
    }
}
