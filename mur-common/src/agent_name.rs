//! Canonical agent-name validation. Used by both `mur agent create` (CLI) and
//! the `/api/v1/agents/{name}` HTTP routes so the two surfaces never disagree
//! on what names are valid.

use std::fmt;
use std::path::Path;

pub const MAX_AGENT_NAME_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentNameError {
    Empty,
    TooLong { max: usize, actual: usize },
    InvalidChar(char),
    LeadingDash,
    ContainsTraversal,
}

impl fmt::Display for AgentNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "agent name must not be empty"),
            Self::TooLong { max, actual } => {
                write!(f, "agent name is {actual} chars; max is {max}")
            }
            Self::InvalidChar(c) => write!(
                f,
                "agent name contains invalid character {c:?} \
                 (allowed: ASCII letters, digits, '-', '_')"
            ),
            Self::LeadingDash => write!(
                f,
                "agent name must not start with '-' (parses as a CLI flag)"
            ),
            Self::ContainsTraversal => {
                write!(f, "agent name must not contain '..' (path traversal)")
            }
        }
    }
}

impl std::error::Error for AgentNameError {}

/// Validate an agent name from any caller (HTTP path param, CLI argument,
/// import file). Returns `Ok(())` if the name is safe to use as a directory
/// component under `~/.mur/agents/`.
pub fn validate_agent_name(name: &str) -> Result<(), AgentNameError> {
    if name.is_empty() {
        return Err(AgentNameError::Empty);
    }
    if name.len() > MAX_AGENT_NAME_LEN {
        return Err(AgentNameError::TooLong {
            max: MAX_AGENT_NAME_LEN,
            actual: name.len(),
        });
    }
    if name.starts_with('-') {
        return Err(AgentNameError::LeadingDash);
    }
    if name.contains("..") {
        return Err(AgentNameError::ContainsTraversal);
    }
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_') {
            return Err(AgentNameError::InvalidChar(c));
        }
    }
    Ok(())
}

/// How a typed agent name resolves against the on-disk agent directories.
#[derive(Debug, PartialEq, Eq)]
pub enum NameMatch {
    /// Exact spelling, or the only case-insensitive match.
    Found(String),
    /// No directory matches, even folded.
    Missing,
    /// Several case variants and none spelled exactly like the input (only
    /// possible on a case-sensitive filesystem). Picking one would act on
    /// whichever `read_dir` lists first, so callers must refuse.
    Ambiguous(Vec<String>),
}

