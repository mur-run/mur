//! TUI application state and the pure (non-IO) state transitions.

use std::collections::HashSet;
use std::io::IsTerminal;
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Padding};
use tui_textarea::TextArea;

use super::complete::{Candidate, CompletionState};
use super::markdown;
use super::persist::{ChannelMeta, Session, TurnRecord};
use super::step::StepState;
use super::stream::HitlRequest;
use super::theme::Theme;
use super::welcome::{MascotMode, WelcomeHead, resolve_mascot_mode};

/// Spinner frames shown while the agent is generating.
pub const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Assumed terminal width until the event loop reports the real one.
const DEFAULT_WIDTH: u16 = 80;

/// The terminal surface the TUI is currently drawing on.
///
/// `Inline` is the steady state: a small, FIXED-height inline viewport (the
/// composer + status + the currently-streaming reply's tail) sitting on the
/// main screen. Every message that finishes gets flushed straight into the
/// terminal's own native scrollback via `Terminal::insert_before` — so mouse
/// wheel scroll and text selection over history are 100% native, no app
/// mouse-capture needed. The viewport height is a compile-time constant and
/// is NEVER resized after creation: `Terminal::resize` on an Inline viewport
/// queries the terminal for its cursor position, and that query races the
/// async `EventStream` reader for the same stdin bytes and hangs under
/// nested tmux/remote terminals — fixing the height instead of resizing it
/// sidesteps that entirely.
///
/// `Fullscreen` is for heavy overlays (Ctrl+O transcript, `/mcp`/`/skill`
/// browsers) that need the whole screen: entering/leaving the alternate
/// screen is a fire-and-forget mode-set escape code, not a query, so it's
/// safe to toggle on every mode edge (see `sync_surface`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderMode {
    Inline,
    Fullscreen,
}

/// An interactive child the main loop must run with the terminal handed over.
/// Set by a slash command; taken and cleared by the loop.
///
/// `Debug` is derived and leaks nothing: the only non-trivial field is a
/// `LoginLock`, whose `std::fs::File` prints a descriptor and path, never
/// contents. A `tracing::debug!(?req)` should not be a compile error.
#[derive(Debug)]
pub struct HandoverRequest {
    /// Non-interactive commands to run, in order, in the same suspension and
    /// immediately before `argv`. Their exit status is deliberately ignored:
    /// the one caller is `/login`'s `claude auth logout`, which exits non-zero
    /// on a CLI that was already signed out — a state the login that follows
    /// handles perfectly well. Empty for most requests.
    pub pre: Vec<Vec<String>>,
    pub argv: Vec<String>,
    /// What to name in the before/after system messages.
    pub label: String,
    /// The success line. `None` keeps `/login`'s wording; a `!command` that
    /// needed the terminal sets its own, since "logged in" would be a lie for
    /// anything but a login.
    pub done_note: Option<String>,
    /// Held for the child's lifetime; dropped with the request.
    pub _lock: Option<crate::cmd::agent::cli::login::LoginLock>,
}

/// A foreground command the user stopped, and where it was running.
pub struct StoppedShell {
    pub cmd: String,
    pub origin: super::shell::JobOrigin,
}

/// The foreground `!cmd`, drawn in a live region under the transcript while
/// it runs. It becomes one settled Shell card in `messages` when it ends.
pub struct LiveShell {
    pub cmd: String,
    pub text: String,
    pub started: std::time::Instant,
    /// `false` for argv commands (`/deep-research`) that `Ctrl+B` must skip.
    pub detachable: bool,
}

