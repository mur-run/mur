//! C4 — Cron-triggered message injection.
//!
//! `ScheduleEntry.cron` is a 5-field POSIX expression (min hour dom month dow).
//! The `cron` crate requires 6 fields; we prepend `"0 "` (sec=0) at parse time.
//! Each entry runs in its own infinite tokio loop: parse → find next fire →
//! sleep → inject → repeat. All loops are children of `CronScheduler::spawn`,
//! which returns a single `JoinHandle` aborted on SIGTERM by the supervisor.

use crate::llm::{BackgroundKind, RequestIntent};
use crate::task_runner::{TaskOutcome, TaskRunner, TaskSpec};
use anyhow::{Context, Result};
use chrono::{DateTime, Local, Utc};
use cron::Schedule;
use mur_channel::ChannelService;
use mur_common::a2a::{Message, MessagePart};
use mur_common::agent::{SCHEDULE_CHANNEL_FILE, ScheduleEntry};
use mur_common::identity::AgentIdentity;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

mod missed;

pub use missed::{FiringOutcome, read_firing_outcome};

/// Build the `TaskSpec` for a cron-fired injection. Extracted so the
/// `Background(Scheduled)` tagging can be asserted in a unit test without
/// driving the full async cron loop — nobody is synchronously waiting on a
/// cron trigger, so this is an unambiguous background call site.
fn scheduled_task_spec(message: &str) -> TaskSpec {
    TaskSpec {
        cwd: None,
        input: Message {
            role: "user".into(),
            parts: vec![MessagePart::Text {
                text: message.to_string(),
            }],
        },
        context_task_id: None,
        task_id: None,
        active_fleet: None,
        active_team: None,
        intent: RequestIntent::Background(BackgroundKind::Scheduled),
        output_artifact_path: None,
        attended: false,
        deadline_secs: None,
        tool_allowlist: None,
        consult_scope: None,
        channel: None,
        session_override: None,
    }
}

/// Whether a bounded entry has run out of firings — its next occurrence falls
/// after the bound. `None` means unbounded, the shape every recurring entry has.
///
/// Extracted from the async loop for the same reason [`scheduled_task_spec`] is:
/// nothing else can assert the boundary without driving a real cron wait.
///
fn bound_exhausted(next: DateTime<Local>, not_after: Option<&str>) -> bool {
    parse_bound(not_after).is_some_and(|b| next > b)
}

/// A `not_after` bound as an instant — `None` for both "absent" and "does not
/// parse".
///
/// Public because every surface that renders a schedule must read the bound the
/// same way the scheduler does. Sharing this function makes that structural: a
/// second parser could drift, and the drift would show an entry as finished on
/// the Panel while the scheduler kept firing it.
///
/// Unparseable folding into `None` is deliberate — the two ways to be wrong are
/// not symmetric. Ignoring a corrupt bound lets a one-shot repeat, which is
/// visible in `mur agent schedule list` and one `remove` away. Honouring it
/// would retire the entry, and a reminder that silently never fires is the
/// failure the user has no way to notice.
pub fn parse_bound(not_after: Option<&str>) -> Option<DateTime<Local>> {
    let raw = not_after?;
    match DateTime::parse_from_rfc3339(raw) {
        Ok(b) => Some(b.with_timezone(&Local)),
        Err(e) => {
            warn!(
                not_after = %raw, error = %e,
                "not_after is not RFC3339; treating the entry as unbounded"
            );
            None
        }
    }
}

