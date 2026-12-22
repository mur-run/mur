//! Operator-facing warning for [`Fleet::undeclared_step_refs`]: a procedure
//! step whose task names a step it does not depend on, so that step's output
//! never reaches it. Warn-only — the match is a heuristic on free text and
//! must never stop a fleet from loading or running.
//!
//! The warning goes to stderr and, once per run, into the fleet's channel:
//! an unattended run (autorun, `fleet_run`) has nobody reading stderr (#2993).

use std::io::Write;
use std::path::Path;

use mur_common::fleet::Fleet;

/// [`super::store::load_fleet`] for the run paths: loads once and warns once
/// per run, not once per iteration — on stderr and in the fleet's channel.
pub(super) fn load_fleet_for_run(mur_home: &Path, name: &str) -> anyhow::Result<Fleet> {
    let fleet = super::store::load_fleet(mur_home, name)?;
    report_undeclared_step_refs(
        mur_home,
        &fleet,
        &mut std::io::stderr(),
        &mut std::io::stderr(),
    );
    Ok(fleet)
}

/// Writes the warning to `out` and, when there is one, posts it to the
/// fleet's channel as one note: the same text, minus the trailing newline. A refused note is said on `report`, never
/// an error: the run goes on either way.
fn report_undeclared_step_refs(
    mur_home: &Path,
    fleet: &Fleet,
    out: &mut dyn Write,
    report: &mut dyn Write,
) {
    let mut text = Vec::new();
    write_undeclared_step_refs(fleet, &mut text);
    if text.is_empty() {
        return;
    }
    // A closed stderr is not worth failing the command over.
    let _ = out.write_all(&text);
    let text = String::from_utf8_lossy(&text);
    super::plan::note_or_report(
        mur_home,
        &fleet.channel_id,
        "undeclared-depends_on",
        text.trim_end(),
        report,
    );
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

    /// A real fleet channel under a temp home, plus a fleet bound to it whose
    /// procedure is `procedure`.
    fn fleet_with_channel(procedure: &str) -> (tempfile::TempDir, Fleet) {
        let tmp = tempfile::tempdir().unwrap();
        let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
        let ch = svc
            .create_for_fleet(
                "mk",
                "a",
                &["a".into()],
                mur_channel::service::ChannelOwner::Legacy,
            )
            .unwrap();
        let yaml = format!(
            "name: mk\nchannel_id: {}\nmembers: [a]\nprocedure:\n{procedure}",
            ch.id
        );
        (tmp, serde_yaml::from_str(&yaml).unwrap())
    }

    /// Every text-bearing event in the channel. Each one must be a
    /// control-plane note: a regression to a plain message fails here.
    fn channel_notes(home: &Path, channel_id: &str) -> Vec<String> {
        mur_channel::ChannelService::open(home)
            .unwrap()
            .load_events(channel_id)
            .unwrap()
            .iter()
            .filter_map(|e| {
                let text = e.payload.get("text").and_then(|t| t.as_str())?;
                assert_eq!(e.kind, mur_common::channel::EventKind::Note, "{text}");
                assert_eq!(e.actor, mur_common::channel::ChannelActor::System, "{text}");
                Some(text.to_owned())
            })
            .collect()
    }

    /// #2993: the run-time warning reaches the channel as one note whose text
    /// is the stderr text with its trailing newline trimmed.
    #[test]
    fn findings_post_one_channel_note_matching_stderr() {
        let _env = mur_common::test_env::EnvGuard::unset(["MUR_CHANNEL_REQUIRE_SIG"]);
        let (tmp, fleet) = fleet_with_channel(
            "  - {id: x, member: a, task: 'see y'}\n  - {id: y, member: a, task: 'see x'}\n",
        );
        let (mut out, mut report) = (Vec::new(), Vec::new());
        report_undeclared_step_refs(tmp.path(), &fleet, &mut out, &mut report);
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.lines().count(), 2, "{out}");
        assert!(report.is_empty(), "{}", String::from_utf8_lossy(&report));
        assert_eq!(
            channel_notes(tmp.path(), &fleet.channel_id),
            vec![out.trim_end().to_owned()],
            "one note, stderr text minus its trailing newline"
        );
    }

    #[test]
    fn clean_procedure_posts_nothing() {
        let _env = mur_common::test_env::EnvGuard::unset(["MUR_CHANNEL_REQUIRE_SIG"]);
        let (tmp, fleet) = fleet_with_channel(
            "  - {id: p1, member: a}\n  - {id: p2, member: a, depends_on: [p1], task: 'read p1'}\n",
        );
        let (mut out, mut report) = (Vec::new(), Vec::new());
        report_undeclared_step_refs(tmp.path(), &fleet, &mut out, &mut report);
        assert!(out.is_empty() && report.is_empty());
        assert!(channel_notes(tmp.path(), &fleet.channel_id).is_empty());
    }

    /// A refused note keeps the stderr warning and says why the note is
    /// missing; it never fails the run.
    #[test]
    fn refused_note_still_warns_on_stderr() {
        let mut env = mur_common::test_env::EnvGuard::unset(["MUR_CHANNEL_REQUIRE_SIG"]);
        env.set_var("MUR_CHANNEL_REQUIRE_SIG", "1");
        let (tmp, fleet) = fleet_with_channel(
            "  - {id: t1, member: a}\n  - {id: t2, member: a, task: 'If t1 says PASS'}\n",
        );
        let (mut out, mut report) = (Vec::new(), Vec::new());
        report_undeclared_step_refs(tmp.path(), &fleet, &mut out, &mut report);
        assert!(String::from_utf8_lossy(&out).contains("step `t2` mentions t1"));
        let said = String::from_utf8_lossy(&report);
        assert!(
            said.contains("could not record undeclared-depends_on note")
                && said.contains(&fleet.channel_id),
            "{said}"
        );
        assert!(channel_notes(tmp.path(), &fleet.channel_id).is_empty());
    }
}
