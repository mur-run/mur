use std::sync::Arc;

use chrono::Utc;
use mur_agent_runtime::hitl::store::ChannelDecisionStore;
use mur_channel::ChannelService;
use mur_common::channel::ChannelActor;
use mur_common::hitl::reviewer::BlastRadius;
use mur_common::hitl::surface::{AUTO_SURFACE, CLI_SURFACE};
use tempfile::TempDir;

use super::*;

const AGENT: &str = "qa";

struct Fixture {
    _dir: TempDir,
    home: std::path::PathBuf,
    identity: Arc<AgentIdentity>,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let home = dir.path().to_path_buf();
        let identity = Arc::new(AgentIdentity::generate());
        identity.save(&home.join("agents").join(AGENT)).unwrap();
        Self {
            _dir: dir,
            home,
            identity,
        }
    }

    fn store(&self) -> ChannelDecisionStore {
        ChannelDecisionStore::new(self.home.clone(), AGENT.into(), self.identity.clone(), 0)
    }

    fn answer(&self, hitl_id: &str, allow: bool, surface: &str, label: &str) {
        self.store()
            .record_checked(&HitlResponse {
                reviewer_verdict: None,
                hitl_id: hitl_id.into(),
                action_hash: format!("hash-{hitl_id}"),
                allow,
                reason: String::new(),
                surface: surface.into(),
                issued_at: Some(Utc::now()),
                label: Some(label.into()),
            })
            .unwrap();
    }

    fn shadow(&self, hitl_id: &str, decision: Decision, bytes: Option<u64>) {
        self.store()
            .record_shadow(&verdict(hitl_id, decision, bytes))
            .unwrap();
    }

    /// An unsigned shadow note on the decision log: someone else's line.
    fn unsigned_shadow(&self, hitl_id: &str) {
        let svc = ChannelService::open(&self.home).unwrap();
        svc.append(
            &self.channel_id(),
            ChannelActor::Agent { id: AGENT.into() },
            EventKind::Note,
            verdict(hitl_id, Decision::Allow, Some(1)).to_payload(),
            None,
        )
        .unwrap();
    }

    fn channel_id(&self) -> String {
        let marker = self.home.join("agents").join(AGENT).join(HITL_CHANNEL_FILE);
        std::fs::read_to_string(marker).unwrap().trim().to_string()
    }

    fn rows(&self) -> Vec<ReleaseRow> {
        let id = self.channel_id();
        let events = ChannelStore::new(&self.home).load_events(&id).unwrap();
        shadow_rows(&id, &events, &self.identity.verifying_key_bytes())
    }

    fn report(&self, shadow: bool, json: bool) -> String {
        report(&self.home, AGENT, shadow, json, Utc::now())
            .unwrap()
            .0
    }
}

fn verdict(hitl_id: &str, decision: Decision, bytes: Option<u64>) -> HitlShadowVerdict {
    HitlShadowVerdict {
        hitl_id: hitl_id.into(),
        action_hash: format!("hash-{hitl_id}"),
        eligible_bytes: bytes,
        paths: vec!["~/p/build/out.o".into()],
        matches_user_request: true,
        verdict: ReviewerVerdict {
            model_id: "local-small".into(),
            decision,
            reason: "user asked to clean the build".into(),
            blast_radius: BlastRadius::TurnTrack,
            snapshot_id: None,
            track: None,
            turn: None,
            latency_ms: 40,
        },
    }
}

fn ids(rows: &[ReleaseRow]) -> Vec<&str> {
    rows.iter().map(|r| r.hitl_id.as_str()).collect()
}

