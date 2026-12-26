//! What `/channels` prints: the conversations a pane can switch to, the runs
//! it can only follow, and the refusal when a run is named without `--follow`.

use super::{
    App, CHANNEL_LOOKUP_LIMIT, ChannelRef, FIRST_ORDINAL, NO_ORDINAL, channel_line, id_starts_with,
    persist, resolve,
};
use std::path::Path;

/// Whether `target` could name the channel `id` numbered `ordinal`. Narrows
/// the index before any channel is read; [`resolve`] still picks the winner.
pub(super) fn may_name(target: &ChannelRef, id: &str, ordinal: u64) -> bool {
    match target {
        ChannelRef::Ordinal(n) => ordinal == *n,
        ChannelRef::IdPrefix(p) => id_starts_with(id, p),
        ChannelRef::OrdinalOrId(n) => ordinal == *n || id_starts_with(id, &n.to_string()),
        ChannelRef::Malformed(_) => false,
    }
}

/// The conversations `target` could name, however old they are.
pub(super) fn switchable(
    app: &App,
    target: &ChannelRef,
) -> anyhow::Result<Vec<persist::SessionInfo>> {
    persist::find(
        &app.home,
        &app.agent,
        CHANNEL_LOOKUP_LIMIT,
        persist::switchable(&app.home),
        |id, n| may_name(target, id, n),
    )
}

/// [`switchable`] for `--follow`: channels of any purpose.
pub(super) fn followable(
    app: &App,
    target: &ChannelRef,
) -> anyhow::Result<Vec<persist::SessionInfo>> {
    persist::find(
        &app.home,
        &app.agent,
        CHANNEL_LOOKUP_LIMIT,
        mur_channel::purpose::has_agent,
        |id, n| may_name(target, id, n),
    )
}

/// One row of the run section of the `/channels` listing. Counts events, not
/// turns: nobody takes turns in a run.
fn run_line(s: &persist::SessionInfo) -> String {
    let n = if s.ordinal >= FIRST_ORDINAL {
        s.ordinal.to_string()
    } else {
        NO_ORDINAL.to_string()
    };
    format!(
        "  {} · {} · {} events · {}\n",
        n, s.handle, s.turns, s.preview
    )
}

/// The `/channels` listing: the conversations this pane can switch to, then
/// the runs it can only follow. `None` when there is nothing to list.
///
/// Runs get their own section rather than sharing the rows above, so the
/// header over a row always says what its number does: `/channels N` on a run
/// is refused (#2515), `/channels N --follow` is not, and the number has to be
/// readable somewhere for that second form to be usable.
pub(in crate::cmd::agent::cli) fn listing(
    conversations: &[persist::SessionInfo],
    runs: &[persist::SessionInfo],
) -> Option<String> {
    if conversations.is_empty() && runs.is_empty() {
        return None;
    }
    let mut out = String::new();
    if !conversations.is_empty() {
        out.push_str("channels (/channels N or id-prefix to switch · add --follow to tail):\n");
        for s in conversations {
            out.push_str(&channel_line(s));
        }
    }
    if !runs.is_empty() {
        out.push_str("runs (follow only — /channels N --follow):\n");
        for s in runs {
            out.push_str(&run_line(s));
        }
    }
    Some(out.trim_end().to_string())
}

/// What the user typed, in a form that parses back to the same target.
fn typed(target: &ChannelRef) -> String {
    match target {
        ChannelRef::Ordinal(n) => n.to_string(),
        ChannelRef::OrdinalOrId(n) => format!("#{n}"),
        ChannelRef::IdPrefix(p) => format!("#{p}"),
        ChannelRef::Malformed(w) => w.clone(),
    }
}

/// The refusal for `/channels <target>` when `target` names a run or an
/// agent's log: say what it is and give the command that works. `None` when it
/// names neither, so the caller's ordinary "no channel" message stands.
///
/// Without this a number read off the run section answers "no channel N —
/// /channels to list", and the listing it points at shows channel N.
pub(in crate::cmd::agent::cli) fn follow_only_msg(
    home: &Path,
    agent: &str,
    target: &ChannelRef,
) -> Option<String> {
    let logs = mur_channel::agent_log::AgentLogs::read(home);
    let found = persist::find(
        home,
        agent,
        CHANNEL_LOOKUP_LIMIT,
        |ch, agent| {
            mur_channel::purpose::is_run_with(ch, agent)
                || (logs.get(&ch.id).is_some() && mur_channel::purpose::has_agent(ch, agent))
        },
        |id, n| may_name(target, id, n),
    )
    .ok()?;
    let hit = resolve(&found, target).ok()?;
    let what = match logs.get(&hit.id) {
        Some(log) => format!("an agent's {}", log.label()),
        None => "a fleet or workflow run".to_string(),
    };
    let t = typed(target);
    Some(format!(
        "{t} is {what} — follow it, a pane cannot switch to one: /channels {t} --follow"
    ))
}
