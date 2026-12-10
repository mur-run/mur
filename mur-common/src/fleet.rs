//! Fleet — a named squad of agents working a shared goal over one channel.

use serde::{Deserialize, Serialize};

use crate::deps::ProgramDep;
use crate::parallel::ParallelConfig;

pub const CONCIERGE_AGENT: &str = "mur";

/// Env var carrying the run id a caller (e.g. the `fleet_run` MCP tool) mints
/// for a fleet-loop invocation. When set, the loop uses this value as
/// `RunProgress.run_id` instead of minting its own, so a poller handed this
/// id back from `fleet_run` can find the same progress file the loop writes.
pub const RUN_ID_ENV: &str = "MUR_RUN_ID";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fleet {
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub goal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub router: Option<String>,
    /// Team identifier for this fleet; set when the fleet is affiliated with a
    /// MUR Server team. The fleet runner sets MUR_ACTIVE_TEAM from this value
    /// before each member turn so team-scoped skills inject correctly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    #[serde(default)]
    pub members: Vec<String>,
    pub channel_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    #[serde(default, rename = "loop", skip_serializing_if = "Option::is_none")]
    pub loop_cfg: Option<FleetLoop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel: Option<ParallelConfig>,
    /// How this fleet handles risk-tiered approvals. Absent → auto: defer when
    /// nothing can answer (no TTY), wait when a terminal is attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hitl: Option<FleetHitl>,
    /// External programs this artifact needs at runtime (portable-deps spec).
    /// Absent → empty; resolved by `mur agent/fleet doctor` + `install-deps`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires_programs: Vec<ProgramDep>,
    /// Execution limits for runs of this fleet (spec 2026-09-12 §3.1). Absent
    /// → inherit from `config.yaml`; see `limits_or_legacy` for the read of
    /// pre-`limits:` files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<crate::limits::Limits>,
    /// Tools every member needs for this fleet's work, e.g.
    /// `[write_file, edit_file, bash]` for a coding fleet. Checked by each
    /// delegate BEFORE its first model call (spec 2026-09-12 §3.8): a member
    /// whose policy lacks one fails at dispatch with the grant command, not
    /// after burning its budget. Empty = no preflight.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// A fixed step graph for every run of this fleet. Empty → the router
    /// plans each run (and falls back to broadcast). Non-empty → the router
    /// is never asked, and an invalid graph fails the run loudly instead of
    /// falling back: a hand-written plan that silently degrades to a
    /// broadcast is the failure this field exists to prevent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub procedure: Vec<FleetStep>,
}

/// Upper bound on a static `procedure:` — same ceiling the router plan has.
pub const FLEET_PROCEDURE_MAX_STEPS: usize = 32;

/// One step of a static fleet `procedure:`. Same shape a router plan uses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetStep {
    /// Unique within the procedure. Also the only label downstream steps see
    /// on this step's output, so keep it neutral when anonymity matters.
    pub id: String,
    /// Must be one of the fleet's `members`.
    pub member: String,
    /// Appended to the run goal for this step. Empty → the goal alone.
    #[serde(default)]
    pub task: String,
    /// Upstream step ids. Their outputs are threaded in, in THIS order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

impl Fleet {
    /// Structural checks on `procedure:` (members, ids, deps, size, and the
    /// `parallel:` exclusion). Cycle detection lives with the executor's DAG
    /// validator in `mur-core`, which the run path applies on top of this.
    pub fn validate_procedure(&self) -> Result<(), String> {
        if self.procedure.is_empty() {
            return Ok(());
        }
        if self.parallel.is_some() {
            return Err(
                "fleet sets both `procedure:` and `parallel:` — pick one. `parallel:` would win \
                 and the procedure would be silently ignored."
                    .into(),
            );
        }
        if self.procedure.len() > FLEET_PROCEDURE_MAX_STEPS {
            return Err(format!(
                "procedure has {} steps; the limit is {FLEET_PROCEDURE_MAX_STEPS}",
                self.procedure.len()
            ));
        }
        let mut ids = std::collections::HashSet::new();
        for s in &self.procedure {
            if s.id.trim().is_empty() {
                return Err(format!("procedure step for `{}` has an empty id", s.member));
            }
            if !ids.insert(s.id.as_str()) {
                return Err(format!("procedure step id `{}` appears twice", s.id));
            }
            if !self.members.iter().any(|m| m == &s.member) {
                return Err(format!(
                    "procedure step `{}` names `{}`, which is not a fleet member ({})",
                    s.id,
                    s.member,
                    self.members.join(", ")
                ));
            }
        }
        for s in &self.procedure {
            if let Some(d) = s.depends_on.iter().find(|d| !ids.contains(d.as_str())) {
                return Err(format!(
                    "procedure step `{}` depends on `{d}`, which is not a step id",
                    s.id
                ));
            }
        }
        Ok(())
    }
}

