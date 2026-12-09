use super::*;
use std::path::Path;

impl MenuContext {
    /// Read all four lists. Fail-soft throughout: any list that cannot be read
    /// stays empty and its command simply opens no argument menu.
    ///
    /// `session_model` is this window's own `/model`, when it picked one: the
    /// effort levels are that model's, not the profile's.
    pub fn load(home: &Path, agent: &str, session_model: Option<&str>) -> Self {
        let model_ref = super::super::model_cmd::current_model_ref(home, agent);
        let model_id = super::super::model_cmd::window_model_id(home, agent, session_model)
            .unwrap_or_default();
        // The levels are NOT a fixed scale — Opus 4.6 has no `xhigh`,
        // DeepSeek V4 has no `medium`, Qwen is a two-position switch. Ask
        // the table keyed on the raw model id; never restate it here.
        let effort = if model_id.is_empty() {
            Vec::new()
        } else {
            mur_common::llm::effort_shape(&model_id)
                .levels()
                .iter()
                .map(|e| e.as_str().to_string())
                .collect()
        };
        let profile_effort = super::super::model_cmd::current_effort(home, agent);
        let models = mur_common::model::ModelRegistry::default_path()
            .and_then(|p| mur_common::model::ModelRegistry::load_from(&p))
            .map(|reg| {
                super::super::model_cmd::ordered_models(&reg)
                    .into_iter()
                    .map(|(alias, e)| (alias, e.model))
                    .collect()
            })
            .unwrap_or_default();
        // NOTE the asymmetry: `load_profile_for_edit` resolves the MUR home
        // itself and ignores `home`, exactly as `load_agent_skills` does. Do
        // not "fix" it by threading `home` through — that is a wider change
        // than this menu, and both callers here are the same process reading
        // its own agent.
        let secrets = crate::cmd::agent::load_profile_for_edit(agent)
            .map(|(_path, p)| p.secrets)
            .unwrap_or_default();
        let mut notes = super::super::memory_cmds::live_note_names(home, agent);
        if !notes.is_empty() {
            // `last` is what `/forget` resolves to, so it belongs in the menu
            // beside the names — and first, because it is the common case.
            notes.insert(0, "last".to_string());
        }
        let channels = super::super::persist::list_recent(home, agent, super::super::RECENT_LIMIT)
            .map(|recent| {
                recent
                    .iter()
                    .map(|s| {
                        let desc = format!("{} · {} turns · {}", s.handle, s.turns, s.preview);
                        (super::super::slash_cmds::channel_handle(s), desc)
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            effort,
            models,
            secrets,
            notes,
            profile_effort,
            model_id,
            model_ref,
            channels,
            agents: agent_names(home),
            browser_attached: load_agent_skills(agent)
                .iter()
                .any(|c| c.display == "/browser"),
        }
    }
}

/// Agent directories under `home` that hold a `profile.yaml`, sorted — the
/// filter `lifecycle::do_list` applies. Not `do_list` itself: it resolves the
/// MUR home on its own, and this menu reads the `home` it is given.
fn agent_names(home: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(home.join("agents")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().join("profile.yaml").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}