/// Where a fired entry leaves its reply.
///
/// Before #1125 a completed scheduled turn was discarded: the scheduler warned
/// on failure and did nothing at all with success, so a reminder fired on the
/// second and reached nobody.
///
/// The reply now goes two places. The channel is the record — signed, and read
/// by the Hub, the Panel and `mur channel` alike. The companion inbox is where
/// a person is already looking, and is what the Hub raises a system
/// notification from. Neither replaces the other, and neither is conditional on
/// the other succeeding.
pub struct ScheduleSink {
    pub mur_home: PathBuf,
    pub agent: String,
    pub identity: Arc<AgentIdentity>,
    pub key_version: u32,
    /// The agent's BCP-47 locale, written into the inbox entry's front matter.
    /// Carried rather than guessed: the entry claims a locale either way, and a
    /// guessed one is a small lie in a file the Hub renders.
    ///
    /// May be empty. `CompanionConfig.locale` has a serde default, but a
    /// default only fires when the key is *absent* — a profile carrying
    /// `locale: ""` yields an empty string, which is what real profiles on disk
    /// do. Read it through [`resolved_locale`] rather than directly.
    pub locale: String,
}

/// Put the reply in the companion inbox, where the Hub already shows what an
/// agent has said to you.
///
/// This reuses the companion's `Notifier` and deliberately skips its `Outbox`.
/// The outbox exists to decide *whether* to speak (quiet hours, rhythm, earned
/// permission) and *what* to say (situation weights, template cooldowns). A
/// schedule has answers to both, supplied by the person who wrote it — running
/// it through gates built to govern unprompted chatter would let a reminder be
/// dropped for being the wrong topic at the wrong hour.
///
/// Skipping those gates is not a privilege. Quiet hours exist so the agent does
/// not start conversations while you sleep; a 10:00 reminder you set is not
/// that.
/// The locale to stamp on an inbox entry.
///
/// An empty carried value is treated as absent. Writing `locale:` with nothing
/// after it is worse than the default it was meant to avoid: a reader cannot
/// tell a blank claim from a missing field, and the Hub renders the front
/// matter as-is. Observed in production — every profile on this machine carries
/// `companion.locale: ""`, so the serde default never fires.
fn resolved_locale(carried: &str) -> String {
    if carried.trim().is_empty() {
        mur_common::agent::default_locale()
    } else {
        carried.to_string()
    }
}

async fn notify_inbox(sink: &ScheduleSink, task_id: &str, body: &str, now: DateTime<Utc>) {
    use crate::companion::notifier::{CompanionMessage, Notifier, StdoutNotifier};

    let inbox = sink
        .mur_home
        .join("agents")
        .join(&sink.agent)
        .join("companion/inbox");
    let msg = CompanionMessage {
        id: task_id.to_string(),
        situation: mur_common::companion::Situation::Scheduled,
        // No template was picked — the text is the schedule's own message.
        template_id: "scheduled".to_string(),
        locale: resolved_locale(&sink.locale),
        body: body.to_string(),
        generated_at: now,
    };
    if let Err(e) = StdoutNotifier::new(inbox).send(&msg).await {
        // Deliberately says only what this call knows. The earlier phrasing
        // claimed the channel write had succeeded, which this function never
        // checked — the same shape of unchecked assertion the whole batch is
        // about, reintroduced inside its own fix.
        warn!(error = %e, task_id = %task_id, "scheduled reply could not be written to the inbox");
    }
}

/// The channel a fired entry writes to — created once, then remembered in the
/// agent's home.
///
/// Deliberately not `ChannelService::latest_for_agent`: that returns whatever
/// conversation the agent last took part in, so a breakfast reminder would land
/// in the middle of an unrelated chat, and in a different thread each time it
/// fired. A remembered id keeps every firing in one findable place.
///
/// A marker naming a channel that no longer loads is replaced rather than
/// treated as an error — deleting a channel must not silently stop an agent's
/// schedules from being recorded anywhere.
fn schedule_channel(svc: &ChannelService, mur_home: &Path, agent: &str) -> Result<String> {
    let marker = mur_home
        .join("agents")
        .join(agent)
        .join(SCHEDULE_CHANNEL_FILE);
    if let Ok(raw) = std::fs::read_to_string(&marker) {
        let id = raw.trim();
        if !id.is_empty() && svc.exists(id) {
            return Ok(id.to_string());
        }
    }
    let ch = svc.create_for_agent(agent, mur_channel::service::ChannelOwner::Legacy)?;
    if let Some(dir) = marker.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&marker, &ch.id).context("record the schedule channel id")?;
    Ok(ch.id)
}

