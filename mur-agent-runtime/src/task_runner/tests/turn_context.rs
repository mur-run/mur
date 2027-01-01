//! What varies per turn must not sit in front of the conversation history:
//! the prompt cache matches a byte prefix, so one changed path there makes
//! every later turn pay to write the whole history again.

use super::*;
use crate::llm::RichMessage;
use std::sync::Mutex;

/// Records every request's message list as sent.
struct Recorder(Mutex<Vec<Vec<RichMessage>>>);

#[async_trait::async_trait]
impl crate::llm::LlmClient for Recorder {
    async fn generate(
        &self,
        req: crate::llm::LlmRequest,
    ) -> Result<crate::llm::LlmResponse, crate::llm::LlmError> {
        self.0.lock().unwrap().push(req.messages);
        Ok(end_turn_response("done"))
    }
    fn model_name(&self) -> &str {
        "turn-context-recorder"
    }
}

/// Two turns of one conversation, each in its own `turn-*` directory holding
/// the same `AGENTS.md`. Returns both requests' messages.
async fn two_turns(agentic: bool) -> [Vec<RichMessage>; 2] {
    let tmp = tempfile::tempdir().unwrap();
    let root = mur_track::turn::canonicalize(tmp.path()).unwrap();
    let dirs = ["turn-aaaa", "turn-bbbb"].map(|n| {
        let d = root.join(n);
        std::fs::create_dir_all(d.join(".git")).unwrap();
        std::fs::write(d.join("AGENTS.md"), "PROJECT-RULE").unwrap();
        d
    });
    let grant = root.to_string_lossy().into_owned();
    let gate = crate::project_instructions::ProjectInstructions::new(
        mur_common::agent::FilesystemEntitlement {
            read: vec![grant.clone()],
            ..Default::default()
        },
        crate::sandbox::launch_chain::LaunchChain::inert(),
    );
    let llm = Arc::new(Recorder(Mutex::new(Vec::new())));
    let mut runner = TaskRunner::with_llm(llm.clone())
        .with_system_prompt(Some("BASE".into()))
        .with_session_cwd(
            crate::tools::fs_policy::SessionCwd::new(root.clone()),
            vec![grant],
        )
        .with_project_instructions(gate);
    if agentic {
        runner = runner.with_pending_approvals(empty_pending_approvals());
    }
    let mut ctx: Option<String> = None;
    for (i, dir) in dirs.iter().enumerate() {
        let id = format!("t{i}");
        let mut spec = user_turn(&format!("question {i}"), &id, ctx.as_deref());
        spec.cwd = Some(dir.clone());
        let TaskOutcome::Completed(_) = runner.run_sync(spec).await else {
            panic!("expected Completed");
        };
        ctx = Some(id);
    }
    let seen = llm.0.lock().unwrap();
    [seen[0].clone(), seen[1].clone()]
}

fn dump(m: &RichMessage) -> String {
    format!("{m:?}")
}

async fn assert_history_prefix_is_stable(agentic: bool) {
    let [first, second] = two_turns(agentic).await;
    // Everything up to the per-turn directory's first mention.
    let cut = |msgs: &[RichMessage], turn: &str| {
        msgs.iter()
            .position(|m| dump(m).contains(turn))
            .expect("the model must still be told its directory")
    };
    let (a, b) = (cut(&first, "turn-aaaa"), cut(&second, "turn-bbbb"));
    assert_eq!(
        b,
        second.len() - 2,
        "directly before the message: {second:?}"
    );
    // system + pinned block, then the stored first turn.
    assert_eq!(a, 2, "{first:?}");
    for i in 0..a {
        assert_eq!(dump(&first[i]), dump(&second[i]), "message {i} moved");
    }
    assert!(dump(&second[1]).contains("PROJECT-RULE"), "{second:?}");
    assert!(
        !second.iter().any(|m| dump(m).contains("turn-aaaa")),
        "an earlier turn's directory was replayed: {second:?}"
    );
}