/// All mutable TUI state.
pub struct App {
    pub home: PathBuf,
    pub agent: String,
    /// The agent's `display_name` (`MUR`), the role label on its turns.
    pub agent_label: String,
    pub messages: Vec<ChatMsg>,
    pub input: TextArea<'static>,
    pub context_task_id: Option<String>,
    pub current_task_id: Option<String>,
    /// Params of the in-flight `message/send`, kept so a dial that dies
    /// before the turn starts can be replayed once (the user's message is
    /// already persisted to the channel by then). Refreshed on each (re)send.
    pub inflight_params: Option<serde_json::Value>,
    /// `(channel_id, seq)` of the channel event the next turn answers — the
    /// user message, or a `!cmd`'s Note (S1). Sent as `context.channel_id` /
    /// `context.channel_seq` (at-mention C1). Kept across `begin_turn` so a
    /// replay still names it; cleared when the conversation changes.
    pub pending_channel: Option<(String, u64)>,
    /// True once the current turn's send has been replayed (one retry max).
    pub send_retried: bool,
    /// True once the runtime produced anything for the current turn (delta,
    /// step, or HITL event) — after that a failed dial is never replayed,
    /// since the agent may already have done side-effectful work.
    pub turn_produced_output: bool,
    /// Index of the current turn's own User bubble. `None` for a turn that
    /// has none — a `!cmd` turn, whose Shell card is its entry — so ESC
    /// never withdraws or restores an earlier turn's message (#2442).
    pub turn_bubble: Option<usize>,
    pub streaming: bool,
    pub hitl: Option<HitlRequest>,
    /// Gates that arrived while `hitl` was occupied. A P3 runtime asks once
    /// per response with N calls; the runtime awaits their answers in order
    /// against one deadline, so showing them one at a time is exact. Drained
    /// by `mod::promote_queued_hitl` whenever the slot empties.
    pub hitl_queue: std::collections::VecDeque<(String, HitlRequest)>,
    /// When the last HITL decision was resolved, for swallowing a stale
    /// decision key: if a gate auto-resolves (read lane / /auto) just as the
    /// operator presses `y`, that keystroke would otherwise land in the
    /// composer as text.
    pub hitl_resolved_at: Option<std::time::Instant>,
    /// When a card closed because another window answered it; see
    /// `hitl_elsewhere::swallows`.
    pub hitl_swapped_at: Option<std::time::Instant>,
    /// The parked call `/approve` last showed in full, and its hash. Only
    /// this one can be approved.
    pub approve_shown: Option<(String, String)>,
    /// #2770: the last request `expire_stale_hitl` retired unanswered. If the
    /// runtime's `tool/approval_extended` for it arrives after all, the
    /// request is still live there, so `extend_hitl` puts it back on screen
    /// instead of leaving the operator told "auto-denied".
    pub hitl_lapsed: Option<(String, HitlRequest)>,
    /// Which row of the approval menu is highlighted. A single stray keystroke
    /// must never hand a tool blanket approval, so the session-wide grants are
    /// not bare keys at all: they are menu rows the operator must move to and
    /// confirm with Enter. Reset to 0 (`Yes`, this call only) on every new
    /// gate, so the row under a reflex Enter is always the narrowest one.
    pub hitl_selected: usize,
    /// The gate whose session-answer limits the last frame showed whole.
    pub(super) hitl_scope_shown: Option<super::ui::ScopeShown>,
    /// The card and draft a row was last chosen for; see `hitl::HitlPick`.
    pub hitl_pick: Option<super::hitl::HitlPick>,
    /// The card whose "Enter did nothing" hint was already shown.
    pub hitl_enter_hinted: Option<String>,
    /// Who answers the gate in `hitl` (P3b-§10): the attached agent's own
    /// turn, or a review member's, whose decision goes to `review_gate`.
    pub hitl_origin: crate::cmd::fleet::review::murmur::bridge::HitlOrigin,
    /// The review half of the approval slot: reply, member, waiting gates.
    pub review_gate: super::review::ReviewGate,
    pub session: Session,
    /// Cached live-channel id + state for status bar. Refreshed after each
    /// persisted turn on resume/switch. `None` until first append.
    pub channel: Option<ChannelMeta>,
    /// Lines scrolled up from the bottom (0 = pinned to newest).
    pub scroll_back: u16,
    /// Transcript viewport height (rows), captured each render so PageUp/Down
    /// move a screenful and `scroll_back` can be clamped to the real maximum.
    pub scroll_page: u16,
    /// Transcript wrap width (columns), captured each render. A paste carries
    /// no hint of whether its newlines were typed or painted by the pane's
    /// wrap, so `paste::unwrap_soft_breaks` needs the width the transcript was
    /// wrapped AT to tell one from the other. 0 until the first render, which
    /// disables unwrapping — an unknown width must never edit a paste.
    pub wrap_width: u16,
    /// User adjustment to the chooser band height (Ctrl+↑/↓ while the
    /// chooser is open), in rows relative to the auto-computed height.
    /// Persists for the session so a preferred size sticks between turns.
    pub chooser_grow: i16,
    pub spinner: usize,
    pub should_quit: bool,
    /// Session-wide auto-approval of every tool call. ON by default: a
    /// session starts approving, `--ask` or `/auto off` makes it ask first.
    /// Never persisted — the next `mur agent cli` starts from the default
    /// again, not from where this one left off.
    pub auto_approve: bool,
    /// Tools the user marked "always allow" for THIS session via the HITL
    /// modal's `[a]` key. Same lifetime rules as `auto_approve`.
    pub session_tool_allow: HashSet<String>,
    /// The `mur pty` terminals this window saw being opened.
    pub terminals: mur_common::pty_session::terminals::Terminals,
    /// Set once we've warned the user that session writes are failing, so the
    /// warning isn't repeated every turn.
    persist_warned: bool,
    /// Keeps `test_fixture`'s home alive for the app's lifetime, so session
    /// writes land (and are signed) instead of failing on a vanished dir.
    #[cfg(test)]
    _test_home: Option<tempfile::TempDir>,
    /// Set by `test_fixture_unpersisted`: turns are not written to a channel.
    #[cfg(test)]
    persist_off: bool,
    /// Panel server handle (`/panel` companion window). None only in tests;
    /// dropping it removes the session record + socket.
    pub panel: Option<super::panel::PanelHandle>,
    /// Per-session gate for forwarding agent-output deltas to the Panel.
    /// Default OFF; toggled ONLY via `/panel stream on|off` from this
    /// terminal — the Hub has no frame that can flip it (fail-closed).
    pub panel_stream: bool,
    /// Working directory captured at CLI startup; sent to the agent once per
    /// session so it knows what project the user is in.
    pub cwd: Option<PathBuf>,
    /// True after CWD has been injected into the first outgoing message this
    /// session. Reset on `/clear` or channel switch so each new session
    /// re-establishes context.
    /// Active visual skin, resolved at startup. Updated live by `/skin`.
    pub theme: &'static Theme,
    pub last_esc_at: Option<std::time::Instant>,
    pub esc_hint: bool,
    /// Forces a full ratatui repaint on the next frame after we manipulate the
    /// raw terminal outside the Terminal object (e.g. Ctrl+O scrollback dump).
    pub needs_full_redraw: bool,
    /// Current render surface — see `RenderMode`.
    pub render_mode: RenderMode,
    /// Count of leading `messages` already flushed into the terminal's native
    /// scrollback via `Terminal::insert_before` (Inline mode). Only messages
    /// at index `>= flushed_upto` are still painted in the live viewport —
    /// the newest screenful, since a message is flushed only once the live
    /// band overflows (see `ui::flush_finished`).
    pub flushed_upto: usize,
    /// Bytes of `messages[flushed_upto].text` already flushed into scrollback
    /// as complete markdown blocks while that turn was still streaming (0 when
    /// nothing of it is committed). The live band paints only what follows.
    pub flushed_bytes: usize,
    /// The exact committed prefix, so a message whose text was replaced
    /// (`finish_agent_turn` installs the authoritative reply) or dropped
    /// (`fail_turn`) can be detected — and, when the reply only re-spaced
    /// what streamed, re-located — instead of splicing a remainder onto text
    /// that never had that prefix.
    pub flushed_text: String,
    /// Bytes of that message's `thinking` already committed alongside it.
    pub flushed_thinking: usize,
    /// The committed prefix of that message ended mid-block, as raw lines
    /// (a table or fence taller than the band). Its remainder then paints
    /// raw too — rendered as markdown from mid-table it would open torn.
    pub flushed_raw: bool,
    /// True while the Ctrl+O transcript overlay is showing. The overlay
    /// stays in raw mode/alt-screen and keys route through the normal event
    /// loop (`overlay_key_action`) instead of a blocking stdin read.
    pub overlay_open: bool,
    /// Plain-text transcript rendered full-screen while `overlay_open` is
    /// true. `None` when the overlay is closed.
    pub overlay_text: Option<String>,
    /// Overlay viewport offset in lines up from the bottom (0 = newest).
    /// Separate from `scroll_back` so reading the overlay never moves the
    /// chat pane underneath it.
    pub overlay_scroll: u16,
    /// Overlay text rows, captured each render so PgUp/PgDn move a screenful.
    pub overlay_page: u16,
    /// Armed-at timestamp for the Ctrl+C two-press-to-quit confirmation when
    /// the composer is empty and idle. Mirrors `last_esc_at`.
    pub last_ctrl_c_at: Option<std::time::Instant>,
    pub ctrl_c_hint: bool,
    /// The running `!cmd`, if any, and its generation. `is_running()` is what
    /// makes Ctrl-C end the shell rather than the agent turn (D3), and what
    /// keeps the spinner ticking for a shell-only command (§3.6).
    pub shell: super::shell::ShellState,
    /// The foreground `!cmd`'s live output; `None` when nothing runs in front.
    pub live_shell: Option<LiveShell>,
    /// Commands `stop_shell` ended, by generation, so a late notice can name
    /// one and the conversation it ran in (#3081). Several can be waiting: a
    /// second stop frees the slot before the first has reported. Each entry
    /// goes when its own task reports.
    pub stopped_shells: std::collections::HashMap<u64, StoppedShell>,
    /// Background `!cmd &` jobs (cap, routing, per-channel queue).
    pub jobs: super::shell::Jobs,
    /// #2712: agent turns this session moved to the background. A view for
    /// the status line and `/channels`; the runtime owns each turn and
    /// writes its reply into its channel.
    pub bg_turns: super::bg_turn::BgTurns,
    /// Bumped by `/new` and a channel switch, so a job knows which
    /// conversation it started in.
    pub session_epoch: u64,
    /// Turns this pane has started, so a late answer can tell that one was
    /// sent since it was asked for, even when that turn is already over.
    pub turns_begun: u64,
    /// A turn was running here when the transcript was read, so its reply may
    /// be missing from it.
    pub loaded_mid_turn: bool,
    /// Armed-at for the quit confirmation while background jobs run.
    pub jobs_quit_armed_at: Option<std::time::Instant>,
    /// Title for the full-screen overlay; `None` shows "transcript".
    pub overlay_title: Option<String>,
    pub last_sent: Option<String>,
    /// #8 / proposal 3a: the user request whose tool approval auto-denied at
    /// timeout. A pre-execution timeout deny has NO side effects (the tool
    /// never ran), so replaying is safe. Holds the `last_sent` snapshot so the
    /// modal's `[r]` can one-shot re-run the request that hit the wall, instead
    /// of the old "arrived too late — re-run the request" dead end. `None`
    /// unless an expired-at-timeout deny is pending a retry; cleared once
    /// consumed by `[r]` or superseded by the next sent turn.
    pub expired_retry: Option<String>,
    /// `(mime, base64)` of an image staged for the next message — either a
    /// clipboard screenshot (Ctrl+V) or an image file the terminal pasted as a
    /// path (Cmd+V / drag-drop). Sent as an inline image part, cleared on send.
    pub pending_image: Option<(String, String)>,
    /// Mascot color/animation mode, resolved once at startup from the theme
    /// and terminal capabilities (NO_COLOR / non-TTY / TERM=dumb → static).
    pub mascot_mode: MascotMode,
    /// Where the welcome banner is: the head of the live band, on the
    /// composer, until the band overflows (#2358). See `WelcomeHead`.
    pub welcome_head: WelcomeHead,
    /// True while the terminal is focused. Driven by crossterm focus events;
    /// used to suppress notifications while the user is watching.
    pub focused: bool,
    /// False from a `--resume` until the user does something here or the
    /// terminal reports focus: `focused` is only assumed at startup, and a
    /// pane opened in the background must not count as read.
    pub attended: bool,
    /// Wall-clock instant when the current agent turn began (set in
    /// `begin_user_turn`, cleared in `finish_agent_turn` / `fail_turn`).
    pub turn_started: Option<std::time::Instant>,
    /// The current turn has not started: it waits for an earlier turn in this
    /// conversation. Only meaningful while `streaming`.
    pub turn_queued: bool,
    /// Fingerprint of the open-item set the user was last told about, so the
    /// end-of-turn notice fires on change rather than on every turn.
    pub open_items_fp: Option<u64>,
    /// Cumulative token counts for this session (all turns combined).
    pub session_in: u64,
    pub session_out: u64,
    /// Token counts for the most recent completed turn.
    pub turn_in: u64,
    pub turn_out: u64,
    /// This window's own `/model` and `/effort`, plus the session id the
    /// runtime keys them by. Kept apart from the profile so the menus can
    /// report WHICH one is in force, and so another window of the same agent
    /// never sees them.
    pub choice: super::session_choice::SessionChoice,
    /// Last-known context fill from the runtime's `Task.usage.context_tokens`.
    pub ctx_tokens: u64,
    /// Pricing for the model that answered the LAST turn — not necessarily the
    /// one this agent is configured with, because the runtime's fallback chain
    /// substitutes another when a candidate is unreachable, out of credit, or
    /// serving a retired model id. Re-resolved per turn from `usage.model_ref`.
    pub pricing: super::footer::Pricing,
    /// Metered spend accrued turn by turn, each at the rates of the model that
    /// answered it. `None` until a billed, priced turn lands.
    pub session_spent_usd: Option<f64>,
    /// Models whose tokens `session_spent_usd` counted at the dearest-rate
    /// fallback; non-empty marks the footer figure as an upper estimate.
    pub session_guessed: Vec<String>,
    /// Every registry entry's pricing, so a substitution can be re-priced
    /// without touching disk mid-turn. `None` in tests and in plain mode.
    pub pricing_book: Option<super::PricingBook>,
    /// Registry key of the model that answered the previous turn, configured
    /// or not; cleared when a turn's model cannot be resolved. Drives the
    /// substitution notice: it is announced only when the answering model
    /// changes, so a long session does not repeat itself every turn
    /// (`turn_price::fallback_notice_once`).
    pub answered_key: Option<String>,
    /// Set to `true` when `StepStarted` fires this turn; used by the footer
    /// to distinguish "pure chat" from "agentic" turns.
    pub saw_step_this_turn: bool,
    /// A tool was *approved* this turn (any runtime). Paired with
    /// `saw_step_this_turn` to detect an old runtime that ran a tool but
    /// streamed no step events.
    ///
    /// Set at the decision, not at the request: a denied call never executes,
    /// so a missing step stream says nothing about the runtime's age. Setting
    /// it on arrival made every deny print "this agent ran a tool without
    /// streaming step detail" about a tool that did not run (#940).
    pub saw_hitl_this_turn: bool,
    /// The "restart for step view" hint has been shown once this session.
    pub step_hint_shown: bool,
    /// Optional per-session cost ceiling in USD (`--budget-usd`). `None` = no
    /// limit. Task 2 gates new turns when `session_cost() >= budget_usd`.
    pub budget_usd: Option<f64>,
    /// Auto-approve read-only bash commands for this session. ON by default
    /// (`--no-auto-reads` opts out). The classifier is conservative (fail-safe
    /// false on anything uncertain). Every auto-approval is tagged on the step
    /// card.
    pub auto_reads: bool,
    /// When true, tool-call step cards render fully (args + result) instead of
    /// the default one-line collapsed summary. Toggled with `/verbose`.
    pub cards_expanded: bool,
    /// Terminal width in columns, refreshed once per event-loop pass. Anything
    /// that has to fit on one row — the composer hint, the status line, a tool
    /// card's arg hint — sizes itself against this instead of a fixed column
    /// count that clipped mid-word on a wide terminal and overflowed a narrow
    /// one. 80 until the first refresh.
    pub width: u16,
    /// Live completion menu (slash commands / agent skills). `None` = closed.
    /// Derived from the input text — recomputed on every edit by `mod.rs`.
    pub completion: Option<CompletionState>,
    /// This agent's skills as menu candidates, loaded once at startup.
    pub skills: Vec<Candidate>,
    /// Argument lists for the completion menu — effort levels, registry
    /// models, secret KEYs, note names. Rebuilt after every slash command;
    /// `compute` is pure, so this is where that I/O lives.
    pub menu_ctx: super::complete::MenuContext,
    /// Executable names on `$PATH` for `!` completion. `None` until the first
    /// `!` completion asks; scanned once per session after that.
    pub path_bins: Option<Vec<String>>,
    /// Replies captured from a `suggest_replies` tool call this turn, revealed
    /// after the turn finishes (see `reveal_suggestions`).
    pub pending_suggestions: Vec<super::suggest::Suggestion>,
    /// Whether this turn's deferred options were already listed in the
    /// transcript, so the fallback line is printed once per turn (#2260).
    pub suggestions_deferred_noted: bool,
    /// Egress-denial chips state for this session (#1907).
    pub egress_chips: super::egress_denied::EgressChips,
    /// HITL reviewer state: turn origins and the trusted copy of what the
    /// user typed. Disabled unless the TUI entry enables it (spec §5.1a).
    pub reviewer: super::reviewer::ReviewerSession,
    /// The agent's current `propose` chip (see `cli/proposal.rs`), or the
    /// single `suggest_replies` ghost — a ghost is an insert-only chip
    /// (`ProposalKind::Reply`) rendered as placeholder text. Its own field,
    /// not part of `completion`: the overlay's Enter sends a leaf.
    pub proposal: Option<mur_common::proposal::Proposal>,
    /// The code-nav setup tip was already considered this session
    /// (`code_nav_tip.rs`): shown once, or the agent is already set up.
    pub code_nav_tip_shown: bool,
    /// A background manage op (`run_manage_bg`, #1921): its status label and
    /// start time. Keeps the spinner ticking and the status bar honest.
    pub manage_busy: Option<(String, std::time::Instant)>,
    /// When the current real chip auto-dismisses. `None` while the countdown
    /// has not started (no chip, a ghost, or a turn still streaming); armed
    /// and swept by `proposal::tick`.
    pub proposal_deadline: Option<std::time::Instant>,
    /// The user pinned the chip (`Ctrl+K`): no countdown until unpinned or
    /// replaced.
    pub proposal_pinned: bool,
    /// Set when the visible transcript no longer matches the conversation
    /// (/clear, /channels switch): the event loop wipes screen + scrollback
    /// and re-anchors a fresh viewport before the next draw.
    pub wants_screen_wipe: bool,
    /// A channel being live-tailed (`/channels N --follow`) — someone else's
    /// conversation, not this pane's. `None` = not following.
    pub follow: Option<super::follow::Follow>,
    /// Sent-message history for shell-style ↑/↓ recall in the composer.
    pub sent_history: Vec<String>,
    /// Current position while browsing `sent_history` (None = not browsing).
    pub hist_idx: Option<usize>,
    /// Draft stashed when browsing starts; restored on ↓ past the newest.
    pub hist_stash: String,
    /// The stashed draft held agent text when it was stashed.
    hist_stash_tainted: bool,
    /// Input-driven suggestions (spec §3.5): last input text observed by the
    /// debounce, last snapshot actually sent, and the pending deadline.
    pub panel_input_seen: String,
    pub panel_input_sent: String,
    pub panel_input_deadline: Option<std::time::Instant>,
    /// Fleet rail, when `--fleet` is on. `None` for an ordinary murmur.
    pub fleet: Option<super::fleet_rail::FleetRail>,
    /// `step_id` of an in-flight `fleet_run` tool step that auto-armed the
    /// rail/follow, so its `StepCompleted` can close them out. `None` when no
    /// delegated fleet run is executing.
    pub auto_fleet_step: Option<String>,
    /// Set by a slash command (`/login`'s escalating repair) that needs the
    /// real terminal for an interactive child, e.g. `claude auth login`. The
    /// main loop takes and clears this — `handle_slash` has no access to
    /// `terminal`/`events` to run the handover itself.
    pub pending_handover: Option<HandoverRequest>,
    /// A `/secret KEY` waiting for the main loop to read its value with the
    /// terminal handed over. Never holds the value itself.
    pub pending_secret_prompt: Option<String>,
    /// A `/secret KEY --delete` waiting to be carried out.
    pub pending_secret_delete: Option<String>,
    /// The `/ssh` card, its background work, and the streamed call.
    pub ssh: super::ssh_card::SshSlot,
    /// The browser request card, its background work, and the streamed call.
    pub browser: super::browser_card::BrowserSlot,
    /// A destructive memory operation waiting for a typed yes/no.
    ///
    /// Delete and demote of a **permanent instruction**, and an edit that
    /// deliberately overflows the budget, all require explicit confirmation
    /// (plan §7). Held as data rather than driven from the key handler so the
    /// decision logic stays in `memory_cmds` and testable: `submit` consumes
    /// the next typed line as the answer, and anything that is not an explicit
    /// yes cancels — a reflex Enter must never destroy an instruction the user
    /// deliberately asked to keep.
    pub pending_memory_confirm: Option<super::memory_cmds::PendingMemoryOp>,
    /// Registered monitor count, including healthy `sleeping` monitors, as of
    /// the last refresh — never computed during render.
    pub monitor_total: usize,
    /// Count of registered monitors with a live condition, as of the last
    /// refresh — never computed during render.
    pub monitor_conditions: usize,
    /// When monitor counts were last refreshed; `None` before the first
    /// refresh, so it always runs once per session.
    pub last_monitor_refresh: Option<std::time::Instant>,
    /// Result set of the most recent `/search`, so `/search --expand <id>` can
    /// show a full chunk without re-running the query. Replaced by each new
    /// search; never consulted for anything but expansion.
    pub search_snapshot: Option<super::search::SearchSnapshot>,
    /// The attached `/review` session, if any (spec §3.4). `None` = detached.
    pub review: Option<super::review::ReviewSession>,
}