/// Per-fleet approval policy. A floor, never a grant: every field here can only
/// make an outcome stricter or change WHO waits — none of them approves
/// anything, and there is deliberately no "auto-approve" knob (that is what
/// `--yes` is, and it stays unreachable from unattended fleet paths).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetHitl {
    /// What an unanswered Ask-tier gate does. Absent → auto: defer when no TTY
    /// is attached, wait when one is. Set it explicitly when the TTY is a bad
    /// proxy for "somebody is watching" — a monitored ops fleet wants `wait`
    /// even headless; a fleet that must never reach for a human wants `deny`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<crate::hitl::Unanswered>,
    /// Risk tiers this fleet's owner has taken standing responsibility for:
    /// the gate approves them without asking, and records the auto-approval on
    /// the channel so the run is still auditable.
    ///
    /// An explicit LIST, not a ceiling — `RiskTier`'s ordering would make
    /// `up_to: spend` quietly cover `network-egress` too, and a grant nobody
    /// meant to write is the whole failure mode this feature has to avoid.
    /// [`crate::hitl::tier_may_be_granted`] bounds what may appear here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_approve_tiers: Vec<crate::hitl::RiskTier>,
}

impl FleetHitl {
    /// Reject a policy that grants more than config is allowed to grant.
    ///
    /// Loud at load time rather than silently ignored at the gate: a user who
    /// wrote `destructive` here believes it took effect, and the gap between
    /// that belief and the truth is where the damage lives.
    pub fn validate(&self) -> Result<(), String> {
        let bad: Vec<String> = self
            .auto_approve_tiers
            .iter()
            .filter(|t| !crate::hitl::tier_may_be_granted(**t))
            .map(|t| format!("{t:?}").to_lowercase())
            .collect();
        if bad.is_empty() {
            return Ok(());
        }
        Err(format!(
            "hitl.auto_approve_tiers may not include {} — standing approval is capped at `write`. \
             Those actions have to be approved per-run (`mur channel approve`), because their cost \
             cannot be undone by noticing afterwards.",
            bad.join(", ")
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetLoop {
    #[serde(default = "default_trigger")]
    pub trigger: String,
    // default 0 → resolvers fall back (cap → DEFAULT_MAX_ITERATIONS, budget → no cap),
    // so a minimal `loop:` block (e.g. just `trigger:`) deserializes.
    #[serde(default)]
    pub max_iterations: u32,
    #[serde(default)]
    pub budget_usd: f64,
    #[serde(default)]
    pub deadline: String,
    #[serde(default)]
    pub done_when: String,
    /// Fewest characters a marker-mode synthesis must carry before it may
    /// converge. Absent → the loop default (`DEFAULT_MIN_SYNTHESIS_CHARS`).
    /// `0` turns the check off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_synthesis_chars: Option<usize>,
}

impl FleetLoop {
    /// The loop block a fleet gets when a setter touches it before any was
    /// written: manual trigger, every limit and field unset.
    pub fn manual_default() -> Self {
        Self {
            trigger: "manual".to_string(),
            max_iterations: 0,
            budget_usd: 0.0,
            deadline: String::new(),
            done_when: String::new(),
            min_synthesis_chars: None,
        }
    }
}

fn default_trigger() -> String {
    "manual".to_string()
}

impl Fleet {
    /// The fleet's `limits:` block, or one derived from the legacy
    /// `loop.deadline` / `loop.budget_usd` when the block is absent (§6). An
    /// explicit block — even an empty one — is authoritative; legacy zero /
    /// empty values are absence, not a value.
    pub fn limits_or_legacy(&self) -> Option<crate::limits::Limits> {
        if let Some(l) = &self.limits {
            return Some(l.clone());
        }
        let lc = self.loop_cfg.as_ref()?;
        let deadline = (!lc.deadline.trim().is_empty()).then(|| lc.deadline.trim().to_string());
        let cost_usd = (lc.budget_usd > 0.0).then_some(lc.budget_usd);
        if deadline.is_none() && cost_usd.is_none() {
            return None;
        }
        Some(crate::limits::Limits {
            deadline,
            stuck: None,
            cost_usd,
        })
    }

    pub fn router_or_concierge(&self) -> &str {
        self.router.as_deref().unwrap_or(CONCIERGE_AGENT)
    }
}

/// A fleet name must be a filesystem-safe lowercase slug (it becomes a directory
/// `~/.mur/fleets/<name>` and a channel id `fleet-<name>`).
pub fn valid_fleet_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Longest object name in the fleet shared area, in bytes.
pub const MAX_SHARED_OBJECT_NAME_LEN: usize = 64;

/// A fleet member as named in the shared area: a canonical agent name, so it
/// is the member's directory under `agents/` and in the store. Callers
/// canonicalize what a user typed first; this check is exact.
pub fn valid_member_name(name: &str) -> bool {
    crate::validate_agent_name(name).is_ok()
}

/// An object name in the fleet shared area: `[a-z0-9][a-z0-9._-]{0,63}` with
/// no `..`. It becomes a directory under the member's `admissions/`.
pub fn valid_object_name(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    name.len() <= MAX_SHARED_OBJECT_NAME_LEN
        && name.starts_with(plain)
        && !name.contains("..")
        && name
            .chars()
            .all(|c| plain(c) || matches!(c, '.' | '_' | '-'))
}

/// Channel-id prefix for a fleet's shared channel (`fleet-<name>`).
pub const CHANNEL_PREFIX: &str = "fleet-";

/// Derive the fleet name from a channel id of the form `fleet-<name>`.
///
/// Returns `None` for non-fleet channels, and also for a `fleet-`-prefixed id
/// whose remainder isn't a valid fleet name — so a crafted channel id can't
/// smuggle a path-traversal segment or otherwise masquerade as a fleet to pull
/// in fleet-scoped skills.
pub fn fleet_name_from_channel_id(channel_id: &str) -> Option<&str> {
    let name = channel_id.strip_prefix(CHANNEL_PREFIX)?;
    valid_fleet_name(name).then_some(name)
}

/// Job status lifecycle: queued → running → {done, failed, canceled}, with
/// `blocked` as a non-terminal detour: the run reached an action that needs a
/// human and stopped there. An approval resumes it, so it is deliberately NOT
/// terminal — reporting it as done would claim work nobody did, and reporting
/// it as failed would claim a fault that did not occur.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Queued,
    Running,
    Blocked,
    Done,
    Failed,
    Canceled,
}

impl JobStatus {
    /// Returns true if the job has reached a terminal state.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            JobStatus::Done | JobStatus::Failed | JobStatus::Canceled
        )
    }

    /// Lowercase name — matches the serde representation and the A2A `TaskState`
    /// mapping. Use this for display instead of `{:?}`/`Debug`, which is not a
    /// stable display contract.
    pub fn as_str(&self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::Blocked => "blocked",
            JobStatus::Done => "done",
            JobStatus::Failed => "failed",
            JobStatus::Canceled => "canceled",
        }
    }
}

