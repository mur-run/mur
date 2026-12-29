/// The message that cost an investigation an hour. `PermissionDenied` from
/// a spawn is the kernel sandbox refusing an exec, not a broken install —
/// the raw OS text reads like the latter.
#[test]
fn a_denied_spawn_names_the_sandbox_and_the_grant() {
    let e = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let msg = super::spawn_error_message("agent-browser", &e);
    assert!(msg.contains("sandbox"), "{msg}");
    assert!(msg.contains("deep-research setup"), "{msg}");
    // and it must not leave the reader thinking plain fetch is gone too
    assert!(msg.contains("`fetch` still works"), "{msg}");
}

/// Any other spawn failure keeps the OS text — inventing a sandbox story
/// for a missing binary would be the same mistake pointing the other way.
#[test]
fn other_spawn_failures_keep_their_own_error() {
    let e = std::io::Error::from(std::io::ErrorKind::NotFound);
    let msg = super::spawn_error_message("agent-browser", &e);
    assert!(!msg.contains("sandbox"), "{msg}");
    assert!(msg.starts_with("spawn agent-browser:"), "{msg}");
}

use super::*;

#[test]
fn render_proxy_flag_reads_http_proxy_env() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    // SAFETY: guarded by RENDER_ENV_LOCK.
    envg.unset_var("HTTP_PROXY");
    envg.unset_var("HTTPS_PROXY");
    assert_eq!(render_proxy_flag(), None);
    envg.set_var("HTTP_PROXY", "http://tok:@127.0.0.1:5555");
    assert_eq!(
        render_proxy_flag().as_deref(),
        Some("http://tok:@127.0.0.1:5555")
    );
    envg.unset_var("HTTP_PROXY");
}