impl App {
    pub fn new(home: PathBuf, agent: String, session: Session, theme: &'static Theme) -> Self {
        Self {
            agent_label: session::agent_label(&home, &agent),
            home,
            agent,
            messages: Vec::new(),
            input: new_input(theme),
            context_task_id: None,
            current_task_id: None,
            inflight_params: None,
            send_retried: false,
            turn_produced_output: false,
            turn_bubble: None,
            streaming: false,
            hitl: None,
            hitl_queue: std::collections::VecDeque::new(),
            hitl_resolved_at: None,
            hitl_swapped_at: None,
            approve_shown: None,
            hitl_lapsed: None,
            hitl_selected: 0,
            hitl_scope_shown: None,
            hitl_pick: None,
            hitl_enter_hinted: None,
            hitl_origin: crate::cmd::fleet::review::murmur::bridge::HitlOrigin::Own,
            review_gate: Default::default(),
            session,
            channel: None,
            pending_channel: None,
            scroll_back: 0,
            scroll_page: 0,
            wrap_width: 0,
            chooser_grow: 0,
            spinner: 0,
            should_quit: false,
            auto_approve: true,
            session_tool_allow: HashSet::new(),
            terminals: Default::default(),
            persist_warned: false,
            #[cfg(test)]
            _test_home: None,
            #[cfg(test)]
            persist_off: false,
            panel: None,
            panel_stream: false,
            cwd: std::env::current_dir().ok(),
            theme,
            last_esc_at: None,
            esc_hint: false,
            needs_full_redraw: false,
            render_mode: RenderMode::Inline,
            flushed_upto: 0,
            flushed_bytes: 0,
            flushed_text: String::new(),
            flushed_thinking: 0,
            flushed_raw: false,
            overlay_open: false,
            overlay_text: None,
            overlay_scroll: 0,
            overlay_page: 0,
            last_ctrl_c_at: None,
            ctrl_c_hint: false,
            shell: Default::default(),
            live_shell: None,
            stopped_shells: Default::default(),
            jobs: Default::default(),
            bg_turns: Default::default(),
            session_epoch: 0,
            turns_begun: 0,
            loaded_mid_turn: false,
            jobs_quit_armed_at: None,
            overlay_title: None,
            last_sent: None,
            expired_retry: None,
            pending_image: None,
            // Resolve color/animation once: env + TTY don't change mid-session.
            mascot_mode: resolve_mascot_mode(theme, std::io::stdout().is_terminal()),
            welcome_head: WelcomeHead::Off,
            // Assume focused at startup; crossterm corrects it on the first
            // FocusLost. (Terminals that don't report focus stay `true` → no
            // notifications, which is the safe default.)
            focused: true,
            attended: true,
            turn_started: None,
            turn_queued: false,
            open_items_fp: None,
            session_in: 0,
            session_out: 0,
            turn_in: 0,
            turn_out: 0,
            choice: Default::default(),
            ctx_tokens: 0,
            pricing: super::footer::Pricing::default(),
            session_spent_usd: None,
            session_guessed: Vec::new(),
            pricing_book: None,
            answered_key: None,
            saw_step_this_turn: false,
            saw_hitl_this_turn: false,
            step_hint_shown: false,
            budget_usd: None,
            auto_reads: false,
            cards_expanded: false,
            width: DEFAULT_WIDTH,
            completion: None,
            skills: Vec::new(),
            menu_ctx: super::complete::MenuContext::default(),
            path_bins: None,
            pending_suggestions: Vec::new(),
            suggestions_deferred_noted: false,
            egress_chips: Default::default(),
            reviewer: Default::default(),
            proposal: None,
            code_nav_tip_shown: false,
            manage_busy: None,
            proposal_deadline: None,
            proposal_pinned: false,
            wants_screen_wipe: false,
            follow: None,
            sent_history: Vec::new(),
            hist_idx: None,
            hist_stash: String::new(),
            hist_stash_tainted: false,
            panel_input_seen: String::new(),
            panel_input_sent: String::new(),
            panel_input_deadline: None,
            fleet: None,
            auto_fleet_step: None,
            pending_handover: None,
            pending_secret_prompt: None,
            pending_secret_delete: None,
            ssh: Default::default(),
            browser: Default::default(),
            pending_memory_confirm: None,
            monitor_total: 0,
            monitor_conditions: 0,
            last_monitor_refresh: None,
            search_snapshot: None,
            review: None,
        }
    }

