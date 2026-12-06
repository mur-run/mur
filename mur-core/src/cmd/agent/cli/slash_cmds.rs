//! Slash-command handling, moved out of `mod.rs` for CLAUDE.md §4's
//! 800-line rule. Pure movement: verbatim.

use super::*;

/// Why a `/channels <target>` lookup found nothing usable.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ResolveErr {
    NotFound,
    /// An id prefix matched more than one channel; carries a typeable handle
    /// for each.
    Ambiguous(Vec<String>),
    /// An id prefix so short it would match almost anything.
    TooShort,
}

/// Shortest id prefix we will act on. Below this a typo silently lands you in
/// someone else's conversation, so we ask for more characters instead.
const MIN_ID_PREFIX: usize = 4;

/// First ordinal ever handed out. `0` is therefore free to mean "this row has
/// no number yet" — the value a channel carries when it predates the ordinals
/// table and has not been backfilled.
const FIRST_ORDINAL: u64 = 1;

/// What the listing shows in the number column for an unnumbered channel.
/// Not `0`: that reads as a handle the user can type, and it is not one.
const NO_ORDINAL: &str = "-";

/// What a user types at `/channels` to name this channel: its ordinal, or
/// its id handle when it has no number yet.
pub(super) fn channel_handle(s: &persist::SessionInfo) -> String {
    handle_of(s.ordinal, &s.handle)
}

/// `channel_handle` from the raw parts, for callers holding a `ChannelMeta`.
/// `handle` is the id handle (`Handles::typeable`), not the id.
pub(super) fn handle_of(ordinal: u64, handle: &str) -> String {
    if ordinal >= FIRST_ORDINAL {
        ordinal.to_string()
    } else {
        handle.to_string()
    }
}

/// True when the typed id prefix `p` (lowercase) starts channel `id`, read
/// either as it is stored or with its dashes removed — the form handles are
/// prefixes of, so a handle longer than eight characters still matches.
fn id_starts_with(id: &str, p: &str) -> bool {
    id.to_ascii_lowercase().starts_with(p)
        || mur_channel::handle::handle_key(id).is_some_and(|k| k.starts_with(p))
}

/// One row of the `/channels` listing.
fn channel_line(s: &persist::SessionInfo) -> String {
    let n = if s.ordinal >= FIRST_ORDINAL {
        s.ordinal.to_string()
    } else {
        NO_ORDINAL.to_string()
    };
    format!(
        "  {} · {} · {} turns · {}\n",
        n, s.handle, s.turns, s.preview
    )
}

/// Resolve what the user typed after `/channels` against the recent list.
pub(super) fn resolve<'a>(
    recent: &'a [persist::SessionInfo],
    target: &ChannelRef,
) -> Result<&'a persist::SessionInfo, ResolveErr> {
    match target {
        // The `>= FIRST_ORDINAL` guard is load-bearing, not a sanity check:
        // an unbackfilled row's `ordinal` is 0, so without it `/channels 0`
        // matches the first such row in the list.
        ChannelRef::Ordinal(n) => recent
            .iter()
            .find(|s| *n >= FIRST_ORDINAL && s.ordinal == *n)
            .ok_or(ResolveErr::NotFound),
        ChannelRef::IdPrefix(p) => {
            if p.len() < MIN_ID_PREFIX {
                return Err(ResolveErr::TooShort);
            }
            // An id typed whole names that channel. Without this `fleet-dev`
            // is ambiguous for ever once `fleet-devteam` exists: there is no
            // longer prefix to give.
            let mut whole = recent.iter().filter(|s| s.id.eq_ignore_ascii_case(p));
            if let (Some(only), None) = (whole.next(), whole.next()) {
                return Ok(only);
            }
            let hits: Vec<&persist::SessionInfo> =
                recent.iter().filter(|s| id_starts_with(&s.id, p)).collect();
            match hits.len() {
                0 => Err(ResolveErr::NotFound),
                1 => Ok(hits[0]),
                _ => Err(ResolveErr::Ambiguous(
                    hits.iter().map(|s| s.handle.clone()).collect(),
                )),
            }
        }
        // Never matches anything; exists so the user is told the word was
        // unusable instead of being shown the plain listing, which reads as
        // if the command had worked.
        ChannelRef::Malformed(_) => Err(ResolveErr::NotFound),
    }
}