#[test]
#[allow(clippy::comparison_to_empty)] // brief's exact assertion form is the contract
fn lightpanda_command_forces_empty_args() {
    let cfg = BrowserCfg {
        agent_browser_bin: "agent-browser".into(),
        lightpanda_path: Some("/x/lightpanda".into()),
        chrome_stealth_args: "--no-sandbox".into(),
        render_engine: crate::browser::RenderEngine::AgentBrowser,
        obscura_path: None,
        chromium_path: None,
    };
    let argv = build_fetch_argv("https://example.com", &cfg, false);
    // lightpanda tier MUST pass --args "" and --executable-path, and MUST NOT carry stealth args
    assert!(argv.windows(2).any(|w| w[0] == "--args" && w[1] == ""));
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--executable-path" && w[1] == "/x/lightpanda")
    );
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--engine" && w[1] == "lightpanda")
    );
    assert!(!argv.iter().any(|a| a.contains("no-sandbox")));
}
#[test]
fn chrome_tier_carries_stealth_args() {
    let cfg = BrowserCfg {
        agent_browser_bin: "agent-browser".into(),
        lightpanda_path: Some("/x/lightpanda".into()),
        chrome_stealth_args: "--no-sandbox,--disable-blink-features=AutomationControlled".into(),
        render_engine: crate::browser::RenderEngine::AgentBrowser,
        obscura_path: None,
        chromium_path: None,
    };
    let argv = build_fetch_argv("https://example.com", &cfg, true);
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--engine" && w[1] == "chrome")
    );
    // Stealth flags travel as ONE `--args` value (agent-browser parses a
    // bare `--no-sandbox` as a subcommand and errors), never as bare argv.
    assert!(argv.windows(2).any(|w| w[0] == "--args"
        && w[1] == "--no-sandbox,--disable-blink-features=AutomationControlled"));
    assert!(!argv.iter().any(|a| a == "--no-sandbox"));
}
#[test]
fn preflight_degrades_when_lightpanda_missing() {
    let cfg = BrowserCfg {
        agent_browser_bin: "agent-browser".into(),
        lightpanda_path: None,
        chrome_stealth_args: String::new(),
        render_engine: crate::browser::RenderEngine::AgentBrowser,
        obscura_path: None,
        chromium_path: None,
    };
    // With no lightpanda path, preflight must not claim Full.
    assert!(!matches!(
        preflight_from_versions(true, Some("0.31.1"), &cfg),
        Preflight::Full
    ));
}
#[test]
fn preflight_full_when_all_present() {
    let cfg = BrowserCfg {
        agent_browser_bin: "agent-browser".into(),
        lightpanda_path: Some("/x/lightpanda".into()),
        chrome_stealth_args: String::new(),
        render_engine: crate::browser::RenderEngine::AgentBrowser,
        obscura_path: None,
        chromium_path: None,
    };
    assert!(matches!(
        preflight_from_versions(true, Some("0.31.1"), &cfg),
        Preflight::Full
    ));
}
#[test]
fn preflight_reports_too_old_version() {
    let cfg = BrowserCfg {
        agent_browser_bin: "agent-browser".into(),
        lightpanda_path: Some("/x/lightpanda".into()),
        chrome_stealth_args: String::new(),
        render_engine: crate::browser::RenderEngine::AgentBrowser,
        obscura_path: None,
        chromium_path: None,
    };
    assert!(matches!(
        preflight_from_versions(true, Some("0.27.0"), &cfg),
        Preflight::AgentBrowserTooOld(v) if v == "0.27.0"
    ));
}
#[test]
fn preflight_flags_missing_obscura() {
    let cfg = BrowserCfg {
        agent_browser_bin: "agent-browser".into(),
        lightpanda_path: None,
        chrome_stealth_args: String::new(),
        render_engine: RenderEngine::Obscura,
        obscura_path: Some("/nonexistent/obscura".into()),
        chromium_path: None,
    };
    assert_eq!(preflight(&cfg), Preflight::ObscuraMissing);
}
#[test]
fn preflight_flags_missing_lightpanda_native() {
    let none_path = BrowserCfg {
        agent_browser_bin: "agent-browser".into(),
        lightpanda_path: None,
        chrome_stealth_args: String::new(),
        render_engine: RenderEngine::Lightpanda,
        obscura_path: None,
        chromium_path: None,
    };
    assert_eq!(preflight(&none_path), Preflight::LightpandaMissing);

    let nonexistent = BrowserCfg {
        lightpanda_path: Some("/nonexistent/lightpanda".into()),
        ..none_path
    };
    assert_eq!(preflight(&nonexistent), Preflight::LightpandaMissing);
}
#[test]
fn preflight_missing_when_absent() {
    let cfg = BrowserCfg {
        agent_browser_bin: "agent-browser".into(),
        lightpanda_path: Some("/x/lightpanda".into()),
        chrome_stealth_args: String::new(),
        render_engine: crate::browser::RenderEngine::AgentBrowser,
        obscura_path: None,
        chromium_path: None,
    };
    assert!(matches!(
        preflight_from_versions(false, None, &cfg),
        Preflight::AgentBrowserMissing
    ));
}
#[test]
fn preflight_unparseable_version_is_not_full() {
    // agent-browser ran (present) but its version output couldn't be
    // parsed → must NOT silently proceed as Full even with lightpanda
    // present; degrade to AgentBrowserTooOld("unknown").
    let cfg = BrowserCfg {
        agent_browser_bin: "agent-browser".into(),
        lightpanda_path: Some("/x/lightpanda".into()),
        chrome_stealth_args: String::new(),
        render_engine: crate::browser::RenderEngine::AgentBrowser,
        obscura_path: None,
        chromium_path: None,
    };
    let pf = preflight_from_versions(true, None, &cfg);
    assert!(!matches!(pf, Preflight::Full));
    assert!(matches!(pf, Preflight::AgentBrowserTooOld(v) if v == "unknown"));
}
#[test]
fn version_ge_handles_v_prefix_and_bounds() {
    assert!(version_ge("v0.28.0", 0, 28));
    assert!(version_ge("0.31.1", 0, 28));
    assert!(version_ge("1.0.0", 0, 28));
    assert!(!version_ge("0.27.9", 0, 28));
}
#[test]
fn session_id_is_unique_per_fetch() {
    // Per-FETCH uniqueness: even two calls with the SAME url must differ
    // (distinct cookie jars for concurrent same-url fetches).
    assert_ne!(
        session_id("https://a.example"),
        session_id("https://a.example")
    );
    assert_ne!(
        session_id("https://a.example"),
        session_id("https://b.example")
    );
    assert!(session_id("https://a.example").starts_with("rg-"));
}
#[test]
fn obscura_argv_dumps_markdown_and_threads_proxy() {
    let base = build_obscura_argv("https://example.com", None, Duration::from_secs(20));
    assert_eq!(base[0], "fetch");
    assert_eq!(base[1], "https://example.com");
    assert!(
        base.windows(2)
            .any(|w| w[0] == "--dump" && w[1] == "markdown")
    );
    assert!(base.windows(2).any(|w| w[0] == "--timeout" && w[1] == "20"));
    assert!(!base.iter().any(|a| a == "--proxy"));

    let proxied = build_obscura_argv(
        "https://example.com",
        Some("http://t:@127.0.0.1:9"),
        Duration::from_secs(20),
    );
    assert!(
        proxied
            .windows(2)
            .any(|w| w[0] == "--proxy" && w[1] == "http://t:@127.0.0.1:9")
    );
}

