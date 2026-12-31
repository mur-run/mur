use super::*;
use crate::inject::hook::{InjectedItem, KindGroup};

/// A skill loaded through the real manifest parser, with stats that max
/// out every non-relevance scoring term (just used, always succeeded).
fn well_used_skill(yaml: &str) -> LoadedSkill {
    let manifest = mur_common::skill::parse_canonical(yaml).expect("fixture parses");
    let now = chrono::Utc::now();
    let mut stats = mur_common::skill::stats::SkillStats::new(&manifest.name, "1.0.0", "", now);
    stats.usage_count = 10;
    stats.success_count = 10;
    stats.last_success_at = Some(now);
    stats.first_successful_use_at = Some(now);
    LoadedSkill { manifest, stats }
}

fn skill_yaml(name: &str, desc: &str, tags: &str, scope_lines: &str) -> String {
    format!(
        "name: {name}\nversion: 1.0.0\npublisher: human:test\n\
         description: {desc}\ncategory: context\npriority: critical\n\
         tags: [{tags}]\n{scope_lines}content:\n  abstract: {desc}\n"
    )
}

fn names(items: &[InjectedItem]) -> Vec<&str> {
    items.iter().map(|i| i.name.as_str()).collect()
}

/// Repro for the www-new AGENTS.md leak: sync must apply the same scope
/// gate injection does, so a fleet skill or another repo's project skill
/// never lands in this repo's file — even when it matches the query.
#[test]
fn sync_excludes_skills_scoped_to_another_fleet_or_project() {
    let here = "/work/laravel-shop";
    let candidates = vec![
        well_used_skill(&skill_yaml(
            "laravel-migrations",
            "Run artisan migrate for laravel",
            "laravel",
            "",
        )),
        well_used_skill(&skill_yaml(
            "laravel-fleet-router",
            "Route laravel research questions",
            "laravel",
            "scope: fleet\nfleet: deep-research\n",
        )),
        well_used_skill(&skill_yaml(
            "laravel-other-repo",
            "Laravel notes from another repo",
            "laravel",
            "scope: project\nproject: /work/other-repo\n",
        )),
        well_used_skill(&skill_yaml(
            "laravel-this-repo",
            "Laravel notes for this repo",
            "laravel",
            &format!("scope: project\nproject: {here}\n"),
        )),
    ];
    let scope = ActiveScope {
        fleet: None,
        project: Some(here.into()),
        team: None,
    };

    let picked = select_sync_skills(candidates, "laravel", &scope, 20);
    let mut got = names(&picked);
    got.sort_unstable();

    assert_eq!(got, vec!["laravel-migrations", "laravel-this-repo"]);
}

/// A skill sharing no keyword with the project can still clear the
/// score floor on stats alone (the non-relevance weights sum to 0.55,
/// above the 0.42 floor). Sync writes into a repo file, so it must not.
#[test]
fn sync_excludes_skills_with_zero_relevance_to_the_project() {
    let candidates = vec![
        well_used_skill(&skill_yaml(
            "laravel-migrations",
            "Run artisan migrate for laravel",
            "laravel",
            "",
        )),
        well_used_skill(&skill_yaml(
            "go-fly-deploy",
            "Deployed to Fly.io",
            "golang",
            "",
        )),
    ];

    let picked = select_sync_skills(candidates, "laravel", &ActiveScope::default(), 20);

    assert_eq!(names(&picked), vec!["laravel-migrations"]);
}

fn make_item(desc: &str) -> InjectedItem {
    InjectedItem {
        name: "test".into(),
        description: desc.into(),
        content_text: "Do the thing".into(),
        kind_group: KindGroup::Knowledge,
    }
}

#[test]
fn test_markdown_format_with_markers() {
    let items = vec![make_item("Use bar")];
    let content = generate_sync_content_from_items(&items);
    assert!(content.contains("MUR:START"));
    assert!(content.contains("MUR:END"));
    assert!(content.contains("### Use bar"));
}

