use anyhow::Result;

/// `mur stats` — a roll-up of the skill store.
///
/// Reported Patterns until workflow-engine v2 removed that pipeline, after
/// which it printed a wall of zeroes on a machine with 74 skills installed.
/// Skills are the knowledge object now, so they are what it counts.
pub(crate) fn cmd_stats() -> Result<()> {
    use mur_common::skill::{LifecycleState, SkillStats, local};

    let home = crate::cmd::agent::resolve_mur_home()?;
    let names = local::list_installed(&home)?;
    let total = names.len();

    // ponytail: 6 counters beat deriving Ord on a shared enum for one report.
    let mut counts = [0usize; 6];
    let slot = |st: LifecycleState| match st {
        LifecycleState::Draft => 0,
        LifecycleState::Emerging => 1,
        LifecycleState::Stable => 2,
        LifecycleState::Canonical => 3,
        LifecycleState::Deprecated => 4,
        _ => 5, // Archived and the terminal post-sweep state
    };
    let mut runs = 0u64;
    let mut successes = 0u64;
    let mut used = 0usize;
    let mut top: Option<(String, u64)> = None;

    for name in &names {
        // No stats file = installed but never run, which is exactly Draft.
        let st = SkillStats::load(&SkillStats::path(&home, name))
            .ok()
            .flatten();
        let Some(st) = st else {
            counts[slot(LifecycleState::Draft)] += 1;
            continue;
        };
        counts[slot(st.lifecycle_state)] += 1;
        runs += st.usage_count;
        successes += st.success_count;
        if st.usage_count > 0 {
            used += 1;
            if top.as_ref().is_none_or(|(_, n)| st.usage_count > *n) {
                top = Some((name.clone(), st.usage_count));
            }
        }
    }

    let pct = |n: usize| {
        if total > 0 {
            n as f64 / total as f64 * 100.0
        } else {
            0.0
        }
    };

    println!("📊 MUR Skill Statistics");
    println!("───────────────────────");
    println!("Total skills:       {total}");
    println!();
    println!("By lifecycle:");
    // Padding is baked into the labels: `{:<w}` counts chars, and every one of
    // these emoji is one char that renders two columns wide.
    for (i, label) in [
        "📝 Draft          ",
        "🌱 Emerging       ",
        "✅ Stable         ",
        "⭐ Canonical      ",
        "⚠️ Deprecated     ",
        "📦 Archived       ",
    ]
    .iter()
    .enumerate()
    {
        println!("  {label}{}", counts[i]);
    }
    println!();
    println!("Usage:");
    println!("  Total runs:       {runs}");
    println!(
        "  Success rate:     {:.0}%",
        if runs > 0 {
            successes as f64 / runs as f64 * 100.0
        } else {
            0.0
        }
    );
    println!("  Ever used:        {used} / {total} ({:.0}%)", pct(used));
    match top {
        Some((name, n)) => println!("  Most used:        {name} ({n} runs)"),
        None => println!("  Most used:        —"),
    }

    Ok(())
}

/// Is the running binary ad-hoc signed?
///
/// `None` when the question does not apply (not macOS) or cannot be answered
/// (no `codesign`, unreadable exe) — the caller stays quiet rather than
/// guessing, because a false "your grants will die" is worse than silence.
///
/// The marker is `codesign -dv`'s `Signature=adhoc` / `flags=0x2(adhoc)`, both
/// on stderr. A Developer ID binary prints `flags=0x0(none)` and a real
/// `Signature size=…`. Verified against both shapes on a real machine rather
/// than read off the man page.
#[cfg(target_os = "macos")]
fn running_binary_is_adhoc() -> Option<bool> {
    let exe = std::env::current_exe().ok()?;
    let out = std::process::Command::new("codesign")
        .args(["-dv", "--"])
        .arg(&exe)
        .output()
        .ok()?;
    // codesign writes the description to stderr, and exits non-zero for an
    // UNSIGNED binary — which is ad-hoc's problem too (no stable identity), so
    // treat "not signed at all" the same way rather than skipping it.
    let text = String::from_utf8_lossy(&out.stderr);
    if text.contains("code object is not signed") {
        return Some(true);
    }
    if !out.status.success() {
        return None;
    }
    Some(text.contains("Signature=adhoc") || text.contains("(adhoc)"))
}

#[cfg(not(target_os = "macos"))]
fn running_binary_is_adhoc() -> Option<bool> {
    // Keychain ACLs binding to a signing identity is an Apple mechanism; there
    // is nothing to warn about elsewhere.
    None
}