#[test]
fn lightpanda_argv_dumps_markdown_and_threads_proxy() {
    let base = build_lightpanda_argv("https://example.com", None, Duration::from_secs(20));
    assert_eq!(base[0], "fetch");
    assert_eq!(base[1], "https://example.com");
    assert!(
        base.windows(2)
            .any(|w| w[0] == "--dump" && w[1] == "markdown")
    );
    assert!(
        base.windows(2)
            .any(|w| w[0] == "--http-timeout" && w[1] == "20000")
    );
    assert!(!base.iter().any(|a| a == "--http-proxy"));
    assert!(!base.iter().any(|a| a == "--block-private-networks"));
    assert!(!base.iter().any(|a| a == "--proxy-bearer-token"));

    let proxied = build_lightpanda_argv(
        "https://example.com",
        Some("http://t:x@127.0.0.1:9"),
        Duration::from_secs(20),
    );
    assert!(
        proxied
            .windows(2)
            .any(|w| w[0] == "--http-proxy" && w[1] == "http://t:x@127.0.0.1:9")
    );
    assert!(!proxied.iter().any(|a| a == "--block-private-networks"));
    assert!(!proxied.iter().any(|a| a == "--proxy-bearer-token"));
}

#[test]
fn plan_render_dispatches_on_engine() {
    let ab = BrowserCfg {
        agent_browser_bin: "agent-browser".into(),
        lightpanda_path: Some("/x/lightpanda".into()),
        chrome_stealth_args: "--no-sandbox".into(),
        render_engine: RenderEngine::AgentBrowser,
        obscura_path: None,
        chromium_path: None,
    };
    let (bin, _argv, tier) = plan_render(
        "https://example.com",
        &ab,
        false,
        None,
        Duration::from_secs(20),
    );
    assert_eq!(bin, "agent-browser");
    assert_eq!(tier, 2); // lightpanda present, not chrome

    let ob = BrowserCfg {
        render_engine: RenderEngine::Obscura,
        obscura_path: Some("/opt/obscura".into()),
        ..ab
    };
    let (bin, argv, tier) = plan_render(
        "https://example.com",
        &ob,
        true, /*ignored*/
        Some("http://t:@127.0.0.1:9"),
        Duration::from_secs(20),
    );
    assert_eq!(bin, "/opt/obscura");
    assert_eq!(tier, 2); // obscura is one engine; want_chrome ignored
    assert_eq!(argv[0], "fetch");
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--proxy" && w[1] == "http://t:@127.0.0.1:9")
    );
    assert!(argv.windows(2).any(|w| w[0] == "--timeout" && w[1] == "20"));
}

#[test]
fn plan_render_dispatches_lightpanda() {
    let cfg = BrowserCfg {
        agent_browser_bin: "agent-browser".into(),
        lightpanda_path: Some("/x/lightpanda".into()),
        chrome_stealth_args: String::new(),
        render_engine: RenderEngine::Lightpanda,
        obscura_path: None,
        chromium_path: None,
    };
    let (bin, argv, tier) = plan_render(
        "https://example.com",
        &cfg,
        false,
        Some("http://t:x@127.0.0.1:9"),
        Duration::from_secs(20),
    );
    assert_eq!(bin, "/x/lightpanda");
    assert_eq!(tier, 2);
    assert_eq!(argv[0], "fetch");
}