#[test]
fn shadow_rows_join_the_human_answer_and_drop_unsigned_notes() {
    let f = Fixture::new();
    f.shadow("h1", Decision::Allow, Some(2048));
    f.answer("h1", false, CLI_SURFACE, "bash: rm -rf build");
    f.shadow("h2", Decision::Ask, None);
    f.unsigned_shadow("h3");

    let rows = f.rows();
    assert_eq!(ids(&rows), ["h2", "h1"], "newest first, no unsigned h3");
    let h1 = &rows[1];
    assert_eq!(h1.human, Some(false));
    assert_eq!(h1.label.as_deref(), Some("bash: rm -rf build"));
    assert_eq!(h1.eligible_bytes, Some(2048));
    assert_eq!(h1.verdict.decision, Decision::Allow);
    assert_eq!(rows[0].human, None);
    assert_eq!(rows[0].label, None);
}

#[test]
fn a_machine_answer_is_not_the_human_answer() {
    let f = Fixture::new();
    f.shadow("h1", Decision::Allow, Some(1));
    f.answer("h1", true, AUTO_SURFACE, "bash: make clean");
    assert_eq!(f.rows()[0].human, None);
}

#[test]
fn plain_releases_says_shadow_only_and_never_lists_shadow_notes() {
    let f = Fixture::new();
    assert_eq!(f.report(false, false), NO_RELEASES, "no log yet");
    f.shadow("h1", Decision::Allow, Some(1));
    f.answer("h1", true, CLI_SURFACE, "bash: make clean");
    assert_eq!(f.report(false, false), NO_RELEASES);
    assert_eq!(f.report(false, true).trim(), "[]");
}

#[test]
fn a_reviewer_surface_answer_is_listed_as_a_release() {
    let f = Fixture::new();
    f.answer("h9", true, REVIEWER_SURFACE, "bash: rm -r dist");
    let out = f.report(false, false);
    assert!(out.contains("bash: rm -r dist"), "{out}");
    assert!(!out.contains(NO_RELEASES.trim()), "{out}");
}

#[test]
fn shadow_table_shows_model_human_and_size() {
    let f = Fixture::new();
    assert_eq!(f.report(true, false), NO_SHADOW_ROWS, "no log yet");
    f.shadow("h1", Decision::Allow, Some(2048));
    f.answer("h1", false, CLI_SURFACE, "bash: rm -rf build");
    f.shadow("h2", Decision::Ask, None);

    let out = f.report(true, false);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 4, "header, two rows, coverage: {out}");
    assert_eq!(lines[3], "judged 2 / 2", "{out}");
    assert!(lines[0].starts_with("WHEN"), "{out}");
    assert!(
        lines[1].contains("ask") && lines[1].contains(NO_ANSWER),
        "{out}"
    );
    assert!(
        lines[1].contains(OVER_CEILING) && lines[1].contains("h2"),
        "{out}"
    );
    assert!(
        lines[2].contains("allow") && lines[2].contains("deny"),
        "{out}"
    );
    assert!(
        lines[2].contains("2.0 KiB") && lines[2].contains("bash: rm -rf build"),
        "{out}"
    );
}

#[test]
fn shadow_json_is_the_row_vector() {
    let f = Fixture::new();
    f.shadow("h1", Decision::Allow, Some(5));
    let v: serde_json::Value = serde_json::from_str(&f.report(true, true)).unwrap();
    let rows = v.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["hitl_id"], "h1");
    assert_eq!(rows[0]["verdict"]["decision"], "allow");
    assert_eq!(rows[0]["human"], serde_json::Value::Null);
    assert_eq!(rows[0]["eligible_bytes"], 5);
}

#[test]
fn a_damaged_log_is_an_error_not_an_empty_list() {
    let f = Fixture::new();
    f.shadow("h1", Decision::Allow, Some(1));
    // Emptied under a signed head: the shape `ssh::status` tests use.
    let log = ChannelStore::new(&f.home)
        .events_path(&f.channel_id())
        .unwrap();
    std::fs::write(&log, "").unwrap();
    let err = report(&f.home, AGENT, true, false, Utc::now()).unwrap_err();
    assert!(format!("{err:#}").contains("mur channel repair"), "{err:#}");
}

