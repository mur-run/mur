use super::memory::SUMMARIES_HEADER;
use super::*;
use mur_common::skill::lifecycle::{InjectionPolicy, NoteKind, set_injection_policy};
use mur_common::skill::loader::SkillScope;
use mur_common::skill::note::{NoteSpec, note_manifest};
use mur_common::skill::types::TrustLevel;

/// A memory as the `remember` tool writes it, saved `age_days` ago.
fn memory(name: &str, summary: &str, body: &str, kind: NoteKind, age_days: i64) -> LoadedSkill {
    let mut manifest = note_manifest(&NoteSpec {
        name,
        description: summary,
        body,
        kind,
        publisher: "agent:mur",
    });
    manifest.updated_at = chrono::DateTime::UNIX_EPOCH - chrono::Duration::days(age_days);
    LoadedSkill {
        name: name.to_string(),
        manifest,
        trust: TrustLevel::Sandboxed,
        scope: SkillScope::Agent,
        content_hash: String::new(),
        dir: std::path::PathBuf::new(),
    }
}

fn rule(name: &str, body: &str, age_days: i64) -> LoadedSkill {
    memory(name, "in short", body, NoteKind::Rule, age_days)
}

fn fact(name: &str, body: &str, age_days: i64) -> LoadedSkill {
    memory(name, "in short", body, NoteKind::Fact, age_days)
}

fn permanent(name: &str, body: &str) -> LoadedSkill {
    let mut s = rule(name, body, 0);
    set_injection_policy(&mut s.manifest, InjectionPolicy::Required);
    s
}

fn prompt(skills: &[LoadedSkill], mem: &MemoryConfig) -> String {
    inject_layer2(
        skills,
        &SkillsConfig::default(),
        mem,
        0.0,
        None,
        None,
        None,
        None,
    )
    .system_addendum
}

/// Where `needle` starts, for order checks.
#[track_caller]
fn at(prompt: &str, needle: &str) -> usize {
    prompt
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} is not in:\n{prompt}"))
}

/// The bug: permanent instructions were charged to the same 1,500 as every
/// other memory. A user who pinned more than that had none of the rest in the
/// prompt, including rules saved to be followed in every session.
#[test]
fn permanent_instructions_leave_the_room_for_memories_alone() {
    let mem = MemoryConfig::default();
    let pinned = "p".repeat(mem.max_chars + mem.summary_chars);
    let p = prompt(
        &[
            permanent("pinned", &pinned),
            rule("carry-on", "Continue approved work without asking.", 0),
        ],
        &mem,
    );
    at(&p, "- carry-on: Continue approved work without asking.");
}

/// A byte limit gave a Chinese memory a third of the room.
#[test]
fn room_is_counted_in_characters() {
    let body = "規".repeat(100);
    let mem = MemoryConfig {
        max_chars: 150,
        summary_chars: 0,
        ..MemoryConfig::default()
    };
    at(&prompt(&[rule("r", &body, 0)], &mem), &body);
}

#[test]
fn rules_come_before_facts_and_newer_before_older() {
    let p = prompt(
        &[
            fact("a-new-fact", "f1", 0),
            rule("b-old-rule", "r1", 9),
            fact("c-old-fact", "f2", 5),
            rule("d-new-rule", "r2", 1),
        ],
        &MemoryConfig::default(),
    );
    let order = ["d-new-rule", "b-old-rule", "a-new-fact", "c-old-fact"].map(|n| at(&p, n));
    assert!(order.is_sorted(), "{p}");
}

/// A long memory may cost others their detail, never their place.
#[test]
fn every_memory_gets_a_line_before_any_gets_its_full_text() {
    let mem = MemoryConfig {
        max_chars: 150,
        summary_chars: 150,
        ..MemoryConfig::default()
    };
    let long = |c: &str| c.repeat(200);
    let p = prompt(
        &[
            rule("newest", &long("n"), 0),
            rule("middle", &long("m"), 1),
            rule("oldest", &long("o"), 2),
        ],
        &mem,
    );
    let order = [
        format!("- newest: {}", long("n")),
        SUMMARIES_HEADER.to_string(),
        "- middle: in short".to_string(),
        "- oldest: in short".to_string(),
    ]
    .map(|n| at(&p, &n));
    assert!(order.is_sorted(), "{p}");
    assert!(!p.contains("not shown here"), "{p}");
}

/// Nothing is shortened while everything fits, so nothing is said about it.
#[test]
fn memories_that_fit_are_all_in_full() {
    let p = prompt(
        &[rule("r", &"r".repeat(400), 0), fact("f", "short", 0)],
        &MemoryConfig::default(),
    );
    at(&p, &"r".repeat(400));
    assert!(!p.contains(SUMMARIES_HEADER), "{p}");
}

#[test]
fn a_fact_is_left_out_before_a_rule_is() {
    let mem = MemoryConfig {
        max_chars: 60,
        summary_chars: 0,
        ..MemoryConfig::default()
    };
    let p = prompt(
        &[
            fact("new-fact", &"f".repeat(90), 0),
            rule("old-rule-1", &"r".repeat(90), 8),
            rule("old-rule-2", &"r".repeat(90), 9),
        ],
        &mem,
    );
    at(&p, "old-rule-1");
    at(&p, "old-rule-2");
    assert!(!p.contains("new-fact"), "{p}");
    at(&p, "(1 more memories not shown here");
}

/// The size the whole block can reach, whatever is saved.
#[test]
fn the_block_stays_within_its_room() {
    let mem = MemoryConfig::default();
    let skills: Vec<LoadedSkill> = (0..200)
        .map(|i| {
            memory(
                &format!("memory-{i:03}"),
                &"a long\nsummary ".repeat(40),
                &"b".repeat(700),
                NoteKind::Rule,
                i,
            )
        })
        .collect();
    let p = prompt(&skills, &mem);
    let used: usize = p
        .lines()
        .filter(|l| l.starts_with("- memory-"))
        .map(|l| l.chars().count() + 1)
        .sum();
    assert!(used <= mem.max_chars + mem.summary_chars, "{used}");
    assert!(
        p.lines().all(|l| !l.starts_with("summary")),
        "a summary is one line: {p}"
    );
}

/// `0` was, and stays, how a user keeps memories out of the prompt.
#[test]
fn a_zero_limit_keeps_memories_out() {
    for mem in [
        MemoryConfig {
            max_chars: 0,
            ..MemoryConfig::default()
        },
        MemoryConfig {
            max_in_prompt: 0,
            ..MemoryConfig::default()
        },
    ] {
        let p = prompt(&[rule("r", "body", 0)], &mem);
        assert!(!p.contains("- r:"), "{p}");
        at(&p, "(1 more memories not shown here");
    }
}