/// #1473: escalating native lightpanda must NOT re-run lightpanda — that is
/// the engine that just failed. The retry goes to the agent-browser wrapper
/// on its chrome tier, carrying the stealth args chrome needs.
#[test]
fn lightpanda_escalation_switches_to_agent_browser_chrome() {
    let cfg = BrowserCfg {
        agent_browser_bin: "agent-browser".into(),
        lightpanda_path: Some("/x/lightpanda".into()),
        chrome_stealth_args: "--no-sandbox".into(),
        render_engine: RenderEngine::Lightpanda,
        obscura_path: None,
        chromium_path: None,
    };
    let (bin, argv, tier) = plan_render(
        "https://example.com",
        &cfg,
        true,
        Some("http://t:x@127.0.0.1:9"),
        Duration::from_secs(20),
    );
    assert_eq!(bin, "agent-browser", "must not re-spawn lightpanda");
    assert_eq!(tier, 3);
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--engine" && w[1] == "chrome"),
        "{argv:?}"
    );
    assert!(argv.iter().any(|a| a.contains("no-sandbox")), "{argv:?}");
}

#[test]
fn agent_browser_available_checks_path_and_disk() {
    let base = BrowserCfg {
        agent_browser_bin: "sh".into(),
        lightpanda_path: None,
        chrome_stealth_args: String::new(),
        render_engine: RenderEngine::Lightpanda,
        obscura_path: None,
        chromium_path: None,
    };
    // bare name resolvable on PATH
    assert!(agent_browser_available(&base));
    // absolute path that does not exist
    let missing = BrowserCfg {
        agent_browser_bin: "/nonexistent/agent-browser".into(),
        ..base
    };
    assert!(!agent_browser_available(&missing));
    // empty is never "present"
    let empty = BrowserCfg {
        agent_browser_bin: String::new(),
        ..missing
    };
    assert!(!agent_browser_available(&empty));
}

#[test]
fn agent_browser_argv_opens_then_reads_the_page_in_one_batch() {
    let cfg = BrowserCfg {
        agent_browser_bin: "agent-browser".into(),
        lightpanda_path: None,
        chrome_stealth_args: String::new(),
        render_engine: RenderEngine::AgentBrowser,
        obscura_path: None,
        chromium_path: None,
    };
    let argv = build_fetch_argv("https://example.com/?q=it's\\x", &cfg, true);
    assert!(argv.iter().any(|a| a == "--json"));
    let batch = argv.iter().position(|a| a == "batch").expect("batch");
    assert_eq!(
        argv[batch + 1..],
        [
            "--bail",
            r"open https://example.com/?q=it\'s\\x",
            "get text body",
            r"eval performance.getEntriesByType(\'navigation\')[0]?.responseStatus||0"
        ]
    );
}

#[test]
fn a_chrome_error_page_is_a_failure_but_an_unknown_status_is_not() {
    let out = |status: u32| {
        format!(
            r#"[{{"success":true,"result":{{"url":"u","title":"T"}}}},
            {{"success":true,"result":{{"text":"body"}}}},
            {{"success":true,"result":{{"result":{status},"origin":"u"}}}}]"#
        )
    };
    assert_eq!(
        parse_batch_output(&out(403), ""),
        Err("the site answered Chrome with HTTP 403".into())
    );
    assert!(parse_batch_output(&out(200), "").is_ok());
    assert!(parse_batch_output(&out(0), "").is_ok());
}

#[test]
fn batch_output_yields_title_and_text() {
    let out = r#"[{"command":["open","u"],"success":true,"result":{"url":"u","title":"T"},"error":null},
        {"command":["get","text","body"],"success":true,"result":{"text":"Hello","origin":"u"},"error":null}]"#;
    assert_eq!(
        parse_batch_output(out, ""),
        Ok((Some("T".into()), "Hello".into()))
    );
}