/// One-line rendering of a failed lookup, for the system pane.
pub(super) fn resolve_msg(target: &ChannelRef, err: &ResolveErr) -> String {
    let what = match target {
        ChannelRef::Ordinal(n) => format!("channel {n}"),
        ChannelRef::IdPrefix(p) => format!("channel id starting {p}"),
        ChannelRef::Malformed(w) => {
            return format!("`{w}` is not a channel number or id — /channels to list");
        }
    };
    match err {
        ResolveErr::NotFound => format!("no {what} — /channels to list"),
        ResolveErr::TooShort => {
            format!("{what} is too short — give at least {MIN_ID_PREFIX} characters")
        }
        ResolveErr::Ambiguous(ids) => {
            format!("{what} matches {} — try a longer prefix", ids.join(", "))
        }
    }
}

pub(super) async fn handle_slash(app: &mut App, cmd: SlashCmd, tx: &mpsc::Sender<StreamMsg>) {
    match cmd {
        SlashCmd::Help => app.push_system(help_text()),
        SlashCmd::Quit => request_quit(app, tx),
        SlashCmd::Clear => {
            if bg_turn::refuse_when_full(app) {
                return;
            }
            // #2712: a running turn keeps running in the background and
            // finishes in its own channel. One that cannot (no channel to
            // write to) is stopped, as before, so its worker cannot write
            // into the fresh conversation. A running `!cmd` is stopped (D8):
            // otherwise its report lands in the new conversation.
            let moved = bg_turn::can_background(app)
                .then(|| bg_turn::detach_turn(app, tx).ok())
                .flatten()
                .map(|_| {
                    app.channel
                        .as_ref()
                        .map(|c| c.handle.clone())
                        .unwrap_or_default()
                });
            if moved.is_none() {
                cancel_in_flight(app, tx);
            }
            stop_shell(app, false);
            bg_turn::open_fresh(app);
            if let Some(handle) = moved {
                app.push_system(format!(
                    "conversation {handle} keeps running in the background — /channels shows it"
                ));
            }
            // Jobs are not this conversation's: they keep running, and the
            // epoch bump sends their output back where they started.
            let n = app.jobs.len();
            if n > 0 {
                let s = if n == 1 { "" } else { "s" };
                app.push_system(format!("{n} background job{s} still running — /jobs"));
            }
        }
        SlashCmd::Bg => bg_turn::background_foreground(app, tx),
        SlashCmd::Approve { id, allow } => bg_approve::dispatch(app, id, allow).await,
        SlashCmd::Jobs(None) => {
            let parked = bg_turn::parked_now(app).await;
            let now = std::time::Instant::now();
            let turns = bg_turn::list_lines(app, &parked, now);
            let text = jobs_cmd::list_text_with(app, &turns, now);
            app.push_system(text);
        }
        cmd @ (SlashCmd::Jobs(_)
        | SlashCmd::Fg(_)
        | SlashCmd::Kill(_)
        | SlashCmd::JobsMoved { .. }) => jobs_cmd::dispatch(app, cmd),
        SlashCmd::Sessions => match persist::list_recent(&app.home, &app.agent, RECENT_LIMIT) {
            Ok(list) if !list.is_empty() => {
                let mut out = String::from(
                    "recent conversations (resume the latest with `mur agent cli --resume`):\n",
                );
                for s in list {
                    out.push_str(&format!(
                        "  {} · {} turns · {}\n",
                        s.handle, s.turns, s.preview
                    ));
                }
                app.push_system(out.trim_end().to_string());
            }
            Ok(_) => app.push_system("no saved conversations yet"),
            Err(e) => app.push_system(format!("could not list sessions: {e}")),
        },
        SlashCmd::Channels { target, follow } => {
            // `--follow` never touches the current conversation: it tails
            // ANOTHER channel while this pane keeps chatting, so an in-flight
            // turn must not be cancelled for it.
            if follow {
                match target {
                    None => {
                        match app.follow.take() {
                            Some(f) => app.push_system(format!("stopped following {}", f.tag())),
                            None => app.push_system(
                                "not following anything — /channels N --follow to start",
                            ),
                        }
                        return;
                    }
                    Some(t) => {
                        // Lookup window, not the listing window: a number stays
                        // typeable after it has scrolled off the listing. Any
                        // purpose: tailing only reads, so a run is fair game.
                        let recent = match persist::list_followable(
                            &app.home,
                            &app.agent,
                            CHANNEL_LOOKUP_LIMIT,
                        ) {
                            Ok(r) => r,
                            Err(e) => {
                                app.push_system(format!("could not list channels: {e}"));
                                return;
                            }
                        };
                        match resolve(&recent, &t) {
                            Ok(s) => {
                                let (id, handle) = (s.id.clone(), s.handle.clone());
                                match app.start_follow(&id, &handle, StdInstant::now()) {
                                    Ok(()) => app.push_system(format!(
                                        "following {handle} — new events appear here; /channels --stop to stop"
                                    )),
                                    Err(e) => app.push_system(format!("could not follow: {e:#}")),
                                }
                            }
                            Err(e) => app.push_system(resolve_msg(&t, &e)),
                        }
                    }
                }
                return;
            }
            match target {
                Some(t) => {
                    // Lookup window, not the listing window; see the constant.
                    let recent =
                        match persist::list_recent(&app.home, &app.agent, CHANNEL_LOOKUP_LIMIT) {
                            Ok(r) => r,
                            Err(e) => {
                                app.push_system(format!("could not list channels: {e}"));
                                return;
                            }
                        };
                    match resolve(&recent, &t) {
                        Ok(s) => {
                            let (id, handle) = (s.id.clone(), s.handle.clone());
                            // #2712: a switch leaves the running turn going in
                            // the background. Only once the target resolved: a
                            // bad name must change nothing, not strand the turn
                            // in front's channel. Only a turn with nowhere to
                            // finish is cancelled.
                            if app.streaming {
                                if bg_turn::refuse_when_full(app) {
                                    return;
                                }
                                let moved = bg_turn::can_background(app)
                                    && bg_turn::detach_turn(app, tx).is_ok();
                                if !moved {
                                    if let Some(tid) = app.current_task_id.clone() {
                                        let _ =
                                            cancel_task(app.home.clone(), app.agent.clone(), tid)
                                                .await;
                                    }
                                    app.finish_partial();
                                }
                            }
                            stop_shell(app, false);
                            match app.switch_channel(&id) {
                                Ok(()) => {
                                    app.push_system(format!(
                                        "switched to channel {} ({} turns)",
                                        handle,
                                        app.messages
                                            .iter()
                                            .filter(|m| matches!(m.role, Role::User | Role::Agent))
                                            .count()
                                    ));
                                    let parked = parked_now(app).await;
                                    bg_turn::announce_parked(app, &parked, &id);
                                    // Read up to here: what was waiting is on screen now.
                                    mark_channel_read(app, &id);
                                    app.bg_turns.forget_ended(&id);
                                }
                                Err(e) => app.push_system(format!("could not switch channel: {e}")),
                            }
                        }
                        Err(e) => {
                            // Only "nothing switchable has that name" can mean
                            // "it is a run". A too-short or ambiguous prefix
                            // keeps its own message.
                            let run = matches!(e, ResolveErr::NotFound)
                                .then(|| follow_only_msg(&app.home, &app.agent, &t))
                                .flatten();
                            app.push_system(run.unwrap_or_else(|| resolve_msg(&t, &e)));
                        }
                    }
                }
                None => {
                    let listed = persist::list_recent(&app.home, &app.agent, RECENT_LIMIT)
                        .and_then(|c| {
                            Ok((c, persist::list_runs(&app.home, &app.agent, RECENT_LIMIT)?))
                        });
                    let parked = parked_now(app).await;
                    match listed {
                        Ok((mut conversations, runs)) => {
                            for s in &mut conversations {
                                if let Some(m) = bg_turn::marker_for(app, &parked, &s.id) {
                                    s.preview = format!("{m} {}", s.preview);
                                }
                            }
                            match listing(&conversations, &runs) {
                                Some(out) => app.push_system(out),
                                None => app.push_system("no channels yet"),
                            }
                        }
                        Err(e) => app.push_system(format!("could not list channels: {e}")),
                    }
                }
            }
        }
        SlashCmd::Card => {
            let (h, a) = (app.home.clone(), app.agent.clone());
            let res = tokio::task::spawn_blocking(move || {
                dial_method(&h, &a, "agent/card", Value::Null, DialMode::Auto)
            })
            .await;
            match res {
                Ok(Ok(card)) => app.push_system(
                    serde_json::to_string_pretty(&card).unwrap_or_else(|_| card.to_string()),
                ),
                Ok(Err(e)) => app.push_system(format!("card error: {e:#}")),
                Err(e) => app.push_system(format!("card task failed: {e}")),
            }
        }
        SlashCmd::Auto(set) => {
            app.auto_approve = set.unwrap_or(!app.auto_approve);
            if app.auto_approve {
                app.push_system(
                    "auto-approve ON — every tool call is allowed without asking (this session only; /auto off to disable)",
                );
                // A prompt may already be waiting — resolve it under the new mode.
                if app.hitl.is_some() {
                    decide_hitl_with_note(app, tx, true, true);
                }
            } else {
                // Revoke the per-tool `[a]` grants too. To the operator those
                // ARE auto-approval, so leaving them behind made "tool calls
                // ask again" a lie — and nothing else ever cleared
                // `session_tool_allow`, so a grant (including one pressed by
                // accident) was irreversible for the rest of the session.
                let mut revoked: Vec<String> = app.session_tool_allow.drain().collect();
                revoked.sort_unstable();
                if revoked.is_empty() {
                    app.push_system("auto-approve OFF — tool calls ask again");
                } else {
                    app.push_system(format!(
                        "auto-approve OFF — tool calls ask again (revoked the session allow for {})",
                        revoked.join(", ")
                    ));
                }
            }
        }
        SlashCmd::Verbose(set) => {
            app.cards_expanded = set.unwrap_or(!app.cards_expanded);
            if app.cards_expanded {
                app.push_system(
                    "verbose ON — tool cards show full args + result (Ctrl+O for the transcript any time)",
                );
            } else {
                app.push_system("verbose OFF — tool cards collapse to a one-line summary");
            }
        }
        SlashCmd::Model(arg) => {
            let reg = mur_common::model::ModelRegistry::default_path()
                .and_then(|p| mur_common::model::ModelRegistry::load_from(&p));
            let reg = match reg {
                Ok(r) => r,
                Err(e) => {
                    app.push_system(format!("model registry unavailable: {e:#}"));
                    return;
                }
            };
            let models = model_cmd::ordered_models(&reg);
            match arg {
                None => {
                    let cur = model_cmd::current_model_ref(&app.home, &app.agent);
                    app.push_system(model_cmd::render_list(&models, cur.as_deref()));
                }
                Some(a) => {
                    let Some(target) = model_cmd::resolve_pick(&models, &a) else {
                        app.push_system(format!("no such model: {a} — /model to list"));
                        return;
                    };
                    // Dual-write, profile first: this process owns the file,
                    // the sealed runtime does not (its launch chain denies the
                    // write — the profile is the operator's), so `model/set`
                    // only swaps the live client. Disk first means the pick
                    // survives a runtime that cannot switch (old build, echo
                    // agent, not running): a restart applies it.
                    if let Err(w) = model_cmd::write_model_ref(&app.home, &app.agent, &target) {
                        app.push_system(format!(
                            "model switch failed: profile write failed: {w:#}"
                        ));
                        return;
                    }
                    let (h, ag, mref) = (app.home.clone(), app.agent.clone(), target.clone());
                    let res = tokio::task::spawn_blocking(move || {
                        dial_method(
                            &h,
                            &ag,
                            "model/set",
                            serde_json::json!({ "model_ref": mref }),
                            DialMode::Auto,
                        )
                    })
                    .await;
                    match res {
                        Ok(Ok(_)) => app.push_system(format!(
                            "model → {target} (effective next turn; saved to profile)"
                        )),
                        Ok(Err(e)) => app.push_system(format!(
                            "saved {target} to profile; couldn't hot-switch ({e:#}) — restart the agent to apply"
                        )),
                        Err(e) => app.push_system(format!(
                            "saved {target} to profile; model task failed: {e} — restart the agent to apply"
                        )),
                    }
                }
            }
        }
        SlashCmd::Effort { level, save } => {
            // The levels on offer are a property of the model this agent is
            // configured with, so resolve it rather than listing the whole
            // scale. `provider:` is the wire protocol, never the vendor — the
            // raw id in `ModelEntry.model` is what the table keys on.
            let model_id = model_cmd::current_model_id(&app.home, &app.agent).unwrap_or_default();
            let levels = mur_common::llm::effort_shape(&model_id).levels();

            if levels.is_empty() {
                app.push_system(format!(
                    "{model_id} takes no reasoning effort parameter — nothing to set"
                ));
                return;
            }

            let profile_effort = model_cmd::current_effort(&app.home, &app.agent);
            let Some(raw) = level else {
                let (eff, src) = mur_common::llm::effective_effort(
                    app.session_effort,
                    profile_effort,
                    &model_id,
                );
                let offered: Vec<&str> = levels.iter().map(|e| e.as_str()).collect();
                let now = match (eff, src) {
                    (Some(e), mur_common::llm::EffortSource::SessionOverride) => {
                        format!("{} (this session)", e.as_str())
                    }
                    (Some(e), _) => format!("{} (profile)", e.as_str()),
                    (None, _) => "unset — the API default is high".to_string(),
                };
                app.push_system(format!(
                    "{model_id} accepts: {}\ncurrent: {now}\n/effort <level> for this session, --save to persist",
                    offered.join(" · ")
                ));
                return;
            };

            let want: mur_common::llm::Effort = match raw.parse() {
                Ok(e) => e,
                Err(e) => {
                    app.push_system(e.to_string());
                    return;
                }
            };
            // Report what the model will ACTUALLY use. The runtime stores what
            // was asked for and each client narrows at the wire, so a level
            // this model lacks is not an error — but saying nothing about it
            // would leave the user believing a setting that never applied.
            let (applied, _) = mur_common::llm::effective_effort(Some(want), None, &model_id);

            let (h, ag) = (app.home.clone(), app.agent.clone());
            let lvl = want.as_str();
            let res = tokio::task::spawn_blocking(move || {
                dial_method(
                    &h,
                    &ag,
                    "effort/set",
                    serde_json::json!({ "level": lvl }),
                    DialMode::Auto,
                )
            })
            .await;

            let narrowed = applied.filter(|a| *a != want);
            let suffix = match narrowed {
                Some(a) => format!(
                    " (this model has no {}; using {})",
                    want.as_str(),
                    a.as_str()
                ),
                None => String::new(),
            };
            match res {
                Ok(Ok(_)) => {
                    app.session_effort = Some(want);
                    app.push_system(format!(
                        "effort → {}{suffix} (this session, effective next turn)",
                        want.as_str()
                    ));
                }
                Ok(Err(e)) => app.push_system(format!(
                    "couldn't set effort on the running agent ({e:#}){suffix}"
                )),
                Err(e) => app.push_system(format!("effort task failed: {e}")),
            }

            if save {
                match crate::cmd::agent::cmd_effort(
                    &app.agent,
                    Some(want.as_str().to_string()),
                    false,
                ) {
                    Ok(()) => app.push_system(format!("saved {} to profile", want.as_str())),
                    Err(e) => app.push_system(format!("profile write failed: {e:#}")),
                }
            }
        }
        SlashCmd::Login(arg) => match arg {
            None => {
                run_manage(app, move |agent| {
                    Ok((login::render_status_all(&agent), None))
                })
                .await
            }
            Some(word) => match login::Provider::parse(&word) {
                None => app.push_error(format!(
                    "unknown provider {word:?} — try anthropic or chatgpt"
                )),
                Some(p) => login::dispatch_repair(app, p).await,
            },
        },
        SlashCmd::Secret { key, delete } => secret_cmd::request(app, key, delete),
        SlashCmd::Ssh(args) => super::ssh_card::command(app, &args, tx),
        // `add` pins and probes (spawns the server, waits up to the probe
        // timeout) — run it off the loop so the screen keeps repainting.
        SlashCmd::Mcp(args) if args.first().map(String::as_str) == Some("add") => {
            let label = format!(
                "probing MCP server {}",
                args.get(1).map_or("", String::as_str)
            );
            run_manage_bg(app, label, tx, move |agent| manage::run_mcp(&agent, &args))
        }
        SlashCmd::Mcp(args) => run_manage(app, move |agent| manage::run_mcp(&agent, &args)).await,
        SlashCmd::Skill(args) => {
            run_manage(app, move |agent| manage::run_skill(&agent, &args)).await
        }
        SlashCmd::Remember(args) => match memory_cmds::remember(&app.home, &app.agent, &args) {
            Ok(msg) => {
                let note = push_memory_reload(&app.home, &app.agent).await;
                app.push_system(format!("{msg}{note}"));
            }
            Err(e) => app.push_system(format!("remember failed: {e}")),
        },
        SlashCmd::Instruct(args) => match memory_cmds::instruct(&app.home, &app.agent, &args) {
            Ok(msg) => {
                let note = push_memory_reload(&app.home, &app.agent).await;
                app.push_system(format!("{msg}{note}"));
            }
            // An over-budget add is refused here, and nothing was written —
            // the error text carries the numbers and how to make room.
            Err(e) => app.push_system(format!("instruct failed: {e}")),
        },
        SlashCmd::InstructEdit(args) => {
            match memory_cmds::instruct_edit(&app.home, &app.agent, &args) {
                Ok(outcome) => settle_memory_outcome(app, outcome, "instruct-edit").await,
                Err(e) => app.push_system(format!("instruct-edit failed: {e}")),
            }
        }
        SlashCmd::Pin(target) => match memory_cmds::pin(&app.home, &app.agent, target.as_deref()) {
            Ok(msg) => {
                let note = push_memory_reload(&app.home, &app.agent).await;
                app.push_system(format!("{msg}{note}"));
            }
            Err(e) => app.push_system(format!("pin failed: {e}")),
        },
        SlashCmd::Unpin(target) => {
            match memory_cmds::unpin(&app.home, &app.agent, target.as_deref()) {
                Ok(outcome) => settle_memory_outcome(app, outcome, "unpin").await,
                Err(e) => app.push_system(format!("unpin failed: {e}")),
            }
        }
        SlashCmd::Memories => app.push_system(memory_cmds::memories(&app.home, &app.agent)),
        SlashCmd::Forget(target) => {
            match memory_cmds::forget(&app.home, &app.agent, target.as_deref()) {
                Ok(outcome) => settle_memory_outcome(app, outcome, "forget").await,
                Err(e) => app.push_system(format!("forget failed: {e}")),
            }
        }
        SlashCmd::Skin(name_opt) => skin_cmd::handle(app, name_opt.as_deref()),
        SlashCmd::Panel(args) => panel::handle_panel_command(app, &args),
        SlashCmd::Browser(args) => browser_cmd::handle(app, args, tx).await,
        SlashCmd::Open => {
            let items = crate::open_items::collect(&app.home);
            let (visible, muted) = crate::open_items::partition(items, &app.muted_origins());
            let (visible, stale) = crate::open_items::split_stale(visible, chrono::Utc::now());
            app.open_items_fp = Some(crate::open_items::fingerprint(&visible));
            app.push_system(
                crate::open_items::render(&visible, &muted, stale.len())
                    .trim()
                    .to_string(),
            );
        }
        SlashCmd::DeepResearch(args) => deep_research::handle(app, &args, tx).await,
        SlashCmd::Search(args) => search::handle(app, &args, tx).await,
        SlashCmd::Monitor(args) => monitor::handle(app, &args, tx).await,
        SlashCmd::Review(raw) => super::review::handle(app, &raw, tx).await,
        // Bare `/`: warn and put it back so the user can finish the command.
        SlashCmd::Unknown(c) if c.is_empty() => {
            app.set_input("/");
            app.push_warn(super::app::BARE_SLASH_HINT);
        }
        SlashCmd::Unknown(c) => app.push_system(format!("unknown command: /{c} — try /help")),
    }
}