/// A file of the user's, and what a sync does to it.
struct Rules(tempfile::TempDir);

impl Rules {
    fn with(text: &str) -> Self {
        let rules = Self(tempfile::TempDir::new().unwrap());
        std::fs::write(rules.path(), text).unwrap();
        rules
    }
    fn path(&self) -> PathBuf {
        self.0.path().join(".cursorrules")
    }
    fn text(&self) -> String {
        std::fs::read_to_string(self.path()).unwrap()
    }
    fn write(&self, block: &str) -> Synced {
        let known = [make_item("Old"), make_item("Older")];
        write_sync_file(&self.path(), block, &known, &self.0.path().join("mur")).unwrap()
    }
    /// Sync a skill called `desc`, and return the copy that this saved.
    fn sync(&self, desc: &str) -> Option<String> {
        let saved = self.write(&block(desc)).saved;
        saved.map(|copy| std::fs::read_to_string(copy).unwrap())
    }
}

fn block(desc: &str) -> String {
    generate_sync_content_from_items(&[make_item(desc)])
}

/// The block as builds without a hash wrote it.
fn old_block(desc: &str) -> String {
    let block = block(desc);
    let hash_at = block.rfind(MARKER_HASH).unwrap();
    block[..hash_at].to_string() + MARKER_END
}

#[test]
fn a_rules_file_keeps_every_byte_the_user_wrote() {
    for own in [
        "Always use tabs.",
        "Always use tabs.\n",
        "Always use tabs.  \n\n\n",
        "Always use tabs.  \r\n\r\nNever use var.\r\n",
        " \n",
    ] {
        let rules = Rules::with(own);
        assert_eq!(rules.sync("First").as_deref(), Some(own));
        let below = "\nWritten below it.  \n";
        std::fs::write(rules.path(), rules.text() + below).unwrap();

        assert_eq!(rules.sync("Next"), None, "only MUR's own block changed");

        let text = rules.text();
        assert!(text.starts_with(own) && text.ends_with(below), "{text:?}");
        assert!(text.contains("Next") && !text.contains("First"), "{text:?}");
        let crlf = own.contains('\r');
        assert_eq!(text.contains("Next\r\n"), crlf, "{text:?}");
    }
}

#[test]
fn the_same_skills_do_not_change_the_file_again() {
    let rules = Rules::with("Mine.\r\n");
    assert!(rules.write(&block("A")).changed);
    let nothing = Synced {
        changed: false,
        saved: None,
    };
    assert_eq!(rules.write(&block("A")), nothing);
    // As git leaves it on another system.
    std::fs::write(rules.path(), rules.text().replace("\r\n", "\n")).unwrap();
    assert_eq!(rules.write(&block("A")), nothing);
    assert_eq!(rules.sync("B"), None, "still MUR's own block");
}

#[test]
fn an_edited_block_is_saved_before_it_is_replaced() {
    for block in [block("Old"), old_block("Old")] {
        let edited = format!("Mine.\n\n{}", block.replace("### Old", "### Old\nMy note."));
        let rules = Rules::with(&edited);
        assert_eq!(rules.sync("New"), Some(edited));
        assert_eq!(
            rules.text(),
            format!("Mine.\n\n{}", super::tests::block("New"))
        );
    }
}