#[tokio::test]
async fn a_new_turn_dir_leaves_everything_before_the_message_unchanged() {
    assert_history_prefix_is_stable(true).await;
}

#[tokio::test]
async fn the_single_call_path_keeps_the_same_prefix() {
    assert_history_prefix_is_stable(false).await;
}

/// A skill fires on some prompts and not others, and an artifact path is new
/// every time: both reach the model without touching the system prompt.
#[test]
fn a_triggered_skill_and_an_artifact_path_leave_the_system_prompt_alone() {
    use mur_common::skill::loader::{LoadedSkill, SkillScope};
    let manifest: mur_common::skill::SkillManifest = serde_yaml_ng::from_str(
        r#"
name: deploy-help
version: 1.0.0
publisher: human:test
description: d
category: workflow
content:
  abstract: ABSTRACT-LINE
  context: TRIGGERED-BODY
triggers:
- type: session_start
- type: keyword
  pattern: deploy
"#,
    )
    .unwrap();
    let skill = LoadedSkill {
        name: "deploy-help".into(),
        manifest,
        trust: mur_common::skill::types::TrustLevel::Sandboxed,
        scope: SkillScope::Agent,
        content_hash: String::new(),
        dir: std::path::PathBuf::new(),
    };
    let runner = TaskRunner::new_stub_echo()
        .with_system_prompt(Some("BASE".into()))
        .with_skills(Arc::new(RuntimeSkills::build(vec![skill])));
    let quiet = runner.assemble_system_prompt(None, "hello", None, None, None);
    let out = std::path::Path::new("/out/r.md");
    let fired = runner.assemble_system_prompt(None, "deploy it", None, None, Some(out));

    assert_eq!(fired.fired, ["deploy-help"]);
    assert_eq!(quiet.system, fired.system);
    assert!(quiet.system.contains("ABSTRACT-LINE"), "{}", quiet.system);
    assert_eq!(quiet.turn_context, None);
    let context = fired.turn_context.unwrap();
    assert!(context.contains("TRIGGERED-BODY"), "{context}");
    assert!(context.contains("`/out/r.md`"), "{context}");
}

/// A `session_start` skill that also fires on the prompt keyword `keyword`.
fn listed_skill(name: &str, keyword: &str) -> mur_common::skill::loader::LoadedSkill {
    use mur_common::skill::loader::{LoadedSkill, SkillScope};
    let manifest: mur_common::skill::SkillManifest = serde_yaml_ng::from_str(&format!(
        r#"
name: {name}
version: 1.0.0
publisher: human:test
description: d
category: workflow
content:
  abstract: line of {name}
  context: body of {name}
triggers:
- type: session_start
- type: keyword
  pattern: {keyword}
"#
    ))
    .unwrap();
    LoadedSkill {
        name: name.into(),
        manifest,
        trust: mur_common::skill::types::TrustLevel::Sandboxed,
        scope: SkillScope::Agent,
        content_hash: String::new(),
        dir: std::path::PathBuf::new(),
    }
}

/// #3290: a skill that fired used to be listed first for the next five turns
/// and then move back, so one trigger changed the system prompt twice — on
/// turns after the one that fired, which is why the test above missed it.
#[test]
fn a_triggered_skill_leaves_the_system_prompt_of_later_turns_alone() {
    let runner = TaskRunner::new_stub_echo()
        .with_system_prompt(Some("BASE".into()))
        .with_skills(Arc::new(RuntimeSkills::build(vec![
            listed_skill("alpha", "search"),
            listed_skill("beta", "fix"),
        ])));
    let ask = |msg: &str| runner.assemble_system_prompt(None, msg, None, None, None);

    let before = ask("hello").system;
    assert!(before.contains("line of alpha"), "{before}");
    assert!(before.contains("line of beta"), "{before}");
    let fired = ask("fix it");
    assert_eq!(fired.fired, ["beta"]);
    assert_eq!(before, fired.system, "the turn that fires");
    // Longer than the five turns the boost lasted, so the move back shows too.
    for turn in 1..=8 {
        assert_eq!(before, ask("ok").system, "{turn} turns after the trigger");
    }
}