/// How many secrets on this machine live in the Keychain.
///
/// TWO stores, not one — counting only the first is how the first cut of this
/// probe reported "nothing to warn about" on a machine that was, at that
/// moment, failing with
/// `keychain backend error reading mur-agent/mur/ANTHROPIC_API_KEY`:
///
/// 1. `models.yaml` — `SecretRef::Keychain` per model entry.
/// 2. Per-agent credentials under the `mur-agent` Keychain service, keyed
///    `<agent>/ANTHROPIC_API_KEY` (`cmd/agent/secret.rs`,
///    `llm/anthropic.rs::from_agent_credentials`). These appear in NO config
///    file — the account name is derived from the agent's name at resolve
///    time, so the only way to count them is to ask the Keychain per agent.
fn keychain_secret_count() -> usize {
    let Ok(mur) = super::agent::resolve_mur_home() else {
        return 0;
    };
    let mut n = 0usize;

    if let Ok(reg) = mur_common::model::ModelRegistry::load_from(&mur.join("models.yaml")) {
        n += reg
            .models
            .values()
            .filter(|m| {
                matches!(
                    m.secret,
                    Some(mur_common::secret::SecretRef::Keychain { .. })
                )
            })
            .count();
    }

    n += agent_keychain_credential_count(&mur);
    n
}

/// Per-agent Keychain credentials, counted by asking the Keychain whether the
/// item exists (attribute-only; the value is never read).
///
/// A lookup that fails for ANY reason counts as absent: the caller only needs
/// to know whether there is something to lose. Under-counting makes the warning quieter, never louder — the safe
/// direction for a check whose false positives would get it ignored.
fn agent_keychain_credential_count(mur_home: &std::path::Path) -> usize {
    const KEYS: [&str; 1] = ["ANTHROPIC_API_KEY"];
    let Ok(entries) = std::fs::read_dir(mur_home.join("agents")) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().to_str().map(String::from))
        .map(|agent| {
            KEYS.iter()
                .filter(|k| {
                    // Presence only — reading the value would trip the very
                    // ACL prompt this check warns about, stall, and then miscount.
                    mur_common::secret::keychain_item_exists(
                        crate::cmd::agent::secret::SECRET_SERVICE,
                        &format!("{agent}/{k}"),
                    )
                    .unwrap_or(false)
                })
                .count()
        })
        .sum()
}

/// Warn when BOTH halves of the #866 failure are present: an ad-hoc binary and
/// at least one `keychain:` secret.
///
/// Either alone is fine. Keychain Always-Allow binds to the code-signing
/// identity, and an ad-hoc signature has no certificate — so the identity
/// degenerates to the binary's CDHash and every upgrade looks like a different
/// app. A foreground run can re-prompt; a Hub- or launchd-spawned agent cannot,
/// so the ref resolves to `None` and the caller falls through silently. That
/// silence is what this replaces.
fn check_keychain_survives_upgrade() {
    let keychain_refs = keychain_secret_count();
    match keychain_verdict(keychain_refs, running_binary_is_adhoc()) {
        KeychainVerdict::Silent => {}
        KeychainVerdict::DiesOnUpgrade => {
            println!("⚠️  Keychain secrets ({keychain_refs}) will NOT survive the next upgrade");
            println!(
                "     this binary is ad-hoc signed, so Keychain grants bind to its hash, not an identity."
            );
            println!("     Background agents cannot re-prompt, so they lose the secret silently.");
            println!(
                "     After each upgrade: run one agent in the FOREGROUND once and click Allow,"
            );
            println!("     or use `secret: file:`/`env:` refs for service-launched agents.");
        }
        KeychainVerdict::Survives => {
            println!("✅ Keychain secrets ({keychain_refs}): grants survive upgrades");
        }
    }
}

/// What `mur doctor` should say about Keychain durability.
#[derive(Debug, PartialEq, Eq)]
enum KeychainVerdict {
    /// Say nothing: no keychain refs to lose, or signing state unknown.
    Silent,
    /// Signed with a real identity — grants outlive the binary.
    Survives,
    /// Ad-hoc (or unsigned) AND keychain refs present: the #866 failure.
    DiesOnUpgrade,
}