impl std::fmt::Display for JobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A job represents a unit of work submitted to a fleet for execution.
/// The `id` is a UUIDv7 — time-sortable, so FIFO ordering is just a filename sort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub text: String,
    /// "cli" | "a2a:<agent-id>" (a2a follow-on).
    pub source: String,
    pub status: JobStatus,
    /// RFC3339 timestamps.
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// Channel run executed job (results live there).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_name_is_stable() {
        // The literal is the contract other crates (mur-core, mur-agent-runtime)
        // pass this same value across process boundaries — pin it against
        // accidental rename.
        assert_eq!(RUN_ID_ENV, "MUR_RUN_ID");
    }

    #[test]
    fn valid_fleet_name_accepts_and_rejects() {
        // accepted
        assert!(valid_fleet_name("dev"));
        assert!(valid_fleet_name("dev-team"));
        assert!(valid_fleet_name("dev_1"));
        assert!(valid_fleet_name("ab12"));
        // rejected
        assert!(!valid_fleet_name("")); // empty
        assert!(!valid_fleet_name("../x")); // path traversal
        assert!(!valid_fleet_name("a/b")); // slash
        assert!(!valid_fleet_name("a\\b")); // backslash
        assert!(!valid_fleet_name("Dev")); // uppercase
        assert!(!valid_fleet_name("a b")); // space
        assert!(!valid_fleet_name(".hidden")); // dot
    }

    #[test]
    fn fleet_name_from_channel_id_extracts_and_validates() {
        // valid fleet channels
        assert_eq!(fleet_name_from_channel_id("fleet-dev"), Some("dev"));
        assert_eq!(
            fleet_name_from_channel_id("fleet-my-squad"),
            Some("my-squad")
        );
        assert_eq!(fleet_name_from_channel_id("fleet-ab12"), Some("ab12"));
        // not a fleet channel
        assert_eq!(fleet_name_from_channel_id("dev"), None);
        assert_eq!(fleet_name_from_channel_id("agent:foo:uuid"), None);
        // prefixed but invalid remainder → rejected (no masquerading)
        assert_eq!(fleet_name_from_channel_id("fleet-"), None); // empty
        assert_eq!(fleet_name_from_channel_id("fleet-../etc"), None); // traversal
        assert_eq!(fleet_name_from_channel_id("fleet-a/b"), None); // slash
        assert_eq!(fleet_name_from_channel_id("fleet-Dev"), None); // uppercase
    }

    #[test]
    fn fleet_minimal_yaml_deserializes_with_defaults() {
        let f: Fleet = serde_yaml::from_str("name: dev\nchannel_id: fleet-dev\n").unwrap();
        assert_eq!(f.name, "dev");
        assert_eq!(f.channel_id, "fleet-dev");
        assert!(f.members.is_empty());
        assert_eq!(f.router_or_concierge(), CONCIERGE_AGENT);
        assert!(f.loop_cfg.is_none());
    }

    /// `hitl.mode` must survive a round-trip and stay absent when unset — an
    /// absent policy means "use the TTY-derived default", which is a different
    /// statement from any of the three explicit modes.
    #[test]
    fn fleet_hitl_mode_parses_and_defaults_to_absent() {
        let bare: Fleet = serde_yaml::from_str("name: dev\nchannel_id: fleet-dev\n").unwrap();
        assert!(bare.hitl.is_none(), "no policy stated ⇒ auto");

        let declared: Fleet =
            serde_yaml::from_str("name: dev\nchannel_id: fleet-dev\nhitl:\n  mode: deny\n")
                .unwrap();
        assert_eq!(
            declared.hitl.as_ref().and_then(|h| h.mode),
            Some(crate::hitl::Unanswered::Deny)
        );

        for (yaml, want) in [
            ("defer", crate::hitl::Unanswered::Defer),
            ("wait", crate::hitl::Unanswered::Wait),
            ("deny", crate::hitl::Unanswered::Deny),
        ] {
            let f: Fleet = serde_yaml::from_str(&format!(
                "name: dev\nchannel_id: fleet-dev\nhitl:\n  mode: {yaml}\n"
            ))
            .unwrap();
            assert_eq!(f.hitl.and_then(|h| h.mode), Some(want));
        }

        // An unknown mode is a typo, not a silent fallback to something looser.
        assert!(
            serde_yaml::from_str::<Fleet>(
                "name: dev\nchannel_id: fleet-dev\nhitl:\n  mode: yolo\n"
            )
            .is_err()
        );
    }

    /// `auto_approve_tiers` parses; `validate` accepts write-and-below and
    /// refuses everything above — loudly, because a user who wrote
    /// `destructive` believes it took effect, and the gap between that belief
    /// and the truth is where the damage lives.
    #[test]
    fn auto_approve_tiers_parse_and_validate_against_the_ceiling() {
        let f: Fleet = serde_yaml::from_str(
            "name: dev\nchannel_id: fleet-dev\nhitl:\n  auto_approve_tiers: [read, write]\n",
        )
        .unwrap();
        let hitl = f.hitl.as_ref().unwrap();
        assert_eq!(
            hitl.auto_approve_tiers,
            vec![crate::hitl::RiskTier::Read, crate::hitl::RiskTier::Write]
        );
        assert!(hitl.validate().is_ok());

        let f: Fleet = serde_yaml::from_str(
            "name: dev\nchannel_id: fleet-dev\nhitl:\n  auto_approve_tiers: [write, destructive]\n",
        )
        .unwrap();
        let err = f.hitl.as_ref().unwrap().validate().unwrap_err();
        assert!(err.contains("destructive"), "{err}");
        assert!(err.contains("write"), "the ceiling must be named: {err}");
    }

    #[test]
    fn fleet_yaml_roundtrip_and_router_default() {
        let f = Fleet {
            name: "dev".into(),
            display_name: "Dev Team".into(),
            goal: "ship it".into(),
            router: None,
            team_id: None,
            members: vec!["pm".into(), "qa".into()],
            channel_id: "fleet-dev".into(),
            procedure: vec![],
            rules: vec![],
            skills: vec![],
            loop_cfg: None,
            parallel: None,
            hitl: None,
            requires_programs: vec![],
            limits: None,
            needs: vec![],
        };
        assert_eq!(f.router_or_concierge(), CONCIERGE_AGENT);
        let yaml = serde_yaml::to_string(&f).unwrap();
        let back: Fleet = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(back, f);
        // `loop:` key (not `loop_cfg`) when present
        let with_loop: Fleet = serde_yaml::from_str(
            "name: dev\ndisplay_name: Dev\ngoal: test\nchannel_id: fleet-dev\nrules: []\nskills: []\nmembers: []\nloop:\n  trigger: manual\n  max_iterations: 3\n  budget_usd: 1.0\n  deadline: '2026-12-31'\n  done_when: 'all_tasks_done'\n",
        ).unwrap();
        assert_eq!(with_loop.loop_cfg.unwrap().max_iterations, 3);
    }

    #[test]
    fn minimal_loop_block_deserializes_with_defaults() {
        // A `loop:` block with only a trigger must not fail (max_iterations /
        // budget_usd default to 0 → resolvers fall back).
        let f: Fleet = serde_yaml::from_str(
            "name: dev\nchannel_id: fleet-dev\nloop:\n  trigger: \"interval:1h\"\n",
        )
        .unwrap();
        let l = f.loop_cfg.unwrap();
        assert_eq!(l.trigger, "interval:1h");
        assert_eq!(l.max_iterations, 0);
        assert_eq!(l.budget_usd, 0.0);
    }

    #[test]
    fn job_status_serde_is_lowercase_and_terminal_predicate() {
        assert_eq!(
            serde_yaml::to_string(&JobStatus::Queued).unwrap().trim(),
            "queued"
        );
        assert_eq!(
            serde_yaml::to_string(&JobStatus::Done).unwrap().trim(),
            "done"
        );
        assert!(!JobStatus::Queued.is_terminal());
        assert!(!JobStatus::Running.is_terminal());
        assert!(JobStatus::Done.is_terminal());
        assert!(JobStatus::Failed.is_terminal());
        assert!(JobStatus::Canceled.is_terminal());
    }

    #[test]
    fn job_status_as_str_and_display_match_serde_for_all_variants() {
        for s in [
            JobStatus::Queued,
            JobStatus::Running,
            JobStatus::Done,
            JobStatus::Failed,
            JobStatus::Canceled,
        ] {
            let serde = serde_yaml::to_string(&s).unwrap();
            assert_eq!(
                serde.trim(),
                s.as_str(),
                "as_str must match serde for {s:?}"
            );
            assert_eq!(s.to_string(), s.as_str(), "Display must delegate to as_str");
        }
    }

    #[test]
    fn job_yaml_roundtrip_with_optional_fields_skipped() {
        let j = Job {
            id: "0190f3a2-0000-7000-8000-000000000000".into(),
            text: "ship it".into(),
            source: "cli".into(),
            status: JobStatus::Queued,
            created_at: "2026-06-24T00:00:00Z".into(),
            started_at: None,
            finished_at: None,
            run_id: None,
            result: None,
            error: None,
        };
        let yaml = serde_yaml::to_string(&j).unwrap();
        assert!(
            !yaml.contains("started_at"),
            "None optionals must be skipped: {yaml}"
        );
        let back: Job = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(back, j);
    }
}