    /// The rail's current view, or `None` when `--fleet` is off.
    pub fn fleet_view(&self) -> Option<&super::fleet_rail::RailView> {
        self.fleet.as_ref().map(|f| f.view())
    }

    pub fn load_history(&mut self, turns: Vec<TurnRecord>) {
        let width = self.body_cols();
        let mut last_task = None;
        for t in turns {
            let role = match t.role.as_str() {
                "agent" => Role::Agent,
                "shell" => Role::Shell,
                super::persist::REFUSAL_ROLE => Role::System,
                _ => Role::User,
            };
            if role == Role::Agent {
                if let Some(id) = &t.task_id {
                    last_task = Some(id.clone());
                }
                self.messages
                    .push(ChatMsg::agent_rendered(t.text, width, self.theme));
            } else {
                if role == Role::User {
                    self.history_record(&t.text);
                }
                self.messages.push(ChatMsg::new(role, t.text));
            }
        }
        self.context_task_id = last_task;
    }

    // ── Composer input history (shell-style ↑/↓ recall) ────────────────────

    /// Record a sent message for ↑ recall. Skips blanks and immediate
    /// duplicates; always exits browsing mode.
    pub fn history_record(&mut self, text: &str) {
        if !text.trim().is_empty() && self.sent_history.last().map(String::as_str) != Some(text) {
            self.sent_history.push(text.to_string());
        }
        self.hist_idx = None;
        self.hist_stash.clear();
        self.hist_stash_tainted = false;
    }

