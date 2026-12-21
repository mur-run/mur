//! Operator-facing warning for [`Fleet::undeclared_step_refs`]: a procedure
//! step whose task names a step it does not depend on, so that step's output
//! never reaches it. Warn-only — the match is a heuristic on free text and
//! must never stop a fleet from loading or running.

use std::io::Write;
use std::path::Path;

use mur_common::fleet::Fleet;

/// [`super::store::load_fleet`] for the run paths: loads once and warns once
/// per run, not once per iteration.
pub(super) fn load_fleet_for_run(mur_home: &Path, name: &str) -> anyhow::Result<Fleet> {
    let fleet = super::store::load_fleet(mur_home, name)?;
    warn_undeclared_step_refs(&fleet);
    Ok(fleet)
}

/// Writes one warning line per offending step to stderr.
pub(super) fn warn_undeclared_step_refs(fleet: &Fleet) {
    write_undeclared_step_refs(fleet, &mut std::io::stderr());
}

/// [`warn_undeclared_step_refs`] into `out`, so tests can read the text.
/// Only `out` is written: the CLI's tracing subscriber also goes to stderr,
/// so a `tracing::warn!` here would print every warning twice.
pub(super) fn write_undeclared_step_refs(fleet: &Fleet, out: &mut dyn Write) {
    for r in fleet.undeclared_step_refs() {
        let missing = r.missing.join(", ");
        let pronoun = if r.missing.len() == 1 { "it" } else { "them" };
        let output = if r.missing.len() == 1 {
            "that output"
        } else {
            "their output"
        };
        // A closed stderr is not worth failing the command over.
        let _ = writeln!(
            out,
            "warning: fleet '{}': step `{}` mentions {missing} in its task but does not list \
             {pronoun} in depends_on, so it will not receive {output} — add {pronoun} to depends_on \
             if it needs {pronoun}, or ignore this if the mention is ordinary prose{}",
            fleet.name,
            r.step,
            mutual_note(&r.step, &r.mutual)
        );
    }
}

/// Extra clause when two steps mention each other: adding both suggested
/// edges would make a cycle.
fn mutual_note(step: &str, mutual: &[String]) -> String {
    mutual
        .iter()
        .map(|m| {
            format!(
                " (`{step}` and `{m}` mention each other: add at most one of the two edges, \
                 or the procedure gets a cycle)"
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(yaml: &str) -> String {
        let f: Fleet = serde_yaml::from_str(yaml).unwrap();
        let mut buf = Vec::new();
        write_undeclared_step_refs(&f, &mut buf);
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn names_fleet_step_and_missing_ids() {
        let out = render(
            "name: mk\nchannel_id: fleet-mk\nmembers: [a]\nprocedure:\n  - {id: tally-1, member: a}\n  - {id: tally-2, member: a, task: 'If tally-1 says PASS'}\n",
        );
        assert_eq!(out.lines().count(), 1, "{out}");
        assert!(out.contains("fleet 'mk'"), "{out}");
        assert!(out.contains("step `tally-2` mentions tally-1"), "{out}");
        assert!(
            out.contains("add it to depends_on if it needs it,"),
            "{out}"
        );
    }

    #[test]
    fn clean_procedure_writes_nothing() {
        let out = render(
            "name: mk\nchannel_id: fleet-mk\nmembers: [a]\nprocedure:\n  - {id: p1, member: a}\n  - {id: p2, member: a, depends_on: [p1], task: 'read p1'}\n",
        );
        assert!(out.is_empty(), "{out}");
    }

    #[test]
    fn several_missing_ids_use_plural() {
        let out = render(
            "name: mk\nchannel_id: fleet-mk\nmembers: [a]\nprocedure:\n  - {id: p1, member: a}\n  - {id: p2, member: a}\n  - {id: s, member: a, task: 'p1 and p2'}\n",
        );
        assert!(
            out.contains("mentions p1, p2 in its task but does not list them"),
            "{out}"
        );
        assert!(
            out.contains("add them to depends_on if it needs them"),
            "{out}"
        );
        assert!(!out.contains("add it to"), "{out}");
    }

    #[test]
    fn mutual_mention_warns_about_the_cycle() {
        let out = render(
            "name: mk\nchannel_id: fleet-mk\nmembers: [a]\nprocedure:\n  - {id: x, member: a, task: 'see y'}\n  - {id: y, member: a, task: 'see x'}\n",
        );
        assert_eq!(out.lines().count(), 2, "{out}");
        assert!(out.contains("`x` and `y` mention each other"), "{out}");
        assert!(out.contains("cycle"), "{out}");
    }
}