#[cfg(test)]
mod shared_name_tests {
    use super::*;

    #[test]
    fn object_name_table() {
        let max = "a".repeat(MAX_SHARED_OBJECT_NAME_LEN);
        for ok in ["a", "0", "report.md", "a-b_c.1", "a.b.c", max.as_str()] {
            assert!(valid_object_name(ok), "{ok:?} should pass");
        }
        let over = "a".repeat(MAX_SHARED_OBJECT_NAME_LEN + 1);
        for bad in [
            "",
            ".",
            "..",
            ".hidden",
            "-a",
            "_a",
            "a..b",
            "a/b",
            "a\\b",
            "A",
            "aB",
            "a b",
            "a\n",
            "a\0",
            "é",
            "報告",
            over.as_str(),
        ] {
            assert!(!valid_object_name(bad), "{bad:?} should fail");
        }
    }

    #[test]
    fn member_name_table() {
        let max = "a".repeat(crate::MAX_AGENT_NAME_LEN);
        for ok in ["mur", "Mur", "council-challenger", "a_b", "9", max.as_str()] {
            assert!(valid_member_name(ok), "{ok:?} should pass");
        }
        let over = "a".repeat(crate::MAX_AGENT_NAME_LEN + 1);
        for bad in [
            "",
            ".",
            "..",
            ".mur",
            "a.b",
            "-mur",
            "a/b",
            "a b",
            "é",
            "代理",
            over.as_str(),
        ] {
            assert!(!valid_member_name(bad), "{bad:?} should fail");
        }
    }
}