#[test]
fn sizes_are_human_readable() {
    assert_eq!(size(Some(0)), "0 B");
    assert_eq!(size(Some(1023)), "1023 B");
    assert_eq!(size(Some(1024)), "1.0 KiB");
    assert_eq!(size(Some(5 * 1024 * 1024)), "5.0 MiB");
    assert_eq!(size(None), OVER_CEILING);
}

// ── PR #2647 review, findings 3–7 ────────────────────────────────────────

fn pointer(f: &Fixture) -> std::path::PathBuf {
    f.home.join("agents").join(AGENT).join(HITL_CHANNEL_FILE)
}

#[test]
fn a_pointer_to_a_missing_log_is_an_error_not_an_empty_list() {
    let f = Fixture::new();
    f.shadow("h1", Decision::Allow, Some(1));
    std::fs::write(pointer(&f), "no-such-channel\n").unwrap();
    let err = report(&f.home, AGENT, true, false, Utc::now()).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("no-such-channel"), "{msg}");
    assert!(msg.contains(HITL_CHANNEL_FILE), "{msg}");
}

#[test]
fn a_lost_pointer_is_an_error_not_an_empty_list() {
    let f = Fixture::new();
    assert!(read_log(&f.home, AGENT).unwrap().is_none(), "never written");
    f.answer("h1", true, CLI_SURFACE, "bash: ls");
    std::fs::remove_file(pointer(&f)).unwrap();
    let e = read_log(&f.home, AGENT).err().expect("damage");
    assert!(format!("{e:#}").contains("is missing"), "{e:#}");
}

#[test]
fn an_empty_pointer_file_is_an_error_not_an_empty_list() {
    let f = Fixture::new();
    f.shadow("h1", Decision::Allow, Some(1));
    std::fs::write(pointer(&f), "  \n").unwrap();
    let err = report(&f.home, AGENT, false, false, Utc::now()).unwrap_err();
    assert!(format!("{err:#}").contains(HITL_CHANNEL_FILE), "{err:#}");
}

#[test]
fn a_missing_identity_names_the_agent() {
    let f = Fixture::new();
    f.shadow("h1", Decision::Allow, Some(1));
    std::fs::remove_file(f.home.join("agents").join(AGENT).join("identity.pub")).unwrap();
    let err = report(&f.home, AGENT, true, false, Utc::now()).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains(&format!("'{AGENT}'")), "{msg}");
    assert!(msg.contains("identity"), "{msg}");
}

#[test]
fn signed_shadow_notes_that_do_not_parse_are_counted() {
    let f = Fixture::new();
    f.shadow("h1", Decision::Allow, Some(1));
    // A signed note under the shadow key that this build cannot read.
    let svc = ChannelService::open(&f.home).unwrap();
    svc.append_signed(
        &f.channel_id(),
        &f.identity,
        0,
        ChannelActor::Agent { id: AGENT.into() },
        EventKind::Note,
        serde_json::json!({ mur_common::hitl::reviewer::verdict::SHADOW_PAYLOAD_KEY: { "hitl_id": "h2" } }),
        None,
    )
    .unwrap();
    let id = f.channel_id();
    let events = ChannelStore::new(&f.home).load_events(&id).unwrap();
    let key = f.identity.verifying_key_bytes();
    assert_eq!(ids(&shadow_rows(&id, &events, &key)), ["h1"]);
    assert_eq!(unreadable_shadow_notes(&id, &events, &key), 1);
    // Both modes warn: `--json` must not drop rows silently (#5).
    for json in [false, true] {
        let (_, warning) = report(&f.home, AGENT, true, json, Utc::now()).unwrap();
        assert_eq!(
            warning,
            Some(UNREADABLE_NOTES.replace("{n}", "1")),
            "json={json}"
        );
    }
}

