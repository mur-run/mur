//! `mur doctor`: MCP pin drift and foreign-install checks across every agent.

/// Report agents whose pinned MCP binaries no longer match what's on disk.
///
/// B0 rule 6 refuses to start such an agent, so this is the difference between
/// finding out here and finding out when the agent won't come up. The signal
/// existed in `mur agent mcp inspect` all along and nothing was watching it —
/// one agent sat in drift for three days while `mur agent status` said healthy.
pub(crate) fn report_mcp_pins(mur_dir: &std::path::Path) {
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