#[cfg(test)]
mod limits_tests {
    use super::*;

    fn fleet(loop_cfg: Option<FleetLoop>, limits: Option<crate::limits::Limits>) -> Fleet {
        Fleet {
            name: "dev".into(),
            display_name: String::new(),
            goal: "g".into(),
            router: None,
            team_id: None,
            members: vec![],
            channel_id: "fleet-dev".into(),
            procedure: vec![],
            rules: vec![],
            skills: vec![],
            loop_cfg,
            parallel: None,
            hitl: None,
            requires_programs: vec![],
            limits,
            needs: vec![],
        }
    }

    /// §6: a fleet written before `limits:` existed keeps its bound — the old
    /// loop.deadline / loop.budget_usd are read as limits until it is
    /// rewritten. An explicit `limits:` block wins outright, even if empty.
    #[test]
    fn legacy_loop_fields_are_read_as_limits_only_when_the_block_is_absent() {
        let lc = FleetLoop {
            trigger: "manual".into(),
            max_iterations: 8,
            budget_usd: 5.0,
            deadline: "2h".into(),
            done_when: String::new(),
            min_synthesis_chars: None,
        };
        let legacy = fleet(Some(lc.clone()), None)
            .limits_or_legacy()
            .expect("derived");
        assert_eq!(legacy.deadline.as_deref(), Some("2h"));
        assert_eq!(legacy.cost_usd, Some(5.0));
        assert_eq!(legacy.stuck, None, "the old loop had no stuck setting");

        // Zero / empty legacy values are absence, not a value.
        let zero = FleetLoop {
            budget_usd: 0.0,
            deadline: String::new(),
            ..lc.clone()
        };
        assert_eq!(fleet(Some(zero), None).limits_or_legacy(), None);

        // An explicit block, even empty, is authoritative.
        let explicit = fleet(Some(lc), Some(crate::limits::Limits::default())).limits_or_legacy();
        assert_eq!(explicit, Some(crate::limits::Limits::default()));

        // Round trip: a fleet without limits serialises without the key.
        let yaml = serde_yaml_ng::to_string(&fleet(None, None)).unwrap();
        assert!(!yaml.contains("limits"), "{yaml}");
    }