/// Run a blocking profile-management closure off the event loop and render
/// its outcome as a system note.
pub(super) async fn run_manage<F>(app: &mut App, f: F)
where
    F: FnOnce(String) -> Result<manage::Managed> + Send + 'static,
{
    let agent = app.agent.clone();
    let res = match tokio::task::spawn_blocking(move || f(agent)).await {
        Ok(r) => r.map_err(|e| format!("error: {e:#}")),
        Err(e) => Err(format!("task failed: {e}")),
    };
    apply_managed(app, res);
}

/// Like [`run_manage`], but for ops slow enough to stall the screen (#1921):
/// the MCP install probe spawns a server and waits up to its timeout. The
/// event loop awaits slash handlers inside its `select!`, so awaiting the
/// probe there freezes every repaint. Instead the work runs detached, the
/// status bar shows `label` with a spinner and elapsed time, and the outcome
/// comes back as [`StreamMsg::ManageDone`].
pub(super) fn run_manage_bg<F>(app: &mut App, label: String, tx: &mpsc::Sender<StreamMsg>, f: F)
where
    F: FnOnce(String) -> Result<manage::Managed> + Send + 'static,
{
    if let Some((busy, _)) = &app.manage_busy {
        app.push_system(format!("still busy: {busy} — wait for it to finish"));
        return;
    }
    app.manage_busy = Some((label, std::time::Instant::now()));
    let agent = app.agent.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let res = match tokio::task::spawn_blocking(move || f(agent)).await {
            Ok(r) => r.map_err(|e| format!("error: {e:#}")),
            Err(e) => Err(format!("task failed: {e}")),
        };
        let _ = tx.send(StreamMsg::ManageDone(res)).await;
    });
}