/// Append a completed scheduled turn's reply to the agent's schedule channel.
///
/// Best-effort, like the `channel/delegate` write it mirrors: a schedule that
/// fired must not be reported as failed because the channel store was busy.
async fn record_reply(sink: &ScheduleSink, task: &mur_common::a2a::Task, entry: &ScheduleEntry) {
    let cron = entry.cron.as_str();
    let text = crate::protocol::methods::channel_delegate::reply_text_of(task);
    if text.trim().is_empty() {
        return;
    }
    let write = || -> Result<()> {
        let svc = ChannelService::open(&sink.mur_home)?;
        let channel_id = schedule_channel(&svc, &sink.mur_home, &sink.agent)?;
        crate::protocol::methods::channel_delegate::append_self_reply(
            &sink.mur_home,
            &channel_id,
            &sink.agent,
            &sink.identity,
            sink.key_version,
            &text,
            &task.id,
            Some(missed::reply_key(&task.id, entry)),
        )
    };
    if let Err(e) = write() {
        warn!(
            error = %e, cron = %cron, task_id = %task.id,
            "cron-triggered turn completed but its reply could not be recorded"
        );
    }

    // #2464: the conversation the reminder was asked in. The schedule channel
    // above is the record; this is where the person who asked is looking.
    // Best-effort and independent of the record: a deleted conversation must
    // not cost the reply its record, and no channel is created in its place —
    // a conversation that reappears empty would be a stranger thing to find.
    if let Some(chat) = entry.reply_to.as_deref() {
        let deliver = || -> Result<()> {
            let svc = ChannelService::open(&sink.mur_home)?;
            anyhow::ensure!(svc.exists(chat), "conversation {chat} no longer exists");
            crate::protocol::methods::channel_delegate::append_self_reply(
                &sink.mur_home,
                chat,
                &sink.agent,
                &sink.identity,
                sink.key_version,
                &text,
                &task.id,
                Some(format!("sched-reply-to:{}", task.id)),
            )
        };
        if let Err(e) = deliver() {
            warn!(
                error = %e, cron = %cron, task_id = %task.id,
                "scheduled reply could not be delivered to the conversation it was asked in"
            );
        }
    }

    // The channel makes the reply findable; the inbox is where a person is
    // already looking. Both, because neither replaces the other — and the
    // inbox attempt does not depend on the channel write having succeeded.
    notify_inbox(sink, &task.id, &text, chrono::Utc::now()).await;
}

/// Where the scheduler reads its entries from. A fixed list (tests) or a
/// live read of `profile.yaml`'s `lifecycle.schedule`.
pub type EntrySource = Arc<dyn Fn() -> Vec<ScheduleEntry> + Send + Sync>;

/// How often a live scheduler compares its running entries with the file —
/// the same tick as the idle scheduler, so a `remind` granted while the agent
/// is idle starts within half a minute, no turn needed.
pub const RECONCILE_SECS: u64 = 30;

pub struct CronScheduler {
    source: EntrySource,
    runner: Arc<TaskRunner>,
    /// `None` leaves the pre-#1125 behaviour — a fired turn is run and its
    /// reply discarded. Only tests construct the scheduler that way.
    sink: Option<Arc<ScheduleSink>>,
    reconcile_every: std::time::Duration,
}

impl CronScheduler {
    pub fn new(entries: Vec<ScheduleEntry>, runner: Arc<TaskRunner>) -> Self {
        Self::live(Arc::new(move || entries.clone()), runner)
    }

    /// Entries re-read from `source` every [`RECONCILE_SECS`].
    pub fn live(source: EntrySource, runner: Arc<TaskRunner>) -> Self {
        Self {
            source,
            runner,
            sink: None,
            reconcile_every: std::time::Duration::from_secs(RECONCILE_SECS),
        }
    }

