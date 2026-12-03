use super::*;
use std::collections::HashSet;
use std::path::Path;

/// Best-effort display name for a skill source string: a path like
/// `.../skills/<name>/skill.yaml` → `<name>`; `<name>.yaml` → `<name>`;
/// a bare name → itself.
pub fn skill_display_name(raw: &str) -> String {
    let p = Path::new(raw);
    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
        if stem == "skill"
            && let Some(parent) = p
                .parent()
                .and_then(|d| d.file_name())
                .and_then(|s| s.to_str())
        {
            return parent.to_string();
        }
        return stem.to_string();
    }
    raw.to_string()
}

/// Load this agent's skills as menu candidates. Fail-soft: any read error
/// yields an empty list (the menu just shows built-in commands). Disabled
/// skills are excluded since they are not injected. Loaded at startup
/// (`term.rs`) and re-read after every profile-mutating `/...` command
/// (`slash_cmds::run_manage`), so a mid-session add takes effect immediately.
pub fn load_agent_skills(agent: &str) -> Vec<Candidate> {
    let Ok((_path, profile)) = crate::cmd::agent::load_profile_for_edit(agent) else {
        return Vec::new();
    };
    let disabled: HashSet<&str> = profile.disabled_skills.iter().map(String::as_str).collect();
    let mut out: Vec<Candidate> = Vec::new();
    for s in &profile.installed_skills {
        if disabled.contains(s.name.as_str()) {
            continue;
        }
        out.push(Candidate {
            display: format!("/{}", s.name),
            insert: format!("/{} ", s.name),
            desc: s.description.clone(),
            has_children: false,
        });
    }
    for raw in &profile.skills {
        let name = skill_display_name(raw);
        let display = format!("/{name}");
        if disabled.contains(name.as_str()) || out.iter().any(|c| c.display == display) {
            continue;
        }
        out.push(Candidate {
            display,
            insert: format!("/{name} "),
            desc: String::new(),
            has_children: false,
        });
    }
    out
}

/// If `line` is a leading-slash invocation whose command word matches one of
/// the agent's `skills` (surfaced in the menu as `/name`), return
/// `(skill_name, trailing_args)`. Callers route this to the agent as a skill
/// invocation instead of the "unknown command" branch. Returns `None` for
/// ordinary input or built-in commands.
pub fn matched_skill(line: &str, skills: &[Candidate]) -> Option<(String, String)> {
    let rest = line.trim().strip_prefix('/')?;
    let (word, args) = match rest.split_once(char::is_whitespace) {
        Some((w, a)) => (w, a.trim()),
        None => (rest, ""),
    };
    let want = format!("/{word}");
    skills
        .iter()
        .find(|c| c.display == want)
        .map(|_| (word.to_string(), args.to_string()))
}
