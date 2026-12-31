//! The command that makes MUR ask again about a call a person refused. The
//! runtime puts it in the reason for a question, and a surface that has to
//! shorten that reason finds it there, so both use this one spelling.

use super::HASH_SHOWN;
use crate::agent_name::validate_agent_name;

const BEFORE_AGENT: &str = "mur agent hitl ";
const BEFORE_HASH: &str = " forget ";

/// Starts the part of a reason that quotes the refused call. The agent wrote
/// that part, so nothing after this is taken for MUR's own words.
pub const REFUSED: &str = " Refused: ";

/// `mur agent hitl <agent> forget <hash>`, with the hash cut as people see it.
pub fn command(agent: &str, action_hash: &str) -> String {
    let hash = action_hash.get(..HASH_SHOWN).unwrap_or(action_hash);
    format!("{BEFORE_AGENT}{agent}{BEFORE_HASH}{hash}")
}

/// The [`command`] MUR put in `reason`, between backquotes. `None` when there
/// is none before [`REFUSED`], or it is not exactly what [`command`] writes.
pub fn command_in(reason: &str) -> Option<&str> {
    let (ours, _) = reason.split_once(REFUSED)?;
    ours.split('`').skip(1).step_by(2).find(|c| is_command(c))
}

fn is_command(s: &str) -> bool {
    s.strip_prefix(BEFORE_AGENT)
        .and_then(|rest| rest.split_once(BEFORE_HASH))
        .is_some_and(|(agent, hash)| {
            validate_agent_name(agent).is_ok()
                && hash.len() == HASH_SHOWN
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn the_command_is_found_in_the_reason_it_was_put_in() {
        let cmd = command("my-agent_2", HASH);
        assert_eq!(cmd, "mur agent hitl my-agent_2 forget 0123456789ab");
        let reason = format!("Asks until you run `{cmd}`.{REFUSED}rm -rf build");
        assert_eq!(command_in(&reason), Some(cmd.as_str()));
    }

    #[test]
    fn the_quoted_call_cannot_supply_a_command() {
        let cmd = command("mur", HASH);
        for reason in [
            format!("Asks until you allow it.{REFUSED}echo `{cmd}`"),
            format!("Asks until you allow it.{REFUSED}x{REFUSED}`{cmd}`"),
            format!("no quoted call, `{cmd}`"),
        ] {
            assert_eq!(command_in(&reason), None, "{reason}");
        }
    }

    #[test]
    fn only_the_exact_command_counts() {
        for cmd in [
            "mur agent hitl mur forget --all",
            "mur agent hitl mur forget 0123456789ab; rm -rf ~",
            "mur agent hitl a b forget 0123456789ab",
            "mur agent hitl mur forget 0123",
        ] {
            assert_eq!(
                command_in(&format!("run `{cmd}`.{REFUSED}ls")),
                None,
                "{cmd}"
            );
        }
    }
}