/// The user can write about the markers, or show a block as an example.
#[test]
fn markers_in_the_users_own_text_are_left_alone() {
    let pair = format!("{MARKER_START}\nKEEP-THIS\n{MARKER_END}\n");
    let inline = format!("{MARKER_START} KEEP-THIS {MARKER_END}\n");
    let fenced = format!("```\n{}\nKEEP-THIS\n```\n", old_block("Example"));
    for example in [pair, inline, fenced] {
        for real in ["", &old_block("Real"), &block("Real")] {
            for own in [
                format!("{real}\n\n{example}end\n"),
                format!("{example}\n{real}\nend\n"),
            ] {
                let rules = Rules::with(&own);
                rules.sync("First");
                assert_eq!(rules.sync("Next"), None);
                let text = rules.text();
                assert!(text.contains(&example), "{own}\n-> {text}");
                assert!(text.contains("end\n"), "{own}\n-> {text}");
                assert_eq!(text.matches("### Next").count(), 1, "{own}\n-> {text}");
                for gone in ["### Real", "### First"] {
                    assert!(!text.contains(gone), "{own}\n-> {text}");
                }
            }
        }
    }
}

#[test]
fn a_skill_about_the_markers_does_not_end_the_block() {
    let mut item = make_item("A");
    item.content_text = format!("Example:\n{MARKER_START}\nx\n{MARKER_END}\r\nTAIL");
    let block = generate_sync_content_from_items(&[item]);
    let rules = Rules::with("Mine.\n");
    assert!(rules.write(&block).changed);
    assert!(!rules.write(&block).changed);
    assert_eq!(rules.sync("B"), None);
    assert!(!rules.text().contains("TAIL"), "{}", rules.text());
}

/// Nothing marks where that list ends, and the user may have written below.
#[test]
fn only_the_known_skills_of_an_unmarked_list_are_removed() {
    for header in OLD_FILE_HEADERS {
        let list = format!("{header}\n\n## Old\nDo the thing\n\n## Older\nDo the thing\n\n");
        for own in [
            "",
            "## Mine\nNever deploy on a Friday.\n",
            "# Mine\nNever deploy on a Friday.\n",
            "## Old\nDo the thing, but my way.\n",
        ] {
            let old = format!("{list}{own}");
            let rules = Rules::with(&old);
            assert_eq!(rules.sync("New"), Some(old));
            let text = rules.text();
            let gap = if own.is_empty() { "" } else { "\n" };
            assert_eq!(text, format!("{own}{gap}{}", block("New")));
        }
    }
    // The same list as git leaves it on Windows, and with only the user's
    // lines like that.
    let list = format!("{}\n\n## Old\nDo the thing\n\n", OLD_FILE_HEADERS[0]);
    let own = "## Mine\r\nNever deploy on a Friday.\r\n";
    for list in [list.replace('\n', "\r\n"), list] {
        let rules = Rules::with(&(list + own));
        rules.sync("New");
        let new = block("New").replace('\n', "\r\n");
        assert_eq!(rules.text(), format!("{own}\r\n{new}"));
    }
    // The user's own text that only begins the same way.
    let own = format!(
        "{} - my notes\n\n## Old\nDo the thing\n",
        OLD_FILE_HEADERS[0]
    );
    let rules = Rules::with(&own);
    rules.sync("New");
    assert!(rules.text().starts_with(&own), "{}", rules.text());
}

/// Without the section above it, such a line would lose its meaning.
#[test]
fn a_listed_skill_with_a_line_added_below_it_stays() {
    for newline in ["\n", "\r\n"] {
        for added in [
            "But never on a Friday.\n",
            "\nBut never on a Friday.\n",
            "### Except\nOn a Friday.\n",
        ] {
            let own = format!("## Old\nDo the thing\n{added}").replace('\n', newline);
            let list = format!("{}\n\n## Older\nDo the thing\n\n", OLD_FILE_HEADERS[0]);
            let rules = Rules::with(&(list.replace('\n', newline) + &own));
            rules.sync("New");
            let text = rules.text();
            assert!(text.starts_with(&own), "{text:?}");
            assert!(!text.contains("## Older"), "{text:?}");
        }
    }
}