    /// Record each fired turn's reply into the agent's schedule channel.
    pub fn with_sink(mut self, sink: ScheduleSink) -> Self {
        self.sink = Some(Arc::new(sink));
        self
    }

    pub fn with_reconcile_interval(mut self, d: std::time::Duration) -> Self {
        self.reconcile_every = d;
        self
    }

    /// Spawn the outer task: one inner loop per entry, reconciled against the
    /// source on every tick. Aborting the returned handle (SIGTERM path in
    /// supervisor) cancels every entry. Push it onto `transport_tasks`.
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        let cancel = CancellationToken::new();
        tokio::spawn(async move {
            let _guard = cancel.clone().drop_guard(); // cancel all entries on abort
            let mut running: Vec<Running<ScheduleEntry>> = Vec::new();
            loop {
                let wanted = (self.source)();
                let plan = reconcile(&running, &wanted);
                for i in plan.remove.iter().rev() {
                    let gone = running.remove(*i);
                    // Stops a loop waiting for its next firing. A firing in
                    // progress is not interrupted: `run_entry` only watches the
                    // token while it sleeps, so the turn finishes, then exits.
                    gone.cancel.cancel();
                    info!(cron = %gone.item.cron, "schedule entry removed; stopped");
                }
                for entry in plan.add {
                    let child = cancel.child_token();
                    let (runner, sink, c) = (self.runner.clone(), self.sink.clone(), child.clone());
                    let e = entry.clone();
                    tokio::spawn(async move { run_entry(e, runner, c, sink).await });
                    info!(cron = %entry.cron, "schedule entry started");
                    running.push(Running {
                        item: entry,
                        cancel: child,
                    });
                }
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(self.reconcile_every) => {}
                }
            }
        })
    }
}

/// One live entry and the token that stops it.
pub struct Running<T> {
    pub item: T,
    pub cancel: CancellationToken,
}

/// What to change to make `running` match `wanted`.
#[derive(Debug, PartialEq)]
pub struct Plan<T> {
    /// Indexes into `running`, ascending.
    pub remove: Vec<usize>,
    pub add: Vec<T>,
}

/// Per-entry diff, by value. An unchanged entry keeps its task — and with it
/// its place in the wait for the next firing — so editing one reminder never
/// restarts the others. An edited entry is a removal plus an addition. Equal
/// duplicates are matched one-for-one, so a list holding the same entry twice
/// keeps two loops.
pub fn reconcile<T: PartialEq + Clone>(running: &[Running<T>], wanted: &[T]) -> Plan<T> {
    let mut claimed = vec![false; running.len()];
    let mut add = Vec::new();
    for w in wanted {
        match (0..running.len()).find(|&i| !claimed[i] && running[i].item == *w) {
            Some(i) => claimed[i] = true,
            None => add.push(w.clone()),
        }
    }
    let remove = (0..running.len()).filter(|&i| !claimed[i]).collect();
    Plan { remove, add }
}

