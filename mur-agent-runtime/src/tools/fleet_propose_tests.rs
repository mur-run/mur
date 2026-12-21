use super::*;

const CURRENT: &str = "name: council\nchannel_id: fleet-council\nmembers: [a, b]\n\
procedure:\n  - {id: s, member: a, task: one}\n";
const PROPOSED: &str = "name: council\nchannel_id: fleet-council\nmembers: [a, b]\n\
procedure:\n  - {id: s, member: a, task: two}\n";

struct Env {
    _tmp: tempfile::TempDir,
    tool: FleetProposeTool,
}

fn env() -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let mur_home = tmp.path().join("mur");
    let fleet_dir = mur_home.join("fleets").join("council");
    std::fs::create_dir_all(&fleet_dir).unwrap();
    std::fs::write(fleet_dir.join("fleet.yaml"), CURRENT).unwrap();
    let agent_home = mur_home.join("agents").join("coder");
    std::fs::create_dir_all(&agent_home).unwrap();
    Env {
        tool: FleetProposeTool {
            mur_home,
            agent_home,
            agent_name: "coder".into(),
        },
        _tmp: tmp,
    }
}

impl Env {
    fn proposals(&self) -> Vec<FleetProposal> {
        let dir = self.tool.agent_home.join(FLEET_PROPOSAL_DIR);
        let Ok(rd) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        rd.flatten()
            .map(|e| serde_yaml_ng::from_str(&std::fs::read_to_string(e.path()).unwrap()).unwrap())
            .collect()
    }

    async fn propose(&self, yaml: &str) -> Result<ToolOutput, ToolError> {
        self.tool
            .execute(serde_json::json!({
                "fleet": "council", "fleet_yaml": yaml, "reason": "step s says two"
            }))
            .await
    }
}

#[tokio::test]
async fn a_proposal_lands_in_the_agent_home_and_touches_nothing_else() {
    let e = env();
    let out = e.propose(PROPOSED).await.unwrap();
    assert!(out.text.contains("PROPOSAL"), "{}", out.text);
    assert!(
        out.text.contains("mur fleet proposal accept coder"),
        "{}",
        out.text
    );

    let ps = e.proposals();
    assert_eq!(ps.len(), 1);
    assert_eq!(ps[0].fleet_yaml, PROPOSED);
    assert_eq!(ps[0].base_sha256, content_sha256(CURRENT.as_bytes()));
    assert_eq!(ps[0].reason.as_deref(), Some("step s says two"));
    let on_disk =
        std::fs::read_to_string(e.tool.mur_home.join("fleets/council/fleet.yaml")).unwrap();
    assert_eq!(on_disk, CURRENT, "proposing must never write the fleet");
}

#[tokio::test]
async fn a_file_that_would_not_load_is_refused_up_front() {
    let e = env();
    let bad = PROPOSED.replace("member: a", "member: ghost");
    let err = e.propose(&bad).await.unwrap_err().to_string();
    assert!(err.contains("would not load"), "{err}");
    assert!(e.proposals().is_empty());
}

#[tokio::test]
async fn renaming_or_rechanneling_is_refused() {
    let e = env();
    let err = e
        .propose(&PROPOSED.replace("fleet-council", "fleet-other"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("channel"), "{err}");
    assert!(e.proposals().is_empty());
}

#[tokio::test]
async fn an_unchanged_file_or_a_missing_fleet_is_refused() {
    let e = env();
    assert!(e.propose(CURRENT).await.is_err());
    let err = e
        .tool
        .execute(serde_json::json!({"fleet": "nope", "fleet_yaml": PROPOSED}))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("mur fleet create"), "{err}");
    let err = e
        .tool
        .execute(serde_json::json!({"fleet": "../x", "fleet_yaml": PROPOSED}))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("invalid fleet name"), "{err}");
}

#[tokio::test]
async fn a_revision_replaces_the_draft_it_revises() {
    let e = env();
    e.propose(PROPOSED).await.unwrap();
    let revised = PROPOSED.replace("task: two", "task: three");
    e.propose(&revised).await.unwrap();
    let ps = e.proposals();
    assert_eq!(ps.len(), 1, "one live proposal per fleet");
    assert_eq!(ps[0].fleet_yaml, revised);
}