/// Removing only the shorter one would leave the rest of the longer one.
#[test]
fn a_skill_that_begins_like_another_one_is_removed_as_a_whole() {
    let mut long = make_item("Old");
    long.content_text += "\n\n## Then\nCheck it.";
    let list = format!(
        "{}\n\n## Old\n{}\n\n",
        OLD_FILE_HEADERS[0], long.content_text
    );
    let rules = Rules::with(&list);
    let known = [make_item("Old"), long];
    let mur = rules.0.path().join("mur");
    write_sync_file(&rules.path(), &block("New"), &known, &mur).unwrap();
    assert_eq!(rules.text(), block("New"));
}

/// Without its beginning, the rest of the longer one would lose its meaning.
#[test]
fn an_edited_skill_that_begins_like_another_one_stays_whole() {
    let mut long = make_item("Old");
    long.content_text += "\n\n## Then\nCheck it.";
    let own = format!("## Old\n{} Twice.\n", long.content_text);
    let known = [make_item("Old"), long];
    // The shorter one can be in the list too, and that one is still MUR's.
    for short in ["", "\n## Old\nDo the thing\n"] {
        let rules = Rules::with(&format!("{}\n\n{own}{short}", OLD_FILE_HEADERS[0]));
        let mur = rules.0.path().join("mur");
        write_sync_file(&rules.path(), &block("New"), &known, &mur).unwrap();
        let text = rules.text();
        assert!(text.starts_with(&own), "{text}");
        assert_eq!(text.matches("## Old\n").count(), 1, "{text}");
    }
}

/// The text after a start marker without its end is the user's.
#[test]
fn a_missing_end_marker_never_costs_the_text_below_it() {
    let own = old_block("Broken").replace(MARKER_END, "Mine.\n");
    let rules = Rules::with(&own);
    rules.sync("Old");
    rules.sync("New");
    let text = rules.text();
    assert!(text.starts_with(&own) && text.contains("New"), "{text}");
    assert!(!text.contains("### Old"), "{text}");
}

#[test]
fn syncs_at_the_same_time_take_turns() {
    let rules = Rules::with("Mine.\n");
    rules.sync("Start");
    std::thread::scope(|scope| {
        for n in 0..8 {
            let rules = &rules;
            scope.spawn(move || {
                let long = format!("Skill {n} {}", "x".repeat(n * 5_000));
                for _ in 0..10 {
                    assert_eq!(rules.sync(&long), None, "a sync damaged the block");
                }
            });
        }
    });
    assert!(rules.text().starts_with("Mine.\n\n<!-- MUR:START"));
    assert_eq!(rules.sync("End"), None);
    assert_eq!(rules.text(), format!("Mine.\n\n{}", block("End")));
}

#[test]
#[cfg(unix)]
fn a_link_is_followed_only_inside_the_project() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("AGENTS.md"), "in").unwrap();
    std::fs::write(tmp.path().join("shared"), "out").unwrap();
    symlink("AGENTS.md", project.join(".cursorrules")).unwrap();
    symlink("../shared", project.join(".windsurfrules")).unwrap();

    let agents = project.canonicalize().unwrap().join("AGENTS.md");
    assert_eq!(file_to_sync(&project, ".cursorrules"), Some(agents));
    assert_eq!(file_to_sync(&project, ".windsurfrules"), None);
    assert_eq!(file_to_sync(&project, "missing"), None);

    let mur = tmp.path().join("mur");
    for file in [".cursorrules", ".windsurfrules"] {
        if let Some(path) = file_to_sync(&project, file) {
            write_sync_file(&path, &block("New"), &[], &mur).unwrap();
        }
    }
    let read = |path: PathBuf| std::fs::read_to_string(path).unwrap();
    let link = |file: &str| std::fs::read_link(project.join(file)).unwrap();
    assert_eq!(link(".cursorrules"), Path::new("AGENTS.md"));
    assert_eq!(link(".windsurfrules"), Path::new("../shared"));
    assert_eq!(
        read(project.join("AGENTS.md")),
        format!("in\n\n{}", block("New"))
    );
    assert_eq!(read(tmp.path().join("shared")), "out");
}

