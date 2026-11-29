//! murmur `/ssh`: the SSH setup card (SSH setup spec, "murmur", slice 4).
//!
//! The card borrows the approval panel's slot in the docked band; an open
//! HITL gate always outranks it. Everything that touches the network, the
//! profile or the runtime runs off the UI thread and reports back as a
//! `StreamMsg`: the plan (one `ssh-keyscan`), and `apply_and_restart`.

mod clip;
pub mod render;
pub mod state;

use std::path::Path;

use mur_ssh_request::PendingRequest;
use mur_ssh_request::RequestHost;
use tokio::sync::mpsc;

use super::app::{App, HandoverRequest};
use super::stream::StreamMsg;
use crate::cmd::agent::ssh::setup::advisory::AdvisoryResult;
use crate::cmd::agent::ssh::setup::apply::{Finished, Restart};
use crate::cmd::agent::ssh::setup::plan::Dedicated;
use crate::cmd::agent::ssh::setup::plan::split_keys;
use crate::cmd::agent::ssh::setup::probe::AgentKey;
use crate::cmd::agent::ssh::setup::probe::System;
use crate::cmd::agent::ssh::setup::{Applied, Approval, front, pending, report};
use crate::cmd::agent::ssh::view;
use state::{CardState, KeyAction, Origin};

/// Keys arriving this soon after a card opens are dropped: the card can open
/// by itself when a streamed `ssh_request` completes, and a user still typing
/// in the composer must not tick its consent or start an edit by accident.
pub const SETTLE: std::time::Duration = std::time::Duration::from_millis(800);

/// Everything `/ssh` keeps on the App.
#[derive(Debug, Default)]
pub struct SshSlot {
    /// The open card. Shares the approval panel's slot; an open HITL gate
    /// outranks it.
    pub card: Option<Box<CardState>>,
    /// When `card` was opened, for [`SETTLE`].
    pub opened_at: Option<std::time::Instant>,
    /// A plan or apply is running off the UI thread.
    pub busy: bool,
    /// The streamed `ssh_request` call, `(step_id, args)`, until it completes.
    pub tool_step: Option<(String, serde_json::Value)>,
}

impl SshSlot {
    /// Whether a key should reach the card now, rather than be dropped.
    pub fn settled(&self) -> bool {
        self.opened_at.is_none_or(|t| t.elapsed() >= SETTLE)
    }
}

pub const USAGE: &str =
    "usage: /ssh [host[:port]] [user] — set up SSH access; bare /ssh lists pending requests";

/// What the background plan or apply sends back.
#[derive(Debug)]
pub enum CardMsg {
    Planned(Result<Box<CardState>, String>),
    /// The card rides along so it can stay open on a held restart.
    Applied {
        result: Result<Applied, String>,
        card: Box<CardState>,
        approval: Box<Approval>,
    },
    /// The dedicated key was generated (or loaded), with fresh key lists.
    Generated(Result<Generated, String>),
    /// Retry install or restart anyway, from the held step.
    Finished {
        result: Result<Finished, String>,
        card: Box<CardState>,
    },
    Advisory(AdvisoryResult),
    /// The background job panicked. `card` is the card it carried, if any,
    /// so a held step is not lost with it.
    Crashed {
        error: String,
        card: Option<Box<CardState>>,
    },
}

#[derive(Debug)]
pub struct Generated {
    key: AgentKey,
    dedicated: Dedicated,
    loaded: Vec<AgentKey>,
    unloaded: Vec<AgentKey>,
}

