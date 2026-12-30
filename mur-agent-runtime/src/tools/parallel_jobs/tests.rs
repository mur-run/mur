//! #2379: the built-in `parallel_jobs` asks the daemon; it never runs jobs.

use super::*;
use mur_common::agent::McpServerEntry;

#[cfg(windows)]
const WORK: &str = r"C:\work";
#[cfg(not(windows))]
const WORK: &str = "/work";

fn home(config: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("config.yaml"), config).unwrap();
    tmp
}

const CFG: &str = "parallel_jobs:\n  targets: [coder, qa]\n";

fn beat(home: &Path, at: chrono::DateTime<chrono::Utc>) {
    let path = mur_common::paths::daemon_heartbeat_path(home);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        serde_json::to_string(&mur_track::daemon_heartbeat::DaemonHeartbeat::current(
            1,
            at,
            Some(at),
        ))
        .unwrap(),
    )
    .unwrap();
}

fn tool(home: &Path, id: Option<AgentIdentity>) -> ParallelJobsTool {
    ParallelJobsTool {
        mur_home: home.to_path_buf(),
        agent_name: "pm".into(),
        signing: id.map(Arc::new),
        key_version: 0,
        session_cwd: None,
    }
}

fn pending(home: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(home.join(JOBS_DISPATCH_REQUEST_DIR))
        .map(|d| {
            d.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "yaml"))
                .collect()
        })
        .unwrap_or_default()
}

fn input() -> serde_json::Value {
    serde_json::json!({
        "jobs": [{"description": "build it", "agent": "coder"}, {"description": "test it"}],
        "agent": "qa",
        "cwd": WORK,
    })
}

#[test]
fn parse_applies_the_default_agent_and_clamps_concurrency() {
    let mut v = input();
    v["max_concurrency"] = serde_json::json!(999);
    let p = parse_input(&v, None).unwrap();
    assert_eq!(p.jobs[0].agent, "coder");
    assert_eq!(p.jobs[1].agent, "qa");
    assert_eq!(p.max_concurrency as usize, MAX_JOBS);
    assert_eq!(p.cwd.as_deref(), Some(Path::new(WORK)));
    assert!(!p.cwd_inferred);
}

#[test]
fn parse_refuses_bad_shapes() {
    for bad in [
        serde_json::json!({}),
        serde_json::json!({"jobs": []}),
        serde_json::json!({"jobs": [{"description": "x"}]}),
        serde_json::json!({"jobs": [{"description": "x", "agent": "qa"}], "cwd": "rel/dir"}),
    ] {
        assert!(
            matches!(parse_input(&bad, None), Err(ToolError::InvalidInput(_))),
            "{bad}"
        );
    }
}

#[test]
fn precheck_names_the_config_key_that_refused() {
    let cfg: ParallelJobsConfig = serde_yaml_ng::from_str("targets: [coder]").unwrap();
    let job = |a: &str| {
        vec![RequestedJob {
            description: "d".into(),
            agent: a.into(),
        }]
    };
    assert!(precheck(&cfg, "pm", &job("Coder")).is_ok(), "case-folded");
    let e = precheck(&cfg, "pm", &job("qa")).unwrap_err().to_string();
    assert!(e.contains("parallel_jobs.targets"), "{e}");
    assert!(matches!(
        precheck(&cfg, "pm", &job("pm")),
        Err(ToolError::InvalidInput(_))
    ));

    let gated: ParallelJobsConfig =
        serde_yaml_ng::from_str("targets: [coder]\nrequesters: [mur]").unwrap();
    let e = precheck(&gated, "pm", &job("coder"))
        .unwrap_err()
        .to_string();
    assert!(e.contains("parallel_jobs.requesters"), "{e}");
}

#[test]
fn enabled_needs_targets_and_respects_requesters() {
    let none: ParallelJobsConfig = serde_yaml_ng::from_str("targets: []").unwrap();
    assert!(!enabled_in(&none, "pm"), "no targets: nothing to offer");
    let any: ParallelJobsConfig = serde_yaml_ng::from_str("targets: [coder]").unwrap();
    assert!(enabled_in(&any, "pm"), "empty requesters = any agent (Q1)");
    let gated: ParallelJobsConfig =
        serde_yaml_ng::from_str("targets: [coder]\nrequesters: [mur]").unwrap();
    assert!(enabled_in(&gated, "mur"));
    assert!(!enabled_in(&gated, "pm"));
}

