use super::*;

fn hitl(words: &[&str]) -> Result<(String, AgentHitlAction), String> {
    let argv = [&["mur", "agent", "hitl"], words].concat();
    let cli = Cli::try_parse_from(argv).map_err(|e| e.to_string())?;
    let Commands::Agent {
        action: AgentAction::Hitl { agent, action },
    } = cli.command
    else {
        panic!("not `agent hitl`");
    };
    Ok((agent, action))
}

/// #3043: `reviewer` is a common agent name, so no `hitl` subcommand may
/// take it — the word after `hitl` must reach the AGENT positional.
#[test]
fn an_agent_named_reviewer_reaches_every_action() {
    let actions: [&[&str]; 10] = [
        &["list"],
        &["releases"],
        &["pending"],
        &["approve", "0199"],
        &["deny", "0199"],
        &["forget", "--all"],
        &["shadow-report", "baseline"],
        &["undo", "0199"],
        &["reviewer-status"],
        &["reviewer-eval", "some-model"],
    ];
    for action in actions {
        let words = [&["reviewer"], action].concat();
        let (agent, _) = hitl(&words).unwrap_or_else(|e| panic!("{words:?}: {e}"));
        assert_eq!(agent, "reviewer", "{words:?}");
    }
}