    /// ↑ on the composer's first line: recall the previous sent message.
    /// Returns false (key not consumed) when there is no history.
    pub fn history_prev(&mut self) -> bool {
        if self.sent_history.is_empty() {
            return false;
        }
        let next = match self.hist_idx {
            None => {
                self.hist_stash = self.input_text();
                self.hist_stash_tainted = self.reviewer.composer_is_tainted();
                self.sent_history.len() - 1
            }
            Some(0) => return true, // already at oldest — swallow the key
            Some(i) => i - 1,
        };
        self.hist_idx = Some(next);
        let text = self.sent_history[next].clone();
        self.set_input(&text);
        self.reviewer.note_recalled(&text);
        true
    }

    /// ↓ on the composer's last line while browsing: newer entry, or restore
    /// the stashed draft past the newest. Returns false when not browsing.
    pub fn history_next(&mut self) -> bool {
        let Some(i) = self.hist_idx else {
            return false;
        };
        if i + 1 < self.sent_history.len() {
            self.hist_idx = Some(i + 1);
            let text = self.sent_history[i + 1].clone();
            self.set_input(&text);
            self.reviewer.note_recalled(&text);
        } else {
            self.hist_idx = None;
            let stash = std::mem::take(&mut self.hist_stash);
            self.set_input(&stash);
            if std::mem::take(&mut self.hist_stash_tainted) {
                self.reviewer.taint_composer();
            }
        }
        true
    }