#[test]
fn labels_cannot_inject_terminal_control_codes() {
    let f = Fixture::new();
    f.shadow("h1", Decision::Allow, Some(1));
    f.answer("h1", false, CLI_SURFACE, "bash: ls\x1b[2K\rFAKE ROW\nallow");
    f.answer("h9", true, REVIEWER_SURFACE, "rm\x1b]0;x\x07 -r dist");
    // `--shadow` adds the coverage line (shadow-skip spec §8).
    for (out, lines) in [(f.report(true, false), 3), (f.report(false, false), 3)] {
        assert!(
            !out.contains('\x1b') && !out.contains('\r') && !out.contains('\x07'),
            "{out:?}"
        );
        assert_eq!(
            out.lines().count(),
            lines,
            "header, one row (and its undo): {out:?}"
        );
    }
}

#[test]
fn labels_cannot_hide_text_with_bidi_or_zero_width_chars() {
    let f = Fixture::new();
    f.answer(
        "h9",
        true,
        REVIEWER_SURFACE,
        "rm\u{202E}fdp.\u{200B}x\u{FEFF}\u{061C}",
    );
    for out in [f.report(true, false), f.report(false, false)] {
        for c in ['\u{202E}', '\u{200B}', '\u{FEFF}', '\u{061C}'] {
            assert!(!out.contains(c), "{c:?} leaked: {out:?}");
        }
    }
}

#[test]
fn printable_keeps_cjk_text_unescaped() {
    assert_eq!(printable("允許 ls 指令"), "允許 ls 指令");
}

/// Snapshot `rows` as `--json` prints them. Named without the module path:
/// this module is compiled into both the lib and the `mur` bin test targets,
/// and both must read the same file.
fn pin<T: serde::Serialize>(name: &str, rows: &T) {
    insta::with_settings!({ prepend_module_to_snapshot => false }, {
        insta::assert_snapshot!(name, serde_json::to_string_pretty(rows).unwrap());
    });
}

/// Fixed rows, so the snapshot is stable: this pins the `--json` shape,
/// including the fields `ReviewerVerdict` brings in from mur-common.
fn fixed_at() -> DateTime<Utc> {
    "2026-11-28T09:00:00Z".parse().unwrap()
}

#[test]
fn shadow_json_shape_is_pinned() {
    let v = verdict("h1", Decision::Allow, Some(2048));
    let rows = vec![ReleaseRow {
        hitl_id: v.hitl_id,
        at: fixed_at(),
        label: Some("bash: rm -rf build".into()),
        verdict: v.verdict,
        human: Some(false),
        eligible_bytes: v.eligible_bytes,
        paths: v.paths,
        matches_user_request: v.matches_user_request,
    }];
    pin("hitl_releases_shadow_json", &rows);
}

#[test]
fn releases_json_shape_is_pinned() {
    let rows = vec![ReviewerRelease {
        hitl_id: "h9".into(),
        action_hash: "hash-h9".into(),
        at: Some(fixed_at()),
        label: Some("bash: rm -r dist".into()),
        reason: Some("user asked".into()),
        turn: Some("t1".into()),
        model: Some("local-small".into()),
        undo: Some("mur agent hitl qa undo h9".into()),
        undo_note: None,
        turn_undo_only: false,
        verdict: None,
        not_restorable: vec!["dist/.key: redacted".into()],
    }];
    pin("hitl_releases_releases_json", &rows);
}

#[test]
fn plain_releases_json_lists_reviewer_answers() {
    let f = Fixture::new();
    f.answer("h9", true, REVIEWER_SURFACE, "bash: rm -r dist");
    f.answer("h1", true, CLI_SURFACE, "bash: make clean");
    let v: serde_json::Value = serde_json::from_str(&f.report(false, true)).unwrap();
    let rows = v.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{v}");
    assert_eq!(rows[0]["hitl_id"], "h9");
    assert_eq!(rows[0]["action_hash"], "hash-h9");
    assert_eq!(rows[0]["label"], "bash: rm -r dist");
}