/// Pure decision, so all four combinations are testable without a Keychain, a
/// signing cert, or this machine's particular configuration — which happens to
/// have zero keychain refs and so exercises exactly one of them.
fn keychain_verdict(keychain_refs: usize, adhoc: Option<bool>) -> KeychainVerdict {
    if keychain_refs == 0 {
        // Nothing is bound to a signing identity. The common local-model path.
        return KeychainVerdict::Silent;
    }
    match adhoc {
        Some(true) => KeychainVerdict::DiesOnUpgrade,
        Some(false) => KeychainVerdict::Survives,
        // Cannot tell (no codesign, not macOS, unreadable exe). Silence beats a
        // guess: a false "your grants will die" is worse than saying nothing.
        None => KeychainVerdict::Silent,
    }
}

pub(crate) fn cmd_doctor(fix: bool) -> Result<()> {
    use mur_common::llm::is_reasoning_model;

    println!("🩺 MUR Doctor\n");

    // Check MUR directory
    // Honors `$MUR_HOME` like every other surface (#1692); the old
    // `$HOME/.mur` hardcode made doctor report a missing directory.
    let mur_dir = super::agent::resolve_mur_home().unwrap_or_default();
    if mur_dir.exists() {
        println!("✅ MUR directory: {}", mur_dir.display());
    } else {
        println!("❌ MUR directory not found. Run `mur init` first.");
    }

    // Check skills. Counted through the same helper `mur skill list` uses, so
    // the two surfaces cannot disagree about what a skill is.
    let skill_count = mur_common::skill::local::list_installed(&mur_dir)
        .map(|n| n.len())
        .unwrap_or(0);
    if skill_count > 0 {
        println!("✅ Skills (installed): {skill_count}");
        if skill_count < 5 {
            println!("  ⚠ Few skills installed. Run `mur skill install <name>` to add more.");
        }
    } else {
        println!(
            "  ⚠ No skills found in {}",
            mur_dir.join("skills").display()
        );
    }

    // Check LLM config
    let config = crate::store::config::load_config()?;
    let model = &config.llm.model;
    if is_reasoning_model(model) {
        println!("✅ LLM model: {model} (recommended for session analysis)");
    } else {
        println!(
            "⚠️  LLM model: {model} (not ideal for session analysis — consider claude-opus-5, chatgpt-5.4, gemini-pro-3.5)"
        );
    }

    // #866: Keychain grants die on upgrade for ad-hoc-signed binaries.
    check_keychain_survives_upgrade();

    // #1587: the cause of the above — no stable identity for `mur update` to
    // re-sign with. Deliberately separate from the `apple-signing` check in
    // `cmd::doctor`, which is about release signing / notarization.
    let codesign = crate::cmd::doctor_codesign::report(config.update.codesign_identity.as_deref());

    // Check embedding provider (semantic search silently degrades without it)
    let emb = &config.embedding;
    match embedding_probe_addr(emb) {
        Some(addr) => {
            let reachable = addr
                .parse()
                .ok()
                .and_then(|a| {
                    std::net::TcpStream::connect_timeout(&a, std::time::Duration::from_secs(2)).ok()
                })
                .is_some();
            if reachable {
                println!(
                    "✅ Embedding: {} ({}) reachable at {addr}",
                    emb.provider, emb.model
                );
            } else {
                println!(
                    "❌ Embedding: {} ({}) NOT reachable at {addr} — semantic search is degraded.",
                    emb.provider, emb.model
                );
                if emb.provider == "ollama" {
                    println!(
                        "  ⚠ Install/start Ollama and run `ollama pull {}`.",
                        emb.model
                    );
                } else {
                    println!(
                        "  ⚠ Start the {} server, then run `mur internals reindex`.",
                        emb.provider
                    );
                }
            }
        }
        None => println!(
            "✅ Embedding: {} ({}) — remote provider, not probed",
            emb.provider, emb.model
        ),
    }

    report_mcp_pins(&mur_dir);
    report_auto_index_hook();

    // #1906: stored hosts the validator refuses (pre-#1905 garbage).
    let net_findings = crate::cmd::doctor_network::scan(&mur_dir);
    for line in crate::cmd::doctor_network::report(&net_findings) {
        println!("{line}");
    }

    if fix {
        run_fixes(&codesign)?;
        crate::cmd::doctor_network::run_fix(&mur_dir, net_findings, &mut confirm)?;
    } else {
        if codesign.needs_attention() {
            println!("\n💡 `mur doctor --fix` can repair the codesign identity above.");
        }
        if !net_findings.is_empty() {
            println!("\n💡 `mur doctor --fix` can remove the invalid host entries above.");
        }
    }

    Ok(())
}