async fn run_entry(
    entry: ScheduleEntry,
    runner: Arc<TaskRunner>,
    cancel: CancellationToken,
    sink: Option<Arc<ScheduleSink>>,
) {
    let expr = format!("0 {}", entry.cron);
    let schedule = match Schedule::from_str(&expr) {
        Ok(s) => s,
        Err(e) => {
            warn!(cron = %entry.cron, error = %e, "invalid cron expression; entry skipped");
            return;
        }
    };

    // Whether this loop has fired. A one-off that retires after firing here
    // was delivered; one that retires before ever firing may have been missed
    // while the runtime was down (#2436), and the channel is asked.
    let mut fired_here = false;
    loop {
        let now = Local::now();
        let next = match schedule.upcoming(Local).next() {
            Some(t) => t,
            None => {
                warn!(cron = %entry.cron, "cron expression yields no future times; entry disabled");
                return;
            }
        };

        if bound_exhausted(next, entry.not_after.as_deref()) {
            info!(
                cron = %entry.cron,
                not_after = entry.not_after.as_deref().unwrap_or_default(),
                "schedule retired — its last firing is past, so it will not repeat"
            );
            if !fired_here
                && let (Some(sink), Some(bound)) =
                    (sink.as_deref(), parse_bound(entry.not_after.as_deref()))
            {
                missed::report_missed(sink, &entry, bound, Utc::now()).await;
            }
            return;
        }

        let delta = next - now;

        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = async {
                match delta.to_std() {
                    Ok(dur) => tokio::time::sleep(dur).await,
                    Err(_) => {
                        warn!(cron = %entry.cron, "negative delta after clock adjustment; firing immediately");
                    }
                }
            } => {}
        }

        info!(cron = %entry.cron, message = %entry.message, "cron trigger firing");

        if let Some(ref target) = entry.sends_to {
            warn!(
                sends_to = %target,
                "sends_to cross-agent dispatch not yet implemented; message injected locally"
            );
        }

        fired_here = true;
        let outcome = runner.run_sync(scheduled_task_spec(&entry.message)).await;

        match &outcome {
            // M2: surface LLM failures in supervisor logs
            TaskOutcome::Failed(t) | TaskOutcome::Refused(t) => warn!(
                cron = %entry.cron,
                task_id = %t.id,
                "cron-triggered task failed"
            ),
            // #1125: a completed turn used to end here, which is how a reminder
            // fired on the second and reached nobody.
            TaskOutcome::Completed(t) => {
                if let Some(sink) = sink.as_deref() {
                    record_reply(sink, t, &entry).await;
                }
            }
            TaskOutcome::Cancelled(_) => {}
        }
    }
}

/// Return the next `count` fire times for a 5-field POSIX cron expression.
///
/// Used by `mur agent schedule next` to preview upcoming firings.
/// Converts 5-field → 6-field by prepending `"0 "` (seconds = 0).
pub fn next_n_fires(cron_expr: &str, count: usize) -> Result<Vec<chrono::DateTime<Local>>> {
    let expr = format!("0 {cron_expr}");
    let schedule = Schedule::from_str(&expr)
        .with_context(|| format!("parse cron expression {cron_expr:?}"))?;
    Ok(schedule.upcoming(Local).take(count).collect())
}

/// The bound a one-off entry carries: its own first firing.
///
/// Shared by `mur agent schedule add --once` and the agent's `remind` tool, so
/// the two cannot drift on what "once" means. Two derivations of the same idea
/// would each pass their own tests while disagreeing with each other, and
/// nothing would report it.
///
/// `None` for a recurring entry, and also when the expression has no future
/// firing — an entry that never fires needs no bound.
pub fn one_off_bound(cron_expr: &str, once: bool) -> Option<String> {
    once.then(|| next_n_fires(cron_expr, 1).ok())
        .flatten()
        .and_then(|v| v.first().map(|t| t.to_rfc3339()))
}