/// Render a manage op's outcome: the text as a system note, the chip offered.
pub(super) fn apply_managed(app: &mut App, res: std::result::Result<manage::Managed, String>) {
    match res {
        Ok((text, chip)) => {
            app.push_system(text);
            // Every `manage::*` op rewrites the agent profile, and `app.skills`
            // is otherwise read from disk exactly once at startup (`term.rs`).
            // Without this reload, a mid-session `/skill add` or `/browser
            // --add` succeeds on disk while the same session's guards and
            // completion menu still see the pre-add set — the "browser skill
            // not attached — run /browser --add first" loop.
            app.skills = complete::load_agent_skills(&app.agent);
            if let Some(p) = chip {
                proposal::offer(app, p);
            }
        }
        Err(e) => app.push_error(e),
    }
}

/// Replay the current turn's `message/send` after a dial failure, under a
/// fresh client task id: the runtime keys tasks by it, and the old id may be
/// half-registered on the peer that just died.
pub(super) fn retry_send(app: &mut App, mut params: Value, tx: &mpsc::Sender<StreamMsg>) {
    let task_id = uuid::Uuid::now_v7().to_string();
    // Same text under a new id: the turn's origin moves with it.
    if let Some(old) = params["task_id"].as_str() {
        app.reviewer.rekey(old, &task_id);
    }
    params["task_id"] = Value::String(task_id.clone());
    app.current_task_id = Some(task_id.clone());
    app.inflight_params = Some(params.clone());
    spawn_stream(
        app.home.clone(),
        app.agent.clone(),
        params,
        task_id,
        tx.clone(),
    );
}