#[test]
fn only_murs_own_mcp_server_is_shadowed() {
    let entry = |name: &str, cmd: &str| McpServerEntry {
        name: name.into(),
        command: cmd.into(),
        ..serde_yaml_ng::from_str("name: x\ncommand: x").unwrap()
    };
    let names = shadowed_mcp_names(&[
        entry("mur-tools", "/Users/u/.mur/mcp-servers/mur-mcp-server"),
        entry("bare", "mur-mcp-server"),
        entry("other", "/opt/bin/jobs-server"),
    ]);
    assert_eq!(
        names,
        vec![
            "mcp__mur-tools__parallel_jobs".to_string(),
            "mcp__bare__parallel_jobs".to_string()
        ]
    );
}

#[tokio::test]
async fn a_dead_daemon_refuses_and_writes_nothing() {
    let h = home(CFG);
    let err = tool(h.path(), Some(AgentIdentity::generate()))
        .execute(input())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("mur daemon start"), "{err}");
    assert!(pending(h.path()).is_empty());
}

/// #2547: a live daemon from before protocol versioning cannot be fixed by
/// `mur daemon start` (it would exit on the singleton lock).
#[tokio::test]
async fn a_too_old_daemon_refuses_with_the_restart_message() {
    let h = home(CFG);
    let path = mur_common::paths::daemon_heartbeat_path(h.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    std::fs::write(
        &path,
        serde_json::json!({"pid": 1, "heartbeat_at": now}).to_string(),
    )
    .unwrap();
    let err = tool(h.path(), Some(AgentIdentity::generate()))
        .execute(input())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("mur daemon restart"), "{err}");
    assert!(!err.contains("mur daemon start"), "{err}");
    assert!(pending(h.path()).is_empty());
}

#[tokio::test]
async fn no_key_refuses_and_writes_nothing() {
    let h = home(CFG);
    beat(h.path(), chrono::Utc::now());
    assert!(tool(h.path(), None).execute(input()).await.is_err());
    assert!(pending(h.path()).is_empty());
}

#[tokio::test]
async fn a_target_outside_the_allowlist_writes_nothing() {
    let h = home("parallel_jobs:\n  targets: [coder]\n");
    beat(h.path(), chrono::Utc::now());
    let err = tool(h.path(), Some(AgentIdentity::generate()))
        .execute(input())
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::NotAuthorized(_)), "{err}");
    assert!(pending(h.path()).is_empty());
}

#[tokio::test]
async fn a_live_daemon_gets_a_signed_request_matching_the_handle() {
    let h = home(CFG);
    beat(h.path(), chrono::Utc::now());
    let id = AgentIdentity::generate();
    let pubkey = id.verifying_key_bytes();
    let mut v = input();
    v["yes"] = serde_json::json!(true);
    let out = tool(h.path(), Some(id)).execute(v).await.unwrap();
    let reply: serde_json::Value = serde_json::from_str(&out.text).unwrap();

    let files = pending(h.path());
    assert_eq!(files.len(), 1);
    let req: JobsDispatchRequest =
        serde_yaml_ng::from_str(&std::fs::read_to_string(&files[0]).unwrap()).unwrap();
    assert!(req.verify(&pubkey), "signed with the requester's own key");
    assert_eq!(req.dispatch.requested_by, "pm");
    assert_eq!(reply["run_id"], req.dispatch.run_id.as_str());
    assert_eq!(reply["channel_id"], req.dispatch.channel_id.as_str());
    assert_eq!(reply["status"], "dispatched");
    assert!(req.dispatch.check_shape().is_ok());
    // Q3: the request has no way to carry it, and the model is told.
    // Check for a `yes` key, not the substring: the file carries a base64
    // signature and random ids, which spell "yes" by chance now and then.
    let raw: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&std::fs::read_to_string(&files[0]).unwrap()).unwrap();
    assert!(!has_key(&raw, "yes"), "{raw:?}");
    assert!(
        reply["note"]
            .as_str()
            .unwrap()
            .contains("`yes` was ignored")
    );
}

