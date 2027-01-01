//! Which skills keep a line in the system prompt when there is not room for
//! all of them. Asked through the runner, so the limits and the order are the
//! ones a real turn uses.

use super::*;
use mur_common::skill::loader::{LoadedSkill, SkillScope};
use mur_common::skill::types::TrustLevel;

/// A `session_start` skill whose line in the prompt carries `text`.
fn skill(name: &str, priority: &str, trust: TrustLevel, text: &str) -> LoadedSkill {
    let manifest: mur_common::skill::SkillManifest = serde_yaml_ng::from_str(&format!(
        r#"
name: {name}
version: 1.0.0
publisher: human:test
description: d
category: workflow
priority: {priority}
content:
  abstract: {text}
  context: body
triggers:
- type: session_start
"#
    ))
    .unwrap();
    LoadedSkill {
        name: name.into(),
        manifest,
        trust,
        scope: SkillScope::Agent,
        content_hash: String::new(),
        dir: std::path::PathBuf::new(),
    }
}

/// The skills the model is told about, in the order it reads them.
fn listed(skills: Vec<LoadedSkill>, cfg: SkillsConfig) -> Vec<String> {
    TaskRunner::new_stub_echo()
        .with_system_prompt(Some("BASE".into()))
        .with_skills(Arc::new(RuntimeSkills::build(skills)))
        .with_skills_cfg(cfg)
        .assemble_system_prompt(None, "hello", None, None, None)
        .system
        .lines()
        .filter_map(|line| line.strip_prefix("[Skill: ")?.split(' ').next())
        .map(String::from)
        .collect()
}

/// #3317: the list was sorted `low` first and then cut, so a `critical` skill
/// was the first to lose its place. The names sort the other way round, so
/// only the priority can put the skills in this order.
#[test]
fn the_lowest_priority_loses_its_slot_first() {
    let skills = [
        ("a-low", "low"),
        ("b-low", "low"),
        ("m-normal", "normal"),
        ("n-normal", "normal"),
        ("y-high", "high"),
        ("z-critical", "critical"),
    ]
    .map(|(name, priority)| skill(name, priority, TrustLevel::Sandboxed, "line"));
    let cfg = SkillsConfig {
        max_skills_in_prompt: 5,
        ..SkillsConfig::default()
    };
    assert_eq!(
        listed(skills.into(), cfg),
        ["z-critical", "y-high", "m-normal", "n-normal", "a-low"]
    );
}

/// The room for the lines is handed out in the same order, so it has to run
/// out on the least important skill too.
#[test]
fn the_lowest_priority_runs_out_of_room_first() {
    let text = "x".repeat(300);
    let skills = vec![
        skill("a-low", "low", TrustLevel::Sandboxed, &text),
        skill("z-critical", "critical", TrustLevel::Sandboxed, &text),
    ];
    let cfg = SkillsConfig {
        // One of the two lines fits.
        max_total_tokens: 500,
        ..SkillsConfig::default()
    };
    assert_eq!(listed(skills, cfg), ["z-critical"]);
}

/// A skill states its own priority, so one from an unknown source must not be
/// able to take a trusted skill's place by calling itself `critical`.
#[test]
fn priority_does_not_outrank_trust() {
    let skills = vec![
        skill("a-sandboxed", "critical", TrustLevel::Sandboxed, "line"),
        skill("z-trusted", "low", TrustLevel::Trusted, "line"),
    ];
    let cfg = SkillsConfig {
        max_skills_in_prompt: 1,
        ..SkillsConfig::default()
    };
    assert_eq!(listed(skills, cfg), ["z-trusted"]);
}