/// Next fire time strictly after `after`, for a 5-field POSIX cron expression
/// (seconds = 0, same grammar as [`next_n_fires`]). `None` when the expression
/// is invalid or yields no future time. Used by the daemon's fleet auto-run to
/// decide cron due-ness in its poll loop (it has a `last_run` lower bound, so it
/// needs "after X" rather than "after now").
pub fn next_fire_after(
    cron_expr: &str,
    after: chrono::DateTime<Local>,
) -> Option<chrono::DateTime<Local>> {
    let expr = format!("0 {cron_expr}");
    Schedule::from_str(&expr).ok()?.after(&after).next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduled_task_spec_is_tagged_background_scheduled() {
        let spec = scheduled_task_spec("do the thing");
        assert_eq!(
            spec.intent,
            RequestIntent::Background(BackgroundKind::Scheduled),
            "cron-fired turns are runtime-initiated and tagged as such; \
             routing reads the kind and keeps them off Smart's cheap model (#2464)"
        );
    }

    fn at(s: &str) -> DateTime<Local> {
        DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&Local)
    }

    #[test]
    fn an_unbounded_entry_never_retires() {
        assert!(
            !bound_exhausted(at("2099-01-01T00:00:00+08:00"), None),
            "a recurring entry carries no bound and must keep firing forever"
        );
    }

    #[test]
    fn the_firing_a_bound_names_is_still_allowed() {
        // The boundary case that makes a one-shot fire at all: `not_after` is
        // set to the entry's own first firing, so that firing must be admitted
        // and only the NEXT one retired. An off-by-one here turns every
        // one-shot reminder into one that never arrives.
        let fire = "2026-09-01T10:00:00+08:00";
        assert!(
            !bound_exhausted(at(fire), Some(fire)),
            "the firing the bound names must happen"
        );
    }

    #[test]
    fn the_firing_after_the_bound_retires_the_entry() {
        assert!(
            bound_exhausted(
                at("2027-09-01T10:00:00+08:00"),
                Some("2026-09-01T10:00:00+08:00")
            ),
            "cron has no year, so a dated request recurs annually — the bound is \
             the only thing that stops next September from firing too (#1119)"
        );
    }

    /// Found in production, not by a unit test — the test fixture said
    /// "zh-TW" while every real profile on the machine carried `locale: ""`.
    /// A serde default only fires when the key is absent, and these keys are
    /// present and empty.
    #[test]
    fn an_empty_carried_locale_falls_back_rather_than_writing_a_blank_claim() {
        assert!(
            !resolved_locale("").is_empty(),
            "an entry must claim some locale"
        );
        assert!(
            !resolved_locale("   ").is_empty(),
            "whitespace is not a locale"
        );
        assert_eq!(resolved_locale(""), mur_common::agent::default_locale());
    }

    /// The control: a real locale is carried through untouched, so the fallback
    /// cannot quietly override what the profile actually says.
    #[test]
    fn a_real_carried_locale_is_used_as_is() {
        assert_eq!(resolved_locale("zh-TW"), "zh-TW");
    }

    #[test]
    fn a_recurring_entry_gets_no_bound() {
        assert_eq!(one_off_bound("0 9 * * 1-5", false), None);
    }

    #[test]
    fn a_one_off_bound_is_the_expression_own_first_firing() {
        let cron = "0 10 1 9 *";
        let bound = one_off_bound(cron, true).expect("a dated cron has a next firing");
        assert_eq!(
            bound,
            next_n_fires(cron, 1).unwrap()[0].to_rfc3339(),
            "the bound must be the firing the scheduler will admit, not a \
             recomputation that could round differently"
        );
        // And the scheduler must agree that this firing still happens.
        assert!(
            !bound_exhausted(next_n_fires(cron, 1).unwrap()[0], Some(&bound)),
            "the bound `--once` writes must let its own firing through"
        );
    }

    #[test]
    fn an_expression_with_no_future_firing_gets_no_bound() {
        // 31 February. It never fires, so a bound would guard nothing.
        assert_eq!(one_off_bound("0 10 31 2 *", true), None);
    }

    #[test]
    fn the_schedule_channel_is_created_once_and_remembered() {
        // Every firing must land in the same place. Creating a channel per
        // firing would bury a daily reminder under a new thread each morning,
        // which is why this does not just call `create_for_agent` (#1125).
        let tmp = tempfile::tempdir().unwrap();
        let svc = ChannelService::open(tmp.path()).unwrap();
        let first = schedule_channel(&svc, tmp.path(), "probe").unwrap();
        let second = schedule_channel(&svc, tmp.path(), "probe").unwrap();
        assert_eq!(first, second, "the second firing must reuse the channel");
        assert_eq!(
            std::fs::read_to_string(
                tmp.path()
                    .join("agents")
                    .join("probe")
                    .join(SCHEDULE_CHANNEL_FILE)
            )
            .unwrap()
            .trim(),
            first,
            "the marker records the channel it handed out"
        );
    }

    #[test]
    fn a_marker_naming_a_channel_that_is_gone_is_replaced() {
        // Deleting a channel must not permanently stop an agent's schedules
        // from being recorded anywhere — the marker is a cache, not a claim.
        let tmp = tempfile::tempdir().unwrap();
        let svc = ChannelService::open(tmp.path()).unwrap();
        let dir = tmp.path().join("agents").join("probe");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(SCHEDULE_CHANNEL_FILE), "no-such-channel").unwrap();

        let id = schedule_channel(&svc, tmp.path(), "probe").unwrap();
        assert_ne!(id, "no-such-channel", "a dead id must not be handed back");
        assert!(svc.exists(&id), "the replacement must be real");
    }

    #[test]
    fn an_unparseable_bound_leaves_the_entry_firing() {
        assert!(
            !bound_exhausted(at("2099-01-01T00:00:00+08:00"), Some("next tuesday")),
            "a corrupt bound must not silently retire a reminder: a repeat is \
             visible and removable, a reminder that never fires is not"
        );
    }

    fn entry(cron: &str) -> ScheduleEntry {
        ScheduleEntry {
            cron: cron.into(),
            message: "m".into(),
            sends_to: None,
            not_after: None,
            reply_to: None,
        }
    }

    fn running(items: &[ScheduleEntry]) -> Vec<Running<ScheduleEntry>> {
        items
            .iter()
            .map(|e| Running {
                item: e.clone(),
                cancel: CancellationToken::new(),
            })
            .collect()
    }

    #[test]
    fn reconcile_keeps_unchanged_entries_and_swaps_edited_ones() {
        let (a, b, c) = (entry("0 9 * * *"), entry("0 10 * * *"), entry("0 11 * * *"));
        let plan = reconcile(&running(&[a.clone(), b.clone()]), &[a.clone(), c.clone()]);
        assert_eq!(plan.remove, vec![1]);
        assert_eq!(plan.add, vec![c]);
    }

    #[test]
    fn reconcile_of_an_unchanged_list_is_a_no_op() {
        let (a, b) = (entry("0 9 * * *"), entry("0 9 * * *"));
        let plan = reconcile(&running(&[a.clone(), b.clone()]), &[a, b]);
        assert!(plan.remove.is_empty() && plan.add.is_empty(), "{plan:?}");
    }

    /// A reminder granted while the agent is idle fires with no restart and no
    /// turn: the reconcile tick alone picks it up. Paused tokio time, so the
    /// wait for the next minute boundary is virtual.
    #[tokio::test(start_paused = true)]
    async fn an_entry_added_after_start_fires_without_a_restart() {
        use std::sync::Mutex;
        use std::time::Duration;
        let entries: Arc<Mutex<Vec<ScheduleEntry>>> = Arc::new(Mutex::new(vec![]));
        let src = entries.clone();
        let runner = Arc::new(TaskRunner::new_stub_echo());
        let handle = CronScheduler::live(
            Arc::new(move || src.lock().unwrap().clone()),
            runner.clone(),
        )
        .with_reconcile_interval(Duration::from_secs(RECONCILE_SECS))
        .spawn();
        tokio::time::sleep(Duration::from_secs(RECONCILE_SECS * 2)).await;
        assert_eq!(runner.last_activity_at(), 0, "nothing scheduled yet");

        entries.lock().unwrap().push(entry("* * * * *"));
        for _ in 0..10 {
            if runner.last_activity_at() != 0 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(RECONCILE_SECS)).await;
        }
        handle.abort();
        assert_ne!(runner.last_activity_at(), 0, "the added entry never fired");
    }

    /// Removing an entry stops it: the token handed to its loop is cancelled.
    #[test]
    fn a_removed_entry_is_planned_for_cancel() {
        let a = entry("0 9 * * *");
        let plan = reconcile(&running(&[a]), &[]);
        assert_eq!(plan.remove, vec![0]);
    }
}