mod skip_report {
    use mur_common::hitl::reviewer::{HitlShadowSkip, IneligibleReason, ShadowOutcome, SkipReason};

    use super::*;

    impl Fixture {
        fn skip(&self, hitl_id: &str, outcome: ShadowOutcome) {
            self.store()
                .record_shadow_skip(&HitlShadowSkip {
                    hitl_id: hitl_id.into(),
                    action_hash: format!("hash-{hitl_id}"),
                    detail: matches!(outcome, ShadowOutcome::NotEligible(_))
                        .then(|| "segment_head:cd".into()),
                    outcome,
                })
                .unwrap();
        }

        fn view(&self, view: View, json: bool) -> (String, Option<String>) {
            report_view(&self.home, AGENT, view, json, Utc::now()).unwrap()
        }
    }

    fn untrusted() -> ShadowOutcome {
        ShadowOutcome::Skipped(SkipReason::UntrustedOrigin)
    }

    fn unparsed() -> ShadowOutcome {
        ShadowOutcome::NotEligible(IneligibleReason::UnparsedCommand)
    }

    #[test]
    fn the_shadow_table_ends_with_a_coverage_line() {
        let f = Fixture::new();
        f.shadow("h1", Decision::Allow, Some(1));
        f.skip("h2", untrusted());
        f.skip("h3", unparsed());
        f.skip("h4", unparsed());
        let out = f.report(true, false);
        assert_eq!(
            out.lines().last().unwrap(),
            "judged 1 / 4 · skipped: untrusted_origin 1 · not eligible: unparsed_command 2",
            "{out}"
        );
        assert_eq!(
            out.lines().count(),
            3,
            "header, one verdict, coverage: {out}"
        );
    }

    #[test]
    fn skips_without_verdicts_still_report_coverage() {
        let f = Fixture::new();
        f.skip("h1", untrusted());
        let out = f.report(true, false);
        assert_eq!(out, "judged 0 / 1 · skipped: untrusted_origin 1\n");
    }

    #[test]
    fn json_is_still_the_verdict_array() {
        let f = Fixture::new();
        f.shadow("h1", Decision::Allow, Some(5));
        let before = f.report(true, true);
        f.skip("h2", untrusted());
        assert_eq!(
            f.report(true, true),
            before,
            "skip notes do not change --json"
        );
    }

    #[test]
    fn skipped_lists_records_newest_first_with_the_human_answer() {
        let f = Fixture::new();
        assert_eq!(f.view(View::Skipped, false).0, NO_SKIP_ROWS_FOR_TEST);
        f.skip("h1", untrusted());
        f.answer("h1", true, CLI_SURFACE, "bash: rm abc.txt");
        f.skip("h2", unparsed());
        let (out, _) = f.view(View::Skipped, false);
        let lines: Vec<&str> = out.lines().collect();
        assert!(
            lines[0].starts_with("WHEN") && lines[0].contains("STAGE"),
            "{out}"
        );
        assert!(lines[1].contains("not_eligible") && lines[1].contains("unparsed_command"));
        assert!(lines[1].contains("segment_head:cd"), "{out}");
        assert!(
            lines[0].contains("DETAIL") && lines[2].contains(" - "),
            "{out}"
        );
        assert!(
            lines[2].contains("untrusted_origin")
                && lines[2].contains("allow")
                && lines[2].contains("bash: rm abc.txt"),
            "{out}"
        );
        let v: serde_json::Value = serde_json::from_str(&f.view(View::Skipped, true).0).unwrap();
        let rows = v.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["hitl_id"], "h1");
        assert_eq!(rows[1]["stage"], "skipped");
        assert_eq!(rows[1]["reason"], "untrusted_origin");
        assert_eq!(rows[1]["label"], "bash: rm abc.txt");
        assert_eq!(rows[1]["human"], true);
        assert!(rows[1].get("detail").is_none(), "no detail, no key");
        assert_eq!(rows[0]["detail"], "segment_head:cd");
    }

    #[test]
    fn a_verdict_only_log_prints_what_it_did_before() {
        let f = Fixture::new();
        f.shadow("h1", Decision::Allow, Some(1));
        let out = f.report(true, false);
        assert_eq!(out.lines().last().unwrap(), "judged 1 / 1");
        assert!(f.view(View::Shadow, false).1.is_none(), "no warning");
    }

    #[test]
    fn unreadable_skip_notes_are_warned_about() {
        let f = Fixture::new();
        f.skip("h1", untrusted());
        let svc = ChannelService::open(&f.home).unwrap();
        svc.append_signed(
            &f.channel_id(),
            &f.identity,
            0,
            ChannelActor::Agent { id: AGENT.into() },
            EventKind::Note,
            serde_json::json!({ mur_common::hitl::reviewer::SHADOW_SKIP_PAYLOAD_KEY: {
                "hitl_id": "h2", "action_hash": "a", "stage": "skipped", "reason": "from_the_future"
            }}),
            None,
        )
        .unwrap();
        for json in [false, true] {
            let (_, w) = f.view(View::Shadow, json);
            let w = w.expect("warned");
            assert!(w.contains("1 signed shadow skip record"), "{w}");
            assert!(
                !w.contains("verdict"),
                "a skip note is not an unreadable verdict: {w}"
            );
        }
    }

    const NO_SKIP_ROWS_FOR_TEST: &str = "no shadow skip records yet\n";
}