/// True if `key` appears as a mapping key anywhere in `v`.
fn has_key(v: &serde_yaml_ng::Value, key: &str) -> bool {
    match v {
        serde_yaml_ng::Value::Mapping(m) => m
            .iter()
            .any(|(k, val)| k.as_str() == Some(key) || has_key(val, key)),
        serde_yaml_ng::Value::Sequence(xs) => xs.iter().any(|x| has_key(x, key)),
        serde_yaml_ng::Value::Tagged(t) => has_key(&t.value, key),
        _ => false,
    }
}

fn map_with_mcp() -> std::collections::HashMap<String, Arc<dyn ToolExecutor>> {
    let mut m: std::collections::HashMap<String, Arc<dyn ToolExecutor>> = Default::default();
    for n in [
        "mcp__mur-tools__parallel_jobs",
        "mcp__mur-tools__mur_job_status",
    ] {
        // Any executor will do: only the map key is under test.
        let stand_in = tool(Path::new("/nonexistent"), None);
        m.insert(n.into(), Arc::new(stand_in));
    }
    m
}

fn mur_tools() -> Vec<McpServerEntry> {
    vec![McpServerEntry {
        name: "mur-tools".into(),
        command: "mur-mcp-server".into(),
        ..serde_yaml_ng::from_str("name: x\ncommand: x").unwrap()
    }]
}

#[test]
fn register_replaces_the_mcp_tool_and_keeps_its_siblings() {
    let h = home(CFG);
    let cfg: ParallelJobsConfig = serde_yaml_ng::from_str("targets: [coder]").unwrap();
    let mut map = map_with_mcp();
    let gone = register(
        &mut map,
        &cfg,
        &mut vec![],
        &mur_tools(),
        tool(h.path(), None),
    );
    assert_eq!(gone, vec!["mcp__mur-tools__parallel_jobs".to_string()]);
    assert!(map.contains_key(PARALLEL_JOBS));
    assert!(!map.contains_key("mcp__mur-tools__parallel_jobs"));
    assert!(
        map.contains_key("mcp__mur-tools__mur_job_status"),
        "status polling stays on MCP"
    );
}

#[test]
fn register_is_a_no_op_when_not_offered_or_denied() {
    let h = home(CFG);
    let off: ParallelJobsConfig = serde_yaml_ng::from_str("targets: []").unwrap();
    let mut map = map_with_mcp();
    assert!(
        register(
            &mut map,
            &off,
            &mut vec![],
            &mur_tools(),
            tool(h.path(), None)
        )
        .is_empty()
    );
    assert!(map.contains_key("mcp__mur-tools__parallel_jobs") && !map.contains_key(PARALLEL_JOBS));

    let on: ParallelJobsConfig = serde_yaml_ng::from_str("targets: [coder]").unwrap();
    let mut deny: Vec<mur_common::agent::ToolRule> =
        serde_yaml_ng::from_str("- pattern: parallel_jobs\n  policy: deny").unwrap();
    let mut map = map_with_mcp();
    assert!(register(&mut map, &on, &mut deny, &mur_tools(), tool(h.path(), None)).is_empty());
    assert!(map.contains_key("mcp__mur-tools__parallel_jobs") && !map.contains_key(PARALLEL_JOBS));
}