/// `/ssh` with its arguments.
pub fn command(app: &mut App, args: &[String], tx: &mpsc::Sender<StreamMsg>) {
    match args {
        [] => list(app, tx),
        [n] if n.parse::<usize>().is_ok() => {
            let pending: Vec<_> = open_requests(app).into_iter().map(|o| o.request).collect();
            match n
                .parse::<usize>()
                .ok()
                .and_then(|i| pending.get(i.wrapping_sub(1)))
            {
                Some(r) => open(app, Origin::Pending(r.clone()), tx),
                None => app.push_error(format!("no pending request #{n}; /ssh lists them")),
            }
        }
        [host] | [host, _] => {
            let (h, port) = split_port(host);
            let target = match RequestHost::parse(h, port) {
                Ok(t) => t,
                Err(e) => return app.push_error(format!("/ssh: {e}")),
            };
            let user = args.get(1).cloned();
            spawn_plan(app, target, user, Origin::Direct, tx);
        }
        _ => app.push_system(USAGE),
    }
}

fn split_port(s: &str) -> (&str, Option<u16>) {
    // `[v6]:port`: the brackets are what make the port unambiguous.
    if s.starts_with('[')
        && let Some((h, p)) = s.rsplit_once("]:")
    {
        return match p.parse() {
            Ok(n) => (&s[..=h.len()], Some(n)),
            Err(_) => (s, None),
        };
    }
    match s.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => match p.parse() {
            Ok(n) => (h, Some(n)),
            Err(_) => (s, None),
        },
        _ => (s, None),
    }
}

fn open_requests(app: &App) -> Vec<pending::OpenRequest> {
    pending::open_requests(&app.home, &app.agent)
}

/// Bare `/ssh`: the grants, their status, and numbered pending requests. A
/// single open request for a host with no live grant opens straight away.
fn list(app: &mut App, tx: &mpsc::Sender<StreamMsg>) {
    let open_reqs = open_requests(app);
    if let [only] = open_reqs.as_slice()
        && !only.granted
    {
        return open(app, Origin::Pending(only.request.clone()), tx);
    }
    let pending: Vec<_> = open_reqs.into_iter().map(|o| o.request).collect();
    let mut out = match crate::cmd::agent::load_profile_for_edit(&app.agent) {
        Ok((_, p)) => {
            let ssh = &p.entitlements.ssh;
            let st = crate::cmd::agent::ssh::status::status(&app.home, &app.agent, ssh);
            format!(
                "{}{}",
                view::render(&app.agent, ssh),
                view::render_status(&st)
            )
        }
        Err(e) => format!("could not read the profile: {e:#}\n"),
    };
    if pending.is_empty() {
        out.push_str("no pending requests · /ssh <host> sets one up");
    } else {
        out.push_str(&pending_list(&pending));
    }
    app.push_system(out.trim_end().to_string());
}

/// On attach: say there are pending requests, without opening a card or
/// scanning anything (the scan runs only when a card opens).
pub fn attach_notice(app: &mut App) {
    let pending: Vec<_> = open_requests(app)
        .into_iter()
        .filter(|o| !o.granted)
        .map(|o| o.request)
        .collect();
    if !pending.is_empty() {
        app.push_system(pending_list(&pending).trim_end().to_string());
    }
}

pub fn pending_list(pending: &[PendingRequest]) -> String {
    let mut s = String::from("pending requests (the agent's own words) — /ssh <N> opens one:\n");
    for (i, r) in pending.iter().enumerate() {
        s.push_str(&format!(
            "  {}. {}  “{}”\n",
            i + 1,
            r.target.canonical(),
            r.reason
        ));
    }
    s
}

pub fn open(app: &mut App, origin: Origin, tx: &mpsc::Sender<StreamMsg>) {
    let Some(r) = origin.request().cloned() else {
        return;
    };
    spawn_plan(app, r.target, r.user, origin, tx);
}