/// #1672: whether the current project's auto-index hook will fire. Only for an
/// indexed project; a repo nobody indexed has no hook to expect.
fn report_auto_index_hook() {
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    // Same key `mur project index` uses, so the index lookup matches.
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    let name = crate::codebase::scanner::project_name_from_path(&cwd);
    if !crate::codebase::CodebaseIndex::new(&name, &cwd)
        .lance_path()
        .exists()
    {
        return;
    }
    match crate::cmd::project::hook_report::check(&cwd) {
        Some(Ok(ok)) => println!("✅ Auto-index hook ({name}): {ok}"),
        Some(Err(problem)) => println!("⚠️  Auto-index hook ({name}) {problem}"),
        None => {}
    }
}

/// The `--fix` pass: offer each actionable fix, one confirmation per item.
///
/// Doctor had no fix mechanism before #1587; this is deliberately the smallest
/// thing that works — a list of verdicts that know how to describe and apply
/// themselves. Add the next fixable check here rather than growing a framework
/// before there is a second caller to shape it.
fn run_fixes(codesign: &crate::cmd::doctor_codesign::CodesignVerdict) -> Result<()> {
    use crate::cmd::doctor_codesign as cs;

    let Some(desc) = cs::fix_description(codesign) else {
        println!("\n✅ Codesign identity: nothing to fix.");
        return Ok(());
    };

    println!("\n🔧 Fix available: {desc}");
    if !confirm("   Apply this fix?")? {
        println!("   Skipped.");
        return Ok(());
    }
    // A failed fix is reported, not fatal: other fixes (once there are more)
    // must still get their turn, and doctor's exit code stays about the scan.
    if let Err(e) = cs::apply_fix(codesign) {
        println!("   ❌ Fix failed: {e:#}");
    }
    Ok(())
}