    pub fn tick_spinner(&mut self) {
        self.spinner = (self.spinner + 1) % SPINNER.len();
    }
}

/// Arm/reset the InputChanged debounce when the input text changed since the
/// last observation. Called every event-loop iteration.
pub(crate) fn arm_input_debounce(app: &mut App, now: std::time::Instant) {
    let cur = app.input_text();
    if cur != app.panel_input_seen {
        app.panel_input_seen = cur;
        app.panel_input_deadline =
            Some(now + std::time::Duration::from_millis(mur_common::panel::INPUT_DEBOUNCE_MS));
    }
}

/// If the debounce deadline has passed and the text differs from the last
/// sent snapshot, consume the deadline and return the raw text to send.
pub(crate) fn take_due_input(app: &mut App, now: std::time::Instant) -> Option<String> {
    if app.panel_input_deadline.is_some_and(|d| now >= d) {
        app.panel_input_deadline = None;
        if app.panel_input_seen != app.panel_input_sent {
            app.panel_input_sent = app.panel_input_seen.clone();
            return Some(app.panel_input_sent.clone());
        }
    }
    None
}

mod composer;
mod keys;
mod msg;
mod session;
pub use session::{PreparedChannel, forget_terminal_grants};
mod slash;
mod transcript;
mod usage;
#[cfg(test)]
pub(super) use composer::enter_hint_for;
use composer::new_input;
pub(super) use composer::{COMPOSER_PAD_BELOW, INPUT_PLACEHOLDER, newline_fallback_notice};
pub(super) use keys::{
    ESC_DOUBLE_WINDOW, EscAction, OverlayKeyAction, ReviewEsc, apply_overlay_scroll, esc_action,
    overlay_key_action,
};
pub(super) use msg::{ChatMsg, Role, Severity};
pub(super) use slash::{BARE_SLASH_HINT, ChannelRef, SlashCmd, is_bare_slash, parse_slash};

#[cfg(test)]
mod tests;