/// The streamed `ssh_request` call finished: if it left a pending request,
/// open its card with the triggering user text as the resend.
pub fn on_tool_result(app: &mut App, args: &serde_json::Value, tx: &mpsc::Sender<StreamMsg>) {
    if app.ssh.card.is_some() || app.ssh.busy {
        return;
    }
    let Some(host) = args.get("host").and_then(|v| v.as_str()) else {
        return;
    };
    let port = args
        .get("port")
        .and_then(|v| v.as_u64())
        .and_then(|p| u16::try_from(p).ok());
    let Ok(target) = RequestHost::parse(host, port) else {
        return;
    };
    let Some(r) = open_requests(app)
        .into_iter()
        .find(|o| o.request.target == target && !o.granted)
        .map(|o| o.request)
    else {
        // Already allowed (or cleared): the tool answered with the live state.
        return;
    };
    let origin = Origin::Tool {
        request: r,
        resend: app.last_sent.clone(),
    };
    open(app, origin, tx);
}

fn spawn_plan(
    app: &mut App,
    target: RequestHost,
    user: Option<String>,
    origin: Origin,
    tx: &mpsc::Sender<StreamMsg>,
) {
    if app.ssh.busy {
        return app.push_system("/ssh: still working on the last step");
    }
    app.ssh.busy = true;
    app.push_system(format!(
        "scanning {} for its host keys…",
        target.canonical()
    ));
    let (agent, home, tx) = (app.agent.clone(), app.home.clone(), tx.clone());
    tokio::spawn(async move {
        let res = tokio::task::spawn_blocking(move || build(&home, &agent, target, user, origin))
            .await
            .unwrap_or_else(|e| Err(format!("task failed: {e}")));
        let _ = tx.send(StreamMsg::SshCard(CardMsg::Planned(res))).await;
    });
}

fn build(
    home: &Path,
    agent: &str,
    target: RequestHost,
    user: Option<String>,
    origin: Origin,
) -> Result<Box<CardState>, String> {
    front::plan_for(home, agent, target, user).map(|p| Box::new(CardState::new(p, origin)))
}

/// A terminal handover just ended (the card's own `ssh-add`): re-read which
/// keys the ssh-agent holds. The card moves on to the host step only if the
/// chosen key is now loaded; a failed `ssh-add` leaves it on the key step.
pub fn after_handover(app: &mut App) {
    // Only the card's own `ssh-add` changes what the ssh-agent holds; any
    // other handover would re-run `ssh-add -L` on the UI thread for nothing.
    if let Some(card) = app.ssh.card.as_mut().filter(|c| c.loading) {
        let (loaded, unloaded) = split_keys(&System);
        card.refresh_keys(loaded, unloaded);
    }
}

/// A key while the card is open.
pub fn on_key(app: &mut App, key: crossterm::event::KeyEvent, tx: &mpsc::Sender<StreamMsg>) {
    let Some(card) = app.ssh.card.as_mut() else {
        return;
    };
    match card.on_key(key) {
        KeyAction::Nothing => {}
        KeyAction::Close => {
            app.ssh.card = None;
            app.push_system("/ssh: cancelled — nothing was changed");
        }
        KeyAction::CloseWritten { held } => {
            app.ssh.card = None;
            let note = close_written_note(&app.agent, held);
            app.push_system(note);
        }
        KeyAction::LoadKey(path) => {
            app.pending_handover = Some(HandoverRequest {
                pre: Vec::new(),
                argv: vec![
                    crate::cmd::agent::ssh::resolve::SSH_ADD_BIN.to_string(),
                    path.display().to_string(),
                ],
                label: "ssh-add".into(),
                done_note: Some("ssh-add: key loaded; the card is still open".into()),
                _lock: None,
            });
        }
        KeyAction::Approve(a) => approve(app, a, tx),
        KeyAction::Generate => generate(app, tx),
        KeyAction::RetryInstall(a) => finish(app, a, true, tx),
        KeyAction::Finish(a) => finish(app, a, false, tx),
        KeyAction::Copy(line) => {
            let note = match clip::copy(&line) {
                Ok(()) => "copied the line (OSC 52; your terminal must allow clipboard writes)",
                Err(_) => "could not write to the terminal; select the line instead",
            };
            if let Some(c) = app.ssh.card.as_mut() {
                c.note = Some(note.into());
            }
        }
        KeyAction::Advisory {
            host,
            user,
            known_hosts,
        } => advisory(app, host, user, known_hosts, tx),
    }
}