/// Show a memory command's result, asking first when it wants confirmation.
///
/// One settle point for `/forget`, `/unpin`, and `/instruct-edit` (plan §7 and
/// §9): each may either be finished already or be owed an explicit yes/no, and
/// routing all three through here keeps "did we ask?" from being decided three
/// times. `Done` also pushes the memory-reload dial, since the set on disk
/// changed; `Confirm` deliberately does not — nothing has been written yet.
async fn settle_memory_outcome(app: &mut App, outcome: memory_cmds::MemoryOutcome, label: &str) {
    match outcome {
        memory_cmds::MemoryOutcome::Done(msg) => {
            let note = push_memory_reload(&app.home, &app.agent).await;
            app.push_system(format!("{msg}{note}"));
        }
        memory_cmds::MemoryOutcome::Confirm { prompt, pending } => {
            // The answer arrives as the next submitted line. Anything that is
            // not an explicit yes cancels: a permanent instruction the user
            // deliberately asked for must not fall to a reflex Enter.
            app.pending_memory_confirm = Some(pending);
            app.push_system(format!(
                "{prompt}\n\n[{label}] type `yes` to confirm — anything else cancels."
            ));
        }
    }
}

/// Resolve a pending memory confirmation with the user's typed answer.
///
/// Only an explicit `yes`/`y` proceeds — everything else cancels and says so,
/// because the silent outcome of a misunderstood prompt must be the
/// non-destructive one. A no-op when nothing is pending.
pub(super) async fn resolve_memory_confirm(app: &mut App, line: &str) {
    let Some(pending) = app.pending_memory_confirm.take() else {
        return;
    };
    let answer = line.trim().to_lowercase();
    if answer == "yes" || answer == "y" {
        match memory_cmds::apply_pending(&app.home, &app.agent, &pending) {
            Ok(msg) => {
                let note = push_memory_reload(&app.home, &app.agent).await;
                app.push_system(format!("{msg}{note}"));
            }
            Err(e) => app.push_system(format!("failed: {e}")),
        }
    } else {
        app.push_system(format!("cancelled — '{}' is unchanged.", pending.name));
    }
}
/// The `/channels` listing and the refusal for a run. New code kept out of
/// this file for the 800-line rule.
mod channel_listing;
pub(in crate::cmd::agent::cli) use channel_listing::{follow_only_msg, listing};

#[cfg(test)]
mod resolve_tests;

#[cfg(test)]
mod run_listing_tests;

#[cfg(test)]
mod handle_tests;

/// The lookup window is wider than the listing window. A number is promised to
/// stay typeable "across sessions"; it must not quietly stop working because
/// ten newer conversations pushed it off the listing.
#[cfg(test)]
mod lookup_window_tests;

use bg_turn::parked_now;

/// #2712: the persisted read position ("done but unread" survives a restart):
/// opening a channel reads it to its end. Best effort; the index is a view.
fn mark_channel_read(app: &App, channel_id: &str) {
    if let Ok(svc) = mur_channel::ChannelService::open(&app.home)
        && let Ok(evs) = svc.load_events(channel_id)
        && let Some(last) = evs.last()
    {
        let _ = svc.mark_read(channel_id, last.seq);
    }
}