/// The upgrade path every existing user's file takes: their AGENTS.md was
/// written by an older build and contains `## Learned Patterns` inside the
/// MUR markers. After a sync it must say `## Learned Skills` with no
/// leftover of the old heading — otherwise the rename would leave every
/// synced file carrying both.
///
/// It works because the heading sits INSIDE the markers and
/// `write_sync_file` splices that whole region. Asserted rather than
/// reasoned, because the cost of being wrong is a stale line in a file
/// MUR does not own.
#[test]
fn a_resync_replaces_an_older_builds_heading() {
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("AGENTS.md");
    // Joined rather than one escaped literal: `cargo fmt` collapses a
    // `\`-continued string onto one line and keeps the indentation as
    // real spaces, which would leave the markers indented and the fixture
    // unlike any file a user actually has.
    let existing = [
        "# My Project",
        "",
        "Mine.",
        "",
        "<!-- MUR:START - Auto-generated by mur sync. Do not edit this section. -->",
        "## Learned Patterns",
        "",
        "### Old item",
        "old body",
        "",
        "<!-- MUR:END -->",
        "",
    ]
    .join("\n");
    std::fs::write(&path, &existing).unwrap();

    write_sync_file(&path, &block("New item"), &[], &tmp.path().join("mur")).unwrap();

    let out = std::fs::read_to_string(&path).unwrap();
    assert!(
        out.contains("My Project"),
        "the user's own content survives"
    );
    assert!(out.contains("## Learned Skills"), "got:\n{out}");
    assert!(
        !out.contains("## Learned Patterns"),
        "the old heading must not linger beside the new one; got:\n{out}"
    );
    assert!(
        !out.contains("Old item"),
        "the whole marked region is replaced"
    );
}

/// A file we cannot READ must never be replaced. `read_to_string` fails the
/// same way for a permission error as for a missing file, and treating the
/// two alike swaps a hand-written document for the generated block alone —
/// silent, total loss of the part of the file that is not ours.
#[test]
#[cfg(unix)]
fn unreadable_target_is_refused_not_overwritten() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("AGENTS.md");
    let original = "# My Project\n\nHand-written guidance.\n";
    std::fs::write(&path, original).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();

    let mur = tmp.path().join("mur");
    let err = write_sync_file(&path, &block("Pattern A"), &[], &mur).unwrap_err();
    assert!(err.to_string().contains("AGENTS.md"), "{err}");

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        original,
        "a failed read must leave the file untouched"
    );
}

/// Reordered markers must not splice: `&existing[..start] + content +
/// &existing[end..]` on a backwards pair duplicates the span between them
/// instead of replacing it. Append instead — worst case is a stale block
/// the user can delete, not mangled content.
#[test]
fn reversed_markers_append_instead_of_splicing() {
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("AGENTS.md");
    std::fs::write(
        &path,
        "# My Project\n<!-- MUR:END -->\nstranded\n<!-- MUR:START - Auto-generated by mur sync. Do not edit this section. -->\n",
    )
    .unwrap();

    let mur = tmp.path().join("mur");
    write_sync_file(&path, &block("Pattern A"), &[], &mur).unwrap();

    let result = std::fs::read_to_string(&path).unwrap();
    assert!(result.contains("My Project"), "{result}");
    assert!(result.contains("stranded"), "{result}");
    assert!(result.contains("Pattern A"), "{result}");
}

/// The target is replaced by rename, so no reader ever sees a half-written
/// file and no temp file is left behind.
#[test]
fn write_leaves_no_temp_file() {
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("AGENTS.md");
    std::fs::write(&path, "# My Project\n").unwrap();

    let mur = tmp.path().join("mur");
    write_sync_file(&path, &block("Pattern A"), &[], &mur).unwrap();

    let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "AGENTS.md" && n != "mur")
        .collect();
    assert!(leftovers.is_empty(), "left behind: {leftovers:?}");
}