/// Review P2 (#2386): a deny written for the MCP tool, exact or server-wide,
/// keeps the built-in out too — and leaves the (denied) MCP entry where the
/// policy layer already refuses it.
#[test]
fn a_deny_on_the_replaced_mcp_tool_keeps_the_built_in_out() {
    let h = home(CFG);
    let on: ParallelJobsConfig = serde_yaml_ng::from_str("targets: [coder]").unwrap();
    for pattern in [
        "mcp__mur-tools__parallel_jobs",
        "mcp__mur-tools__*",
        "mcp__*",
    ] {
        let mut deny: Vec<mur_common::agent::ToolRule> =
            serde_yaml_ng::from_str(&format!("- pattern: \"{pattern}\"\n  policy: deny")).unwrap();
        let mut map = map_with_mcp();
        assert!(
            register(&mut map, &on, &mut deny, &mur_tools(), tool(h.path(), None)).is_empty(),
            "{pattern}"
        );
        assert!(!map.contains_key(PARALLEL_JOBS), "{pattern}");
        assert!(
            map.contains_key("mcp__mur-tools__parallel_jobs"),
            "{pattern}"
        );
    }
    // An allow on the MCP name (or a deny on an unrelated one) changes nothing.
    let mut rules: Vec<mur_common::agent::ToolRule> = serde_yaml_ng::from_str(
        "- pattern: mcp__mur-tools__parallel_jobs\n  policy: allow\n- pattern: mcp__other__*\n  policy: deny",
    )
    .unwrap();
    let mut map = map_with_mcp();
    assert!(
        !register(
            &mut map,
            &on,
            &mut rules,
            &mur_tools(),
            tool(h.path(), None)
        )
        .is_empty()
    );
    assert!(map.contains_key(PARALLEL_JOBS));
}

/// Review P3 (#2386): an `ask` written for the MCP tool survives the swap even
/// under a blanket `allow`, while an explicit rule on the built-in still wins.
#[test]
fn an_ask_on_the_replaced_mcp_tool_still_asks() {
    use mur_common::agent::{ToolPolicy, resolve_tool_policy};
    let h = home(CFG);
    let on: ParallelJobsConfig = serde_yaml_ng::from_str("targets: [coder]").unwrap();
    for pattern in ["mcp__mur-tools__parallel_jobs", "mcp__mur-tools__*"] {
        let mut rules: Vec<mur_common::agent::ToolRule> = serde_yaml_ng::from_str(&format!(
            "- pattern: \"*\"\n  policy: allow\n- pattern: \"{pattern}\"\n  policy: ask"
        ))
        .unwrap();
        let mut map = map_with_mcp();
        assert!(
            !register(
                &mut map,
                &on,
                &mut rules,
                &mur_tools(),
                tool(h.path(), None)
            )
            .is_empty()
        );
        assert_eq!(
            resolve_tool_policy(&rules, PARALLEL_JOBS),
            ToolPolicy::Ask,
            "{pattern}"
        );
    }
    // An exact rule on the built-in is the user's word for it: left alone.
    let mut rules: Vec<mur_common::agent::ToolRule> = serde_yaml_ng::from_str(
        "- pattern: parallel_jobs\n  policy: allow\n- pattern: mcp__mur-tools__parallel_jobs\n  policy: ask",
    )
    .unwrap();
    let mut map = map_with_mcp();
    register(
        &mut map,
        &on,
        &mut rules,
        &mur_tools(),
        tool(h.path(), None),
    );
    assert_eq!(
        resolve_tool_policy(&rules, PARALLEL_JOBS),
        ToolPolicy::Allow
    );
}

/// Review F1/F2 (#2386): the MCP name asks without an `ask` written on it —
/// by default (no rule), or through an `allow` lifted by a declared `risk:` —
/// and a glob `allow` on the built-in must not wave the fan-out through.
#[test]
fn an_implicit_ask_on_the_replaced_mcp_tool_still_asks() {
    use crate::task_runner::effective_tool_policy;
    use mur_common::agent::{ToolPolicy, resolve_tool_rule};
    use mur_common::hitl::RiskTier;
    let h = home(CFG);
    let on: ParallelJobsConfig = serde_yaml_ng::from_str("targets: [coder]").unwrap();
    let cases = [
        // F1: nothing on the MCP name (default ask), `p*` written for `propose`.
        ("- pattern: \"p*\"\n  policy: allow", None),
        // F2: MCP allow carrying `risk: spend`, blanket allow on the rest.
        (
            "- pattern: \"*\"\n  policy: allow\n- pattern: mcp__mur-tools__parallel_jobs\n  policy: allow\n  risk: spend",
            Some(RiskTier::Spend),
        ),
    ];
    for (yaml, risk) in cases {
        let mut rules: Vec<mur_common::agent::ToolRule> = serde_yaml_ng::from_str(yaml).unwrap();
        let mut map = map_with_mcp();
        assert!(
            !register(
                &mut map,
                &on,
                &mut rules,
                &mur_tools(),
                tool(h.path(), None)
            )
            .is_empty(),
            "{yaml}"
        );
        assert_eq!(
            effective_tool_policy(&rules, PARALLEL_JOBS),
            ToolPolicy::Ask,
            "{yaml}"
        );
        assert_eq!(
            resolve_tool_rule(&rules, PARALLEL_JOBS).and_then(|r| r.risk),
            risk,
            "{yaml}"
        );
    }
    // The MCP name is explicitly allowed with no risk: nothing is carried.
    let mut rules: Vec<mur_common::agent::ToolRule> = serde_yaml_ng::from_str(
        "- pattern: \"*\"\n  policy: allow\n- pattern: mcp__mur-tools__parallel_jobs\n  policy: allow",
    )
    .unwrap();
    let mut map = map_with_mcp();
    register(
        &mut map,
        &on,
        &mut rules,
        &mur_tools(),
        tool(h.path(), None),
    );
    assert!(!rules.iter().any(|r| r.pattern == PARALLEL_JOBS));
}