/// Directory names under `agents/` that hold a `profile.yaml`. Always the
/// listing, never a path probe: on a case-insensitive filesystem a probe
/// succeeds for any casing and hands the typed spelling back (#2208).
pub fn agent_dir_names(home: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(home.join(crate::paths::AGENTS)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().join(crate::profile_write::PROFILE_FILE).is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

/// The selection rule shared by every agent-name resolver (CLAUDE.md rule
/// 10): an exact spelling wins, otherwise exactly one folded match.
pub fn match_agent_name(names: &[String], typed: &str) -> NameMatch {
    if names.iter().any(|n| n == typed) {
        return NameMatch::Found(typed.to_string());
    }
    let mut folded: Vec<String> = names
        .iter()
        .filter(|n| n.eq_ignore_ascii_case(typed))
        .cloned()
        .collect();
    match folded.len() {
        0 => NameMatch::Missing,
        1 => NameMatch::Found(folded.remove(0)),
        _ => NameMatch::Ambiguous(folded),
    }
}

/// Do `a` and `b` name the same agent, by [`match_agent_name`]?
///
/// Identical spellings always do. Otherwise both must resolve to the same
/// directory: `Mur` is `mur` when `mur` is the only case variant, but not
/// when `Mur` and `mur` are two agents (a case-sensitive filesystem), and
/// never when either spelling is missing or ambiguous. Anything that hands
/// out or checks one agent's authority by name must decide with this, not
/// with a bare case-folded comparison (#2560).
pub fn same_agent(names: &[String], a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    matches!(
        (match_agent_name(names, a), match_agent_name(names, b)),
        (NameMatch::Found(x), NameMatch::Found(y)) if x == y
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_typical_names() {
        for name in ["alpha", "support_bot", "agent-1", "research_v2", "a", "X"] {
            assert!(
                validate_agent_name(name).is_ok(),
                "expected {name} to be valid"
            );
        }
    }

    #[test]
    fn rejects_empty() {
        assert_eq!(validate_agent_name(""), Err(AgentNameError::Empty));
    }

    #[test]
    fn rejects_traversal() {
        assert_eq!(
            validate_agent_name(".."),
            Err(AgentNameError::ContainsTraversal)
        );
        assert_eq!(
            validate_agent_name("a..b"),
            Err(AgentNameError::ContainsTraversal)
        );
    }

    #[test]
    fn rejects_path_separators_and_other_specials() {
        for bad in ["a/b", "a\\b", "a b", "a.b", "a:b", "a$b", "a@b", "a\0b"] {
            let err = validate_agent_name(bad).unwrap_err();
            // Specifically expect InvalidChar (not Empty / TooLong / etc.)
            assert!(
                matches!(err, AgentNameError::InvalidChar(_)),
                "expected InvalidChar for {bad:?}, got {err:?}",
            );
        }
    }

    #[test]
    fn rejects_unicode_lookalikes() {
        // Cyrillic 'а' (U+0430) vs ASCII 'a' (U+0061)
        assert!(matches!(
            validate_agent_name("аlpha").unwrap_err(),
            AgentNameError::InvalidChar(_)
        ));
    }

    #[test]
    fn rejects_leading_dash() {
        assert_eq!(validate_agent_name("-rf"), Err(AgentNameError::LeadingDash));
    }

    #[test]
    fn rejects_too_long() {
        let long = "a".repeat(MAX_AGENT_NAME_LEN + 1);
        assert!(matches!(
            validate_agent_name(&long).unwrap_err(),
            AgentNameError::TooLong { .. }
        ));
    }

    #[test]
    fn accepts_max_length() {
        let max = "a".repeat(MAX_AGENT_NAME_LEN);
        assert!(validate_agent_name(&max).is_ok());
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn same_agent_folds_case_only_when_one_variant_exists() {
        let one = names(&["mur", "orchestrator"]);
        assert!(same_agent(&one, "mur", "mur"));
        assert!(same_agent(&one, "Mur", "mur"));
        assert!(same_agent(&one, "mur", "MUR"));
        assert!(!same_agent(&one, "mur", "orchestrator"));
        assert!(!same_agent(&one, "mur", "mu"));
    }

    /// #2560 review: on a case-sensitive filesystem `mur` and `Mur` are two
    /// agents, so neither spelling may stand for the other.
    #[test]
    fn same_agent_keeps_case_variants_apart() {
        let two = names(&["mur", "Mur"]);
        assert!(same_agent(&two, "mur", "mur"));
        assert!(same_agent(&two, "Mur", "Mur"));
        assert!(!same_agent(&two, "mur", "Mur"));
        assert!(!same_agent(&two, "Mur", "mur"));
        // `MUR` is ambiguous between them, so it is neither.
        assert!(!same_agent(&two, "MUR", "mur"));
        assert!(!same_agent(&two, "MUR", "Mur"));
    }

    #[test]
    fn same_agent_needs_a_listing_to_fold() {
        assert!(same_agent(&[], "ghost", "ghost"));
        assert!(!same_agent(&[], "ghost", "Ghost"));
    }

    #[test]
    fn agent_dir_names_lists_only_profiled_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let agents = tmp.path().join("agents");
        std::fs::create_dir_all(agents.join("mur")).unwrap();
        std::fs::write(agents.join("mur/profile.yaml"), "").unwrap();
        std::fs::create_dir_all(agents.join("stray")).unwrap();
        assert_eq!(agent_dir_names(tmp.path()), names(&["mur"]));
    }
}