/// Ask a yes/no question on stdin, defaulting to no. A non-tty (piped) stdin
/// reads EOF and declines, so `mur doctor --fix </dev/null` changes nothing
/// rather than silently mutating config in a script.
fn confirm(prompt: &str) -> Result<bool> {
    use std::io::Write as _;
    print!("{prompt} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer)? == 0 {
        return Ok(false);
    }
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Report agents whose pinned MCP binaries no longer match what's on disk.
///
/// B0 rule 6 refuses to start such an agent, so this is the difference between
/// finding out here and finding out when the agent won't come up. The signal
/// existed in `mur agent mcp inspect` all along and nothing was watching it —
/// one agent sat in drift for three days while `mur agent status` said healthy.
fn report_mcp_pins(mur_dir: &std::path::Path) {
    use crate::cmd::agent_mcp_pin::{InspectStatus, binary_status};

    let agents_dir = mur_dir.join("agents");
    let Ok(entries) = std::fs::read_dir(&agents_dir) else {
        return; // no agents yet — nothing to say
    };
    let mut dirs: Vec<_> = entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    dirs.sort(); // deterministic output

    // Same first-party test the runtime re-pins with on every start: drift on
    // one of MUR's own shipped binaries is a routine upgrade, not a refusal.
    let install_dir = mur_common::mcp_first_party::current_install_dir();
    let bundled = mur_common::exec::bundled_mcp_server_path();

    let mut checked = 0usize;
    let mut problems: Vec<String> = Vec::new();

    for dir in dirs {
        let agent = dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let Ok(yaml) = std::fs::read_to_string(dir.join("profile.yaml")) else {
            continue;
        };
        let Ok(profile) = serde_yaml_ng::from_str::<mur_common::agent::AgentProfile>(&yaml) else {
            continue;
        };
        for entry in &profile.mcp_servers {
            checked += 1;
            // #2673: checked before the pin — a Clean pin today still breaks
            // the day the other install updates.
            if let Some((dir, foreign)) = install_dir.as_deref().and_then(|dir| {
                mur_common::mcp_first_party::foreign_mur_install(
                    &entry.command,
                    Some(&bundled),
                    dir,
                )
                .map(|foreign| (dir, foreign))
            }) {
                problems.push(foreign_install_problem(&agent, &entry.name, &foreign, dir));
                // No `continue`: the pin check below still reports a binary
                // that is already broken, not just one that will break.
            }
            match binary_status(entry) {
                InspectStatus::Clean => {}
                InspectStatus::BinaryDrift
                    if install_dir.as_deref().is_some_and(|dir| {
                        mur_common::mcp_first_party::first_party_target(
                            &entry.command,
                            Some(&bundled),
                            dir,
                        )
                        .is_some()
                    }) =>
                {
                    problems.push(format!(
                        "  ⚠ {agent}/{name}: MUR's own server was upgraded; the agent re-pins it \
                         on its next start.\n     `mur agent restart {agent}` to apply now.",
                        name = entry.name,
                    ))
                }
                InspectStatus::BinaryDrift => problems.push(format!(
                    "  ❌ {agent}/{name}: binary changed since install — this agent will REFUSE \
                     to start.\n     `mur agent mcp inspect {agent} --server {name}` to review, \
                     `mur agent mcp pin {agent} {name}` to re-approve.",
                    name = entry.name,
                )),
                InspectStatus::NotAnMcpServer => problems.push(format!(
                    "  ❌ {agent}/{name}: launches the Hub app, which is not an MCP server — \
                     it will fail to start.\n     `mur agent mcp remove {agent} {name}`, then \
                     run `/browser live` to set up the browser entry.",
                    name = entry.name,
                )),
                InspectStatus::BinaryMissing => problems.push(format!(
                    "  ⚠ {agent}/{name}: binary not found ({command}).",
                    name = entry.name,
                    command = entry.command,
                )),
                InspectStatus::MissingPin => problems.push(format!(
                    "  ⚠ {agent}/{name}: unpinned (installed before pinning) — \
                     `mur agent mcp pin {agent} {name}` to start enforcing.",
                    name = entry.name,
                )),
                InspectStatus::InterpreterUnprotected => {
                    let launcher = entry
                        .command
                        .split_whitespace()
                        .next()
                        .unwrap_or(&entry.command);
                    match mur_common::mcp_package::parse_spec(&entry.command, &entry.args) {
                        // A floating spec is the sharp edge: the code that runs
                        // can change between two starts with no user action.
                        Some(spec) if spec.floats() => problems.push(format!(
                            "  ⚠ {agent}/{name}: `{launcher} {pkg}` has no pinned version — \
                             resolved fresh on every start.\n     \
                             `mur agent mcp pin {agent} {name}` records the version it resolves to now.",
                            name = entry.name,
                            pkg = spec.name,
                        )),
                        Some(spec) => problems.push(format!(
                            "  ⚠ {agent}/{name}: launched via `{launcher}` at {pkg} — version \
                             recorded, but the package contents are not verified.\n     \
                             `mur agent mcp vendor {agent} {name}` installs it where MUR can \
                             verify it.",
                            name = entry.name,
                            pkg = spec.to_arg(),
                        )),
                        None => problems.push(format!(
                            "  ⚠ {agent}/{name}: launched via `{launcher}` — the pin covers the \
                             interpreter, not the server code, so it is not enforced.",
                            name = entry.name,
                        )),
                    }
                }
                // Description-hash states need a live probe; `inspect --probe` owns those.
                _ => {}
            }
        }
    }

    if checked == 0 {
        return; // no MCP servers wired anywhere — silence beats a green tick
    }
    if problems.is_empty() {
        println!("✅ MCP pins: {checked} checked, all match");
    } else {
        println!(
            "MCP pins: {checked} checked, {} need attention",
            problems.len()
        );
        for p in &problems {
            println!("{p}");
        }
    }
}

/// `mur doctor` line for an entry pinned to another MUR install's binary
/// (#2673): the runtime that starts this agent does not re-pin it, so the
/// agent refuses to start once that install updates.
fn foreign_install_problem(
    agent: &str,
    name: &str,
    foreign: &std::path::Path,
    install_dir: &std::path::Path,
) -> String {
    let bare = foreign
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // Relative to the `mur` running this check, not to whichever runtime
    // starts the agent (#2678): say which install that is, so a user on the
    // other one can tell a real problem from a view-from-here artifact.
    format!(
        "  ⚠ {agent}/{name}: runs {path}, from a different MUR install than the `mur` \
         running this check ({here}) — a runtime from this install will refuse to start \
         the agent after that install updates.\n     \
         Set the entry's command to bare `{bare}` in profile.yaml, then \
         `mur agent mcp pin {agent} {name}`.",
        path = foreign.display(),
        here = install_dir.display(),
    )
}

/// host:port to TCP-probe for a LOCAL embedding provider; None for remote
/// providers (cloud APIs are auth-gated and shouldn't be probed blindly).
fn embedding_probe_addr(emb: &mur_common::config::EmbeddingConfig) -> Option<String> {
    let url = match emb.provider.as_str() {
        "ollama" => emb
            .ollama_endpoint
            .clone()
            .unwrap_or_else(|| mur_common::config::DEFAULT_OLLAMA_ENDPOINT.to_string()),
        _ => emb.openai_url.clone()?,
    };
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let hostport = rest.split('/').next()?;
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (hostport, if url.starts_with("https") { 443 } else { 80 }),
    };
    if host == "localhost" || host == "127.0.0.1" {
        Some(format!("127.0.0.1:{port}"))
    } else {
        None
    }
}

