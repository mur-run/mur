use super::*;

/// Phase 1 "plan": one parallel delegate-step per member (or per track if parallel config present),
/// each handed the goal (with approach injection for tracks).
/// (Phase 2 replaces this with a router-produced DAG.)
pub fn build_fleet_procedure(
    goal: &str,
    members: &[String],
    parallel: Option<&ParallelConfig>,
) -> Result<Procedure> {
    // Partition mode: read the target file and build per-region steps.
    if let Some(cfg) = parallel
        && cfg.mode == ParallelMode::Partition
        && let Some(part) = &cfg.partition
    {
        let source = std::fs::read(&part.target_file)
            .with_context(|| format!("read partition target {}", part.target_file))?;
        return build_partition_procedure(goal, &part.target_file, &source, members, &cfg.tracks);
    }

    let steps = if let Some(cfg) = parallel {
        if members.is_empty() {
            bail!("parallel fleet requires at least one member");
        }
        // Parallel tracks: one step per track with approach injection into goal
        cfg.tracks
            .iter()
            .enumerate()
            .map(|(i, track_cfg)| {
                let injected_goal = format!("{goal}\n\nApproach: {}", track_cfg.approach);
                let member = members
                    .get(i % members.len())
                    .cloned()
                    .expect("members guard ensures non-empty");
                ProcedureStep {
                    description: format!("{}: {injected_goal}", track_cfg.name),
                    intent: Some(injected_goal),
                    delegate_to: Some(member),
                    id: Some(track_cfg.name.clone()),
                    ..Default::default()
                }
            })
            .collect()
    } else {
        // Regular fleet: one step per member with same goal
        members
            .iter()
            .map(|m| ProcedureStep {
                description: format!("{m}: {goal}"),
                intent: Some(goal.to_string()),
                delegate_to: Some(m.clone()),
                id: Some(m.clone()),
                ..Default::default()
            })
            .collect()
    };
    Ok(Procedure {
        variables: vec![],
        steps,
    })
}

/// Build a partition-mode procedure: one step per track, each constrained to its region.
pub fn build_partition_procedure(
    goal: &str,
    target_file: &str,
    source: &[u8],
    members: &[String],
    tracks: &[mur_common::parallel::TrackConfig],
) -> Result<Procedure> {
    if members.is_empty() {
        bail!("partition fleet requires at least one member");
    }
    let units = extract_units(source, SupportedLanguage::Rust)?;
    if units.is_empty() {
        bail!("no semantic units found in {target_file}");
    }
    let track_names: Vec<String> = tracks.iter().map(|t| t.name.clone()).collect();
    let plan = plan_partition(&units, &track_names)?;
    validate_coverage(&plan, &units)?;

    let steps = plan
        .assignments
        .iter()
        .enumerate()
        .map(|(i, assignment)| {
            let constraint = region_prompt(target_file, &units, assignment);
            let injected = format!("{goal}\n\n{constraint}");
            let member = members
                .get(i % members.len())
                .cloned()
                .expect("members guard ensures non-empty");
            ProcedureStep {
                description: format!("{}: {target_file} region", assignment.track_name),
                intent: Some(injected),
                delegate_to: Some(member),
                id: Some(assignment.track_name.clone()),
                ..Default::default()
            }
        })
        .collect();
    Ok(Procedure {
        variables: vec![],
        steps,
    })
}

/// Prompt-route each track's delegate step to work + commit INSIDE its own
/// worktree, via the bash tool's existing per-call `cwd` parameter (Tier 1:
/// no runtime change, best-effort isolation). Steps match tracks by `id`.
pub(super) fn inject_worktree_routing(procedure: &mut Procedure, tracks: &TrackSet) {
    for step in &mut procedure.steps {
        let Some(id) = step.id.clone() else { continue };
        let Some(track) = tracks.tracks.iter().find(|t| t.config.name == id) else {
            continue;
        };
        let wt = track.worktree_path.display();
        let routing = format!(
            "\n\nIMPORTANT — you are in an ISOLATED worktree; stay inside it:\n\
             - Working directory is `{wt}`. Pass cwd=`{wt}` on EVERY bash/shell call.\n\
             - Edit only files under `{wt}` (absolute paths). Never touch files outside it.\n\
             - When finished, commit so your result can be merged:\n\
             \x20   cd {wt} && git add -A && git commit -m \"{id}: done\""
        );
        match &mut step.intent {
            Some(intent) => intent.push_str(&routing),
            None => step.intent = Some(routing),
        }
    }
}