/// With more skills than slots, a trigger must not swap one skill for another
/// either: that changes the prompt however the list is ordered. The skill
/// below the cut still reaches the model on the turn that fires it.
#[test]
fn a_trigger_does_not_change_which_skills_are_listed() {
    let slots = SkillsConfig::default().max_skills_in_prompt;
    let mut skills: Vec<_> = (0..slots)
        .map(|i| listed_skill(&format!("a{i}"), "search"))
        .collect();
    skills.push(listed_skill("below-the-cut", "fix"));
    let runner = TaskRunner::new_stub_echo()
        .with_system_prompt(Some("BASE".into()))
        .with_skills(Arc::new(RuntimeSkills::build(skills)));
    let ask = |msg: &str| runner.assemble_system_prompt(None, msg, None, None, None);

    let before = ask("hello").system;
    assert!(!before.contains("line of below-the-cut"), "{before}");
    let fired = ask("fix it");
    assert_eq!(fired.fired, ["below-the-cut"]);
    assert_eq!(before, fired.system, "the turn that fires");
    let context = fired.turn_context.unwrap();
    assert!(context.contains("body of below-the-cut"), "{context}");
    assert_eq!(before, ask("ok").system);
}

/// A memory saved with `remember`, as it is loaded from disk. `pinned` makes
/// it a permanent instruction.
fn remembered(name: &str, body: &str, pinned: bool) -> mur_common::skill::loader::LoadedSkill {
    use mur_common::skill::lifecycle::{InjectionPolicy, NoteKind, set_injection_policy};
    use mur_common::skill::loader::{LoadedSkill, SkillScope};
    use mur_common::skill::note::{NoteSpec, note_manifest};
    let mut manifest = note_manifest(&NoteSpec {
        name,
        description: body,
        body,
        kind: NoteKind::Rule,
        publisher: "agent:test",
    });
    if pinned {
        set_injection_policy(&mut manifest, InjectionPolicy::Required);
    }
    LoadedSkill {
        name: name.into(),
        manifest,
        trust: mur_common::skill::types::TrustLevel::Sandboxed,
        scope: SkillScope::Agent,
        content_hash: String::new(),
        dir: std::path::PathBuf::new(),
    }
}

/// #3316: the skill list got shorter as the last model call got larger, and
/// past 80% of an assumed 200k window the skills and the unpinned memories
/// all went. That call can belong to any conversation the runner serves, so
/// the system prompt of one conversation followed the size of another.
#[test]
fn the_size_of_the_last_call_leaves_the_system_prompt_alone() {
    // Long enough that the five lines only just fit the default room.
    let mut skills: Vec<_> = (0..SkillsConfig::default().max_skills_in_prompt)
        .map(|i| {
            let mut skill = listed_skill(&format!("skill-{i}"), "search");
            skill.manifest.content.r#abstract = format!("line of skill-{i} {}", "x".repeat(300));
            skill
        })
        .collect();
    skills.push(remembered("a-rule", "REMEMBERED-RULE", false));
    skills.push(remembered("a-pin", "PINNED-INSTRUCTION", true));
    let runner = TaskRunner::new_stub_echo()
        .with_system_prompt(Some("BASE".into()))
        .with_skills(Arc::new(RuntimeSkills::build(skills)));
    let ask = || {
        runner
            .assemble_system_prompt(None, "hello", None, None, None)
            .system
    };

    let fresh = ask();
    assert!(fresh.contains("line of skill-4"), "{fresh}");
    assert!(fresh.contains("REMEMBERED-RULE"), "{fresh}");
    assert!(fresh.contains("PINNED-INSTRUCTION"), "{fresh}");
    for last_call in [30_000u64, 60_000, 120_000, 170_000, 400_000] {
        runner
            .last_input_tokens
            .store(last_call, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(fresh, ask(), "after a model call of {last_call} tokens");
    }
}