    /// `needs:` round-trips and is absent from the YAML when empty — a fleet
    /// that declares nothing gets no preflight and no new key.
    #[test]
    fn needs_round_trip_and_stay_absent_when_empty() {
        let mut f = fleet(None, None);
        assert!(!serde_yaml_ng::to_string(&f).unwrap().contains("needs"));
        f.needs = vec!["write_file".into(), "bash".into()];
        let yaml = serde_yaml_ng::to_string(&f).unwrap();
        assert!(yaml.contains("needs:"), "{yaml}");
        let back: Fleet = serde_yaml_ng::from_str(&yaml).unwrap();
        assert_eq!(
            back.needs,
            vec!["write_file".to_string(), "bash".to_string()]
        );
    }

    fn proc_fleet(extra: &str) -> Fleet {
        serde_yaml::from_str(&format!(
            "name: council\nchannel_id: fleet-council\nmembers: [a, b]\n{extra}"
        ))
        .unwrap()
    }

    #[test]
    fn procedure_absent_is_empty_and_not_serialized() {
        let f = proc_fleet("");
        assert!(f.procedure.is_empty());
        assert!(f.validate_procedure().is_ok());
        assert!(!serde_yaml::to_string(&f).unwrap().contains("procedure"));
    }

    #[test]
    fn procedure_parses_and_keeps_dep_order() {
        let f = proc_fleet(
            "procedure:\n  - {id: p1, member: a, task: one}\n  - {id: p2, member: b}\n  - {id: r, member: a, task: rev, depends_on: [p2, p1]}\n",
        );
        assert_eq!(f.procedure.len(), 3);
        assert_eq!(f.procedure[1].task, "");
        assert_eq!(f.procedure[2].depends_on, vec!["p2", "p1"]);
        assert!(f.validate_procedure().is_ok());
    }