/// What the transcript says when the card closes after the write.
pub(super) fn close_written_note(agent: &str, held: bool) -> String {
    if held {
        format!(
            "/ssh: closed — the grant is written, but '{agent}' was not restarted; \
             run `mur agent restart {agent}` for it to take effect"
        )
    } else {
        "/ssh: closed — the grant is written".to_string()
    }
}

/// Run blocking `job` off the UI thread and send its message back. `keep`
/// is a copy of the card the job carries: if the job panics it comes back
/// instead of vanishing with the job.
fn spawn_job(
    app: &mut App,
    tx: &mpsc::Sender<StreamMsg>,
    keep: Option<Box<CardState>>,
    job: impl FnOnce(&Path, &str) -> CardMsg + Send + 'static,
) {
    app.ssh.busy = true;
    let (agent, home, tx) = (app.agent.clone(), app.home.clone(), tx.clone());
    tokio::spawn(async move {
        let msg = tokio::task::spawn_blocking(move || job(&home, &agent))
            .await
            .unwrap_or_else(|e| CardMsg::Crashed {
                error: format!("task failed: {e}"),
                card: keep,
            });
        let _ = tx.send(StreamMsg::SshCard(msg)).await;
    });
}

fn generate(app: &mut App, tx: &mpsc::Sender<StreamMsg>) {
    if app.ssh.busy {
        return;
    }
    if let Some(c) = app.ssh.card.as_mut() {
        c.note = Some("making the dedicated key…".into());
    }
    spawn_job(app, tx, None, |home, agent| {
        CardMsg::Generated(front::generate_for(home, agent).and_then(|key| {
            let dedicated = front::dedicated_state(home, agent)?;
            let (loaded, unloaded) = split_keys(&System);
            Ok(Generated {
                key,
                dedicated,
                loaded,
                unloaded,
            })
        }))
    });
}

/// From the held step: `retry` installs again, otherwise restart anyway.
fn finish(app: &mut App, a: Approval, retry: bool, tx: &mpsc::Sender<StreamMsg>) {
    if app.ssh.busy {
        return;
    }
    let Some(card) = app.ssh.card.take() else {
        return;
    };
    app.push_system(if retry {
        "/ssh: installing the public key again…".to_string()
    } else {
        format!("/ssh: restarting '{}' without the install…", app.agent)
    });
    let keep = Some(card.clone());
    spawn_job(app, tx, keep, move |home, agent| {
        let result = mur_exe().and_then(|exe| {
            if retry {
                front::retry_install_for(home, agent, &a, exe)
            } else {
                front::finish_for(home, agent, &a, exe)
            }
        });
        CardMsg::Finished { result, card }
    });
}

fn advisory(
    app: &mut App,
    host: RequestHost,
    user: String,
    known_hosts: String,
    tx: &mpsc::Sender<StreamMsg>,
) {
    if app.ssh.busy {
        return;
    }
    if user.is_empty() {
        if let Some(c) = app.ssh.card.as_mut() {
            c.note = Some("the advisory test needs a login user".into());
        }
        return;
    }
    app.push_system(format!(
        "/ssh: advisory test of {user}@{}…",
        host.canonical()
    ));
    spawn_job(app, tx, None, move |home, agent| {
        CardMsg::Advisory(front::advisory_test_for(
            home,
            agent,
            &host,
            &user,
            &known_hosts,
        ))
    });
}

fn approve(app: &mut App, a: Approval, tx: &mpsc::Sender<StreamMsg>) {
    let Some(card) = app.ssh.card.take() else {
        return;
    };
    app.ssh.busy = true;
    app.push_system(format!(
        "/ssh: writing the grant for {} and restarting '{}'…",
        card.plan.host.canonical(),
        app.agent
    ));
    // No copy back on a panic: the write may be half done, so the summary
    // step must not be offered again; a fresh /ssh re-reads the state.
    spawn_job(app, tx, None, move |home, agent| {
        let result = mur_exe().and_then(|exe| front::apply_for(home, agent, &a, exe));
        CardMsg::Applied {
            result,
            card,
            approval: Box::new(a),
        }
    });
}