pub(crate) async fn cmd_login() -> Result<()> {
    if let Some(_tokens) = crate::auth::load_tokens() {
        println!("Already logged in. Run `mur auth logout` first to re-authenticate.");
        return Ok(());
    }

    println!("Logging in to mur community...");
    let client = reqwest::Client::new();
    let tokens = crate::auth::device_code_flow(&client).await?;
    crate::auth::save_tokens(&tokens)?;

    // Ping server to register device
    let base = crate::auth::server_url();
    let me_url = format!("{}/api/v1/core/auth/me", base);
    let req = crate::auth::auth_request(&client, reqwest::Method::GET, &me_url).await?;
    let _ = req.send().await;

    println!();
    println!("  ✅ Logged in successfully! Token stored in ~/.mur/auth.json");
    Ok(())
}

pub(crate) fn cmd_logout() -> Result<()> {
    crate::auth::clear_tokens()?;
    println!("Logged out. Auth tokens removed.");
    Ok(())
}

#[cfg(test)]
mod doctor_tests {
    use super::embedding_probe_addr;
    use mur_common::config::EmbeddingConfig;

    #[test]
    fn probe_addr_local_remote_and_default_port() {
        let mut e = EmbeddingConfig::default(); // ollama @ localhost:11434
        assert_eq!(embedding_probe_addr(&e).as_deref(), Some("127.0.0.1:11434"));

        e.provider = "omlx".into();
        e.openai_url = Some("http://127.0.0.1:8000/v1".into());
        assert_eq!(embedding_probe_addr(&e).as_deref(), Some("127.0.0.1:8000"));

        // Remote providers are never probed.
        e.openai_url = Some("https://api.openai.com/v1".into());
        assert_eq!(embedding_probe_addr(&e), None);

        // openai-style provider without a URL → nothing to probe.
        e.openai_url = None;
        assert_eq!(embedding_probe_addr(&e), None);
    }

    #[test]
    fn probe_addr_ollama_with_no_endpoint_uses_default() {
        // An EmbeddingConfig with provider=ollama and ollama_endpoint=None
        // must resolve to the DEFAULT_OLLAMA_ENDPOINT, not an empty string.
        // This ensures `mur doctor` correctly identifies local Ollama and probes it.
        let e = EmbeddingConfig {
            ollama_endpoint: None,
            ..Default::default()
        };
        assert_eq!(
            embedding_probe_addr(&e).as_deref(),
            Some("127.0.0.1:11434"),
            "ollama with no endpoint should resolve to default localhost:11434"
        );
    }
}

#[cfg(test)]
mod keychain_verdict_tests {
    use super::*;

    /// #866: the warning fires only when BOTH halves are present. Either alone
    /// is a working setup, and a false "your grants will die" is worse than
    /// silence — it teaches people to ignore the check.
    #[test]
    fn only_adhoc_plus_keychain_refs_warns() {
        assert_eq!(
            keychain_verdict(3, Some(true)),
            KeychainVerdict::DiesOnUpgrade
        );
        // Signed with a real identity: grants outlive the binary.
        assert_eq!(keychain_verdict(3, Some(false)), KeychainVerdict::Survives);
        // No keychain refs: nothing is bound to a signing identity. This is the
        // only combination THIS machine exercises (6 file: refs, 0 keychain),
        // which is why the decision is tested rather than eyeballed.
        assert_eq!(keychain_verdict(0, Some(true)), KeychainVerdict::Silent);
        assert_eq!(keychain_verdict(0, Some(false)), KeychainVerdict::Silent);
    }

    /// Unknown signing state must stay quiet even with keychain refs present —
    /// not macOS, no `codesign`, or an unreadable exe.
    #[test]
    fn unknown_signing_state_says_nothing() {
        assert_eq!(keychain_verdict(3, None), KeychainVerdict::Silent);
        assert_eq!(keychain_verdict(0, None), KeychainVerdict::Silent);
    }
}