    #[test]
    fn procedure_rejects_unknown_member() {
        let f = proc_fleet("procedure:\n  - {id: p1, member: ghost}\n");
        let err = f.validate_procedure().unwrap_err();
        assert!(err.contains("ghost"), "{err}");
    }

    #[test]
    fn procedure_rejects_duplicate_and_empty_ids() {
        let f = proc_fleet("procedure:\n  - {id: p1, member: a}\n  - {id: p1, member: b}\n");
        assert!(f.validate_procedure().unwrap_err().contains("p1"));
        let f = proc_fleet("procedure:\n  - {id: '  ', member: a}\n");
        assert!(f.validate_procedure().is_err());
    }

    #[test]
    fn procedure_rejects_missing_dep() {
        let f = proc_fleet("procedure:\n  - {id: p1, member: a, depends_on: [nope]}\n");
        let err = f.validate_procedure().unwrap_err();
        assert!(err.contains("nope"), "{err}");
    }

    #[test]
    fn procedure_rejects_oversize() {
        let steps: String = (0..=FLEET_PROCEDURE_MAX_STEPS)
            .map(|i| format!("  - {{id: s{i}, member: a}}\n"))
            .collect();
        let f = proc_fleet(&format!("procedure:\n{steps}"));
        assert!(f.validate_procedure().is_err());
    }

    #[test]
    fn procedure_and_parallel_are_exclusive() {
        let mut f = proc_fleet("procedure:\n  - {id: p1, member: a}\n");
        f.parallel = Some(serde_yaml::from_str("judge:\n  model: m\ntracks: []\n").unwrap());
        let err = f.validate_procedure().unwrap_err();
        assert!(err.contains("parallel"), "{err}");
    }
}