/// The one request in the inbox.
fn dropped(home: &Path) -> JobsDispatchRequest {
    let files = pending(home);
    assert_eq!(files.len(), 1);
    serde_yaml_ng::from_str(&std::fs::read_to_string(&files[0]).unwrap()).unwrap()
}

/// #3313: the asked deadline is signed into the request, and the reply names
/// the one in force, which the user's own may shorten.
#[tokio::test]
async fn a_deadline_is_signed_and_the_reply_names_the_one_in_force() {
    for (config, asked, sent, in_force) in [
        (CFG.to_string(), Some("2h"), Some(7200), Some("2h")),
        (
            format!("{CFG}  deadline: 30m\n"),
            Some("2h"),
            Some(7200),
            Some("30m"),
        ),
        (format!("{CFG}  deadline: 30m\n"), None, None, Some("30m")),
        (CFG.to_string(), None, None, None),
    ] {
        let h = home(&config);
        beat(h.path(), chrono::Utc::now());
        let mut v = input();
        if let Some(d) = asked {
            v["deadline"] = serde_json::json!(d);
        }
        let out = tool(h.path(), Some(AgentIdentity::generate()))
            .execute(v)
            .await
            .unwrap();
        let reply: serde_json::Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(dropped(h.path()).dispatch.deadline_secs, sent, "{config}");
        assert_eq!(reply["deadline"].as_str(), in_force, "{config}");
    }
}

#[tokio::test]
async fn a_deadline_that_is_no_duration_writes_nothing() {
    let h = home(CFG);
    beat(h.path(), chrono::Utc::now());
    let mut v = input();
    v["deadline"] = serde_json::json!("soon");
    let err = tool(h.path(), Some(AgentIdentity::generate()))
        .execute(v)
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::InvalidInput(_)), "{err}");
    assert!(pending(h.path()).is_empty());
}

/// #3313: a daemon from before `deadline` would refuse the request where only
/// its log says so. Say it here instead, and only for a request that needs it.
#[tokio::test]
async fn an_older_daemon_is_named_for_a_deadline_and_still_serves_the_rest() {
    let h = home(CFG);
    let path = mur_common::paths::daemon_heartbeat_path(h.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let now = chrono::Utc::now();
    let beat = serde_json::json!({
        "pid": 1, "protocol": mur_track::daemon_heartbeat::DAEMON_PROTOCOL,
        "heartbeat_at": now, "last_sweep_ok_at": now,
    });
    std::fs::write(&path, beat.to_string()).unwrap();
    let t = tool(h.path(), Some(AgentIdentity::generate()));

    let mut v = input();
    v["deadline"] = serde_json::json!("30m");
    let err = t.execute(v).await.unwrap_err().to_string();
    assert!(err.contains("mur daemon restart"), "{err}");
    assert!(pending(h.path()).is_empty());

    t.execute(input()).await.unwrap();
    assert_eq!(dropped(h.path()).dispatch.deadline_secs, None);
}
