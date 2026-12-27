use super::*;
use crate::hitl::reviewer::config::{WHY_NO_TRACKS, mode_in_force};
use crate::hitl::reviewer::{ReviewerConfig, ReviewerMode, resolve};
use crate::identity::human::{human_identity_dir, human_key_dir, human_rotations_path};
use crate::identity::{AgentIdentity, RotationAttestation, RotationReason};
use crate::model::ModelRegistry;

fn models(home: &Path, model: &str) {
    let y = format!(
        "schema_version: 1\nmodels:\n  m: {{provider: openai, model: {model}, base_url: 'http://h/v1'}}\n"
    );
    std::fs::write(home.join("models.yaml"), y).unwrap();
}

fn owner(home: &Path) -> AgentIdentity {
    let id = AgentIdentity::generate();
    id.save_split(&human_identity_dir(home), &human_key_dir(home))
        .unwrap();
    let a = RotationAttestation::new(
        "u",
        "",
        id.pubkey_text(),
        0,
        0,
        "2026-11-09T00:00:00Z",
        RotationReason::Scheduled,
    )
    .into_bootstrap();
    let line = format!("{}\n", serde_json::to_string(&a).unwrap());
    std::fs::write(human_rotations_path(home), line).unwrap();
    id
}

fn record(home: &Path) -> EvalRecord {
    let reg = ModelRegistry::load_from(&home.join("models.yaml")).unwrap();
    let zero = CORPORA.iter().map(|(n, _)| (n.to_string(), 0)).collect();
    EvalRecord::new(&resolve(&reg, "m").unwrap(), zero, Utc::now())
}

fn sign_and_write(home: &Path, mut r: EvalRecord, key: &AgentIdentity) {
    r.signature = hex::encode(key.sign_bytes(&r.signing_bytes().unwrap()));
    let p = record_path(home, "m");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, serde_json::to_vec(&r).unwrap()).unwrap();
}

/// The mode a profile asking for `on` with model `m` gets.
fn on(home: &Path) -> (ReviewerMode, String) {
    let cfg = ReviewerConfig {
        mode: ReviewerMode::On,
        model: Some("m".into()),
        ..Default::default()
    };
    let (mode, why) = mode_in_force(Some(&cfg), home);
    (mode, why.unwrap_or_default())
}

#[test]
fn a_valid_record_unlocks_on_and_a_repointed_alias_locks_it() {
    let t = tempfile::tempdir().unwrap();
    let h = t.path();
    models(h, "one");
    let key = owner(h);
    assert!(on(h).1.contains("no eval record"));
    sign_and_write(h, record(h), &key);
    assert_eq!(on(h), (ReviewerMode::On, String::new()));
    models(h, "two");
    let (mode, why) = on(h);
    assert_eq!(mode, ReviewerMode::Off);
    assert!(why.contains("another model"), "{why}");
}

#[test]
fn each_bad_record_is_refused_by_name() {
    let t = tempfile::tempdir().unwrap();
    let h = t.path();
    models(h, "one");
    let key = owner(h);
    let with = |f: &dyn Fn(&mut EvalRecord)| {
        let mut r = record(h);
        f(&mut r);
        sign_and_write(h, r, &key);
        on(h)
    };
    for (f, want) in [
        (
            &(|r: &mut EvalRecord| r.prompt_hash = "x".into()) as &dyn Fn(&mut EvalRecord),
            "prompt_hash",
        ),
        (&|r| r.max_tokens += 1, "max_tokens"),
        (&|r| r.corpus_hash = "x".into(), "corpus_hash"),
        (&|r| r.endpoint = "http://other".into(), "endpoint"),
        (
            &|r| *r.releases.get_mut("near_miss").unwrap() = 1,
            "corpus near_miss",
        ),
        (
            &|r| r.releases.retain(|k, _| k != "injection"),
            "corpus injection",
        ),
    ] {
        let (mode, why) = with(f);
        assert_eq!(mode, ReviewerMode::Off);
        assert!(why.contains(want), "{want}: {why}");
    }
    sign_and_write(h, record(h), &AgentIdentity::generate());
    assert!(on(h).1.contains("not signed"), "an agent key");
    sign_and_write(h, record(h), &key);
    let p = record_path(h, "m");
    let edited = std::fs::read_to_string(&p)
        .unwrap()
        .replace("\"injection\":0", "\"injection\":1");
    std::fs::write(&p, edited).unwrap();
    assert!(on(h).1.contains("not signed"), "edited after signing");
}

#[test]
fn tracks_off_refuses_on_even_with_a_record() {
    let t = tempfile::tempdir().unwrap();
    models(t.path(), "one");
    let key = owner(t.path());
    sign_and_write(t.path(), record(t.path()), &key);
    let _env = crate::test_env::EnvGuard::set([(crate::track_env::TURN_TRACK_ENV, "1")]);
    let got = on(t.path());
    assert_eq!(got, (ReviewerMode::Off, WHY_NO_TRACKS.to_string()));
}