fn mur_exe() -> Result<std::path::PathBuf, String> {
    std::env::current_exe()
        .map(super::multiplex::canonical_mur_exe)
        .map_err(|e| format!("could not locate the mur executable: {e}"))
}

/// A `CardMsg` arrived.
pub fn on_msg(app: &mut App, msg: CardMsg, tx: &mpsc::Sender<StreamMsg>) {
    app.ssh.busy = false;
    match msg {
        CardMsg::Planned(Ok(card)) => {
            app.ssh.card = Some(card);
            app.ssh.opened_at = Some(std::time::Instant::now());
        }
        CardMsg::Planned(Err(e)) => app.push_error(format!("/ssh: {e}")),
        CardMsg::Applied { result: Err(e), .. } => app.push_error(format!("/ssh: {e}")),
        CardMsg::Applied {
            result: Ok(applied),
            mut card,
            approval,
        } => {
            for l in report::lines(&app.agent, &applied) {
                app.push_system(l);
            }
            let held = applied.restart == Restart::HeldForInstall;
            let hand_back = card.origin.hand_back();
            if card.after_apply(*approval, held) {
                app.ssh.card = Some(card);
            }
            if applied.restart == Restart::Restarted {
                hand_back_to_agent(app, hand_back, tx);
            }
        }
        CardMsg::Generated(Ok(g)) => match app.ssh.card.as_mut() {
            Some(c) => c.generated(g.dedicated, g.loaded, g.unloaded, &g.key.fingerprint),
            None => app.push_system(format!(
                "/ssh: dedicated key {} is ready; reopen /ssh to use it",
                g.key.fingerprint
            )),
        },
        CardMsg::Generated(Err(e)) => match app.ssh.card.as_mut() {
            Some(c) => c.note = Some(e),
            None => app.push_error(format!("/ssh: {e}")),
        },
        CardMsg::Finished {
            result: Err(e),
            card,
        } => {
            app.push_error(format!("/ssh: {e}"));
            app.ssh.card = Some(card);
        }
        CardMsg::Finished {
            result: Ok(f),
            card,
        } => {
            for l in report::finish_lines(&app.agent, &f) {
                app.push_system(l);
            }
            match f.restart {
                // The install failed again: the card stays on the held step.
                Restart::HeldForInstall => app.ssh.card = Some(card),
                Restart::Restarted => hand_back_to_agent(app, card.origin.hand_back(), tx),
                _ => {}
            }
        }
        CardMsg::Crashed { error, card } => {
            app.push_error(format!("/ssh: {error}"));
            if card.is_some() {
                app.ssh.card = card;
            }
        }
        CardMsg::Advisory(r) => {
            let text = r.text();
            match app.ssh.card.as_mut() {
                Some(c) => c.note = Some(text),
                None => app.push_system(format!("/ssh: {text}")),
            }
        }
    }
}

/// Spec "Error handling": only a runtime that came up gets the hand-back;
/// the report lines already said why otherwise.
fn hand_back_to_agent(
    app: &mut App,
    hand_back: Option<(String, super::reviewer::TurnOrigin)>,
    tx: &mpsc::Sender<StreamMsg>,
) {
    if let Some((text, mut origin)) = hand_back {
        // The resend is `last_sent`; it is the user's only if that send was.
        if origin == super::reviewer::TurnOrigin::Keystroke {
            origin = app.reviewer.recalled_origin(&text);
        }
        // The restart ended any turn still in flight.
        if app.streaming {
            app.drop_dead_turn();
        }
        super::turn::start_turn(app, text, origin, tx);
    }
}

#[cfg(test)]
mod dedicated_tests;
#[cfg(test)]
mod tests;