/// One release in turn `t1`, and what the list says about undoing it as the
/// turn runs, ends without a saved undo, is swept, or ends with one.
#[test]
fn the_undo_named_is_one_that_works() {
    let f = Fixture::new();
    let project = f.home.join("proj");
    std::fs::create_dir(&project).unwrap();
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "i",
        ],
    ] {
        let mut git = std::process::Command::new("git");
        assert!(
            git.args(args)
                .current_dir(&project)
                .status()
                .unwrap()
                .success()
        );
    }
    let track =
        mur_track::TurnTrack::create(&project, "turn-t1", mur_track::TreeClone::Copy).unwrap();
    std::fs::write(track.path().join("a.o"), "obj").unwrap();
    track
        .checkpoint("h1", &[track.path().join("a.o")], 1 << 20)
        .unwrap();
    let mut v = verdict("h1", Decision::Allow, None).verdict;
    v.turn = Some("t1".into());
    v.set_track(track.path());
    f.store()
        .record_review_checked(&HitlResponse {
            reviewer_verdict: Some(v),
            hitl_id: "h1".into(),
            action_hash: "hash-h1".into(),
            allow: true,
            reason: String::new(),
            surface: REVIEWER_SURFACE.into(),
            issued_at: Some(Utc::now()),
            label: Some("bash: rm a.o".into()),
        })
        .unwrap();

    let out = f.report(false, false);
    assert!(out.contains("undo: mur agent hitl qa undo h1"), "{out}");

    track.release().unwrap();
    let out = f.report(false, false);
    assert!(!out.contains("undo: mur"), "{out}");
    assert!(out.contains("not applied to the project"), "{out}");
    assert!(out.contains("turn-t1"), "where the work is: {out}");
    assert!(
        out.contains("hitl-checkpoints"),
        "where the deleted files are: {out}"
    );

    let (root, path) = (track.project().to_path_buf(), track.path().to_path_buf());
    track.destroy().unwrap();
    let out = f.report(false, false);
    assert!(!out.contains("undo: mur"), "{out}");
    assert!(out.contains("undo: none"), "{out}");

    mur_track::UndoStore::new(&f.home.join("agents").join(AGENT))
        .snapshot("t1", &root, &path, &[])
        .unwrap();
    let out = f.report(false, false);
    assert!(out.contains("undo: mur agent turn undo qa t1"), "{out}");
}