#[test]
fn batch_output_failures_are_errors_not_page_text() {
    let nav =
        r#"[{"command":["open","u"],"success":false,"result":null,"error":"net::ERR_FAILED"}]"#;
    assert_eq!(
        parse_batch_output(nav, ""),
        Err("agent-browser: net::ERR_FAILED".into())
    );
    // The browser never launched: one object, not an array.
    let launch = r#"{"success":false,"error":"Chrome not found"}"#;
    assert_eq!(
        parse_batch_output(launch, ""),
        Err("agent-browser: Chrome not found".into())
    );
    // Opened, but nothing read the page: the bug this replaced.
    let open_only = r#"[{"success":true,"result":{"url":"u","title":"T"}}]"#;
    assert!(parse_batch_output(open_only, "").is_err());
    assert_eq!(
        parse_batch_output("", "boom\n"),
        Err("agent-browser: boom".into())
    );
}

#[test]
fn an_old_or_unreadable_agent_browser_is_refused_with_the_upgrade_command() {
    let msg = too_old_message(Some("0.13.0")).expect("0.13.0 is too old");
    assert!(msg.contains("0.13.0") && msg.contains("npm i -g agent-browser@latest"));
    assert!(too_old_message(None).is_some());
    assert_eq!(too_old_message(Some("0.28.0")), None);
    assert_eq!(too_old_message(Some("0.45.1")), None);
}

#[tokio::test]
async fn every_page_request_is_screened_not_just_the_first() {
    let deny = ["blocked.example".to_string()];
    let screen = RequestScreen::new(&deny);
    for refused in [
        "http://127.0.0.1:8080/",
        "http://169.254.169.254/latest/meta-data/",
        "https://blocked.example/x.js",
        "file:///etc/passwd",
        "not a url",
    ] {
        assert!(!screen.allows(refused).await, "{refused}");
    }
    assert!(screen.allows("http://1.1.1.1/").await);
    assert!(screen.allows("data:text/css,a{}").await);
    // Asked again: the remembered verdict is the same one.
    assert!(!screen.allows("http://127.0.0.1:8080/other").await);
}

#[tokio::test]
async fn asking_for_chrome_without_one_says_how_to_install_it() {
    let cfg = BrowserCfg {
        agent_browser_bin: "/nonexistent/agent-browser".into(),
        lightpanda_path: Some("/x/lightpanda".into()),
        chrome_stealth_args: String::new(),
        render_engine: RenderEngine::Lightpanda,
        obscura_path: None,
        chromium_path: None,
    };
    let got = fetch_rendered("http://1.1.1.1/", &[], &cfg, true, Duration::from_secs(5)).await;
    match got {
        Err(FetchError::Http(m)) => assert!(m.contains("mur browser setup"), "{m}"),
        other => panic!("{other:?}"),
    }
}

/// Stand-in browsers, so the spawn path runs without a real one.
#[cfg(unix)]
mod spawned {
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(20);

    /// `sh -c <script> <argv…>`: the script sees the engine argv as `$0 $1…`.
    fn sh(script: &str, argv: Vec<String>) -> Vec<String> {
        [vec!["-c".to_string(), script.to_string()], argv].concat()
    }

    fn lightpanda_argv() -> Vec<String> {
        build_lightpanda_argv("https://example.com/", None, TIMEOUT)
    }

    #[tokio::test]
    async fn a_lightpanda_error_page_is_a_failure() {
        let argv = sh("echo '# Error 403 Forbidden'; exit 22", lightpanda_argv());
        match run_native("sh", &argv, TIMEOUT).await {
            Err(FetchError::Http(m)) => assert!(m.contains("HTTP error status"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_lightpanda_without_the_flag_is_run_again_without_it() {
        let script = r#"case "$*" in *--fail-on-http-error*)
            echo 'msg="unknown argument"' >&2; exit 1;; esac; echo page"#;
        let text = run_native("sh", &sh(script, lightpanda_argv()), TIMEOUT)
            .await
            .unwrap();
        assert_eq!(text, "page\n");
    }

    #[tokio::test]
    async fn any_other_lightpanda_failure_is_not_retried() {
        let argv = sh("echo CouldntResolveHost >&2; exit 1", lightpanda_argv());
        match run_native("sh", &argv, TIMEOUT).await {
            Err(FetchError::Http(m)) => assert_eq!(m.trim(), "CouldntResolveHost"),
            other => panic!("{other:?}"),
        }
    }
}
