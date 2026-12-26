//! Cost, budget and usage accounting on `App`, moved out of `app/mod.rs` for
//! CLAUDE.md §4's 800-line rule.

use super::*;

impl App {
    /// Estimated metered spend this session in USD, or `None` when no turn so
    /// far was both billed per token and priced. Gates new turns against
    /// `budget_usd`. Fail-open: `None` means "nothing to count, allow the turn".
    ///
    /// Accrued per turn rather than derived from the session's token totals:
    /// the answering model can change turn to turn (fallback), and pricing the
    /// whole session at the latest model's rates let one subscription turn
    /// erase every metered dollar already spent from the cap (#2609 review).
    pub fn session_cost(&self) -> Option<f64> {
        self.session_spent_usd
    }

    /// True when a USD cap is set and the estimated session spend has reached
    /// it. Fails OPEN: an unpriced model (`session_cost() == None`) never blocks.
    pub fn over_budget(&self) -> bool {
        match (self.budget_usd, self.session_cost()) {
            (Some(cap), Some(spent)) => spent >= cap,
            _ => false,
        }
    }

    /// Refresh `monitor_conditions` from the monitor store, at most once per
    /// `MONITOR_REFRESH_SECS` — opening SQLite on every frame would be a
    /// per-keystroke file open. Uses `open_existing`, not `open`: a home
    /// that has never run `mur monitor` has no `monitors.db`, and this timer
    /// runs for the life of every murmur session whether or not the feature
    /// has ever been touched — the footer must not be the thing that
    /// materialises the database for a user who never asked for one. A
    /// missing store, or one that fails to open, leaves the previous count:
    /// the footer is not a diagnostic surface.
    pub fn refresh_monitor_counts(&mut self, now: std::time::Instant) {
        if let Some(last) = self.last_monitor_refresh
            && now.duration_since(last)
                < std::time::Duration::from_secs(super::super::footer::MONITOR_REFRESH_SECS)
        {
            return;
        }
        self.last_monitor_refresh = Some(now);
        let Ok(Some(store)) = mur_monitor::store::MonitorStore::open_existing(&self.home) else {
            return;
        };
        let Ok(rows) = store.list(&mur_monitor::store::ListFilter::default()) else {
            return;
        };
        self.monitor_total = rows.len();
        self.monitor_conditions = super::super::footer::conditions(&rows);
    }

    /// The in-flight agent bubble, if any. Searched from the back instead of
    /// only checking `last()`: a system note pushed mid-turn (HITL "approved
    /// `tool`", a hint, a warning) lands AFTER the streaming bubble, and the
    /// turn's deltas/finish must still find their message (see #6: approving a
    /// tool call used to lose the whole reply).
    pub(super) fn streaming_agent_mut(&mut self) -> Option<&mut ChatMsg> {
        self.messages
            .iter_mut()
            .rev()
            .find(|m| m.role == Role::Agent && m.streaming)
    }

    /// `seq` of the event the turn in front answers, from the request that was
    /// sent. Not `pending_channel`: a `!cmd` ending mid-turn re-points that.
    pub fn answered_seq(&self) -> Option<u64> {
        let ctx = self.inflight_params.as_ref()?.get("context")?;
        let here = self.channel.as_ref()?.id.as_str();
        if ctx.get("channel_id")?.as_str()? != here {
            return None;
        }
        ctx.get("channel_seq")?.as_u64()
    }

    /// Append a turn to the session log, surfacing a write failure once.
    /// `suggested` carries the quick-reply options offered this turn (agent
    /// turns only) so they persist with the reply (#716).
    ///
    /// Returns the written event's seq, or `None` when the append failed. A
    /// user turn that gets `None` is not sent (at-mention C1).
    pub(super) fn persist_turn(
        &mut self,
        role: &str,
        text: &str,
        task_id: Option<&str>,
        suggested: &[super::super::suggest::Suggestion],
    ) -> Option<u64> {
        self.persist_reply(role, text, task_id, suggested, false)
    }

    /// [`Self::persist_turn`], saying whether the model declined the turn.
    pub(super) fn persist_reply(
        &mut self,
        role: &str,
        text: &str,
        task_id: Option<&str>,
        suggested: &[super::super::suggest::Suggestion],
        declined: bool,
    ) -> Option<u64> {
        #[cfg(test)]
        if self.persist_off {
            return Some(0);
        }
        let reply_to_seq = if role == "agent" {
            self.answered_seq()
        } else {
            None
        };
        let extras = super::super::persist::AppendExtras {
            task_id,
            suggested,
            reply_to_seq,
            declined,
            ..Default::default()
        };
        match self.session.append_keyed(role, text, extras) {
            Ok(seq) => {
                self.channel = self.session.current();
                self.warn_unsealed();
                Some(seq)
            }
            Err(e) => {
                if !self.persist_warned {
                    self.persist_warned = true;
                    self.push_system(format!("warning: session is not being saved: {e}"));
                }
                None
            }
        }
    }

    /// Say, once per session, that a write landed but could not be sealed.
    pub fn warn_unsealed(&mut self) {
        if let Some(why) = self.session.take_unsealed() {
            self.push_warn(format!(
                "messages are saved, but this conversation could not be sealed: {why}"
            ));
        }
    }

    /// Re-read live channel meta into the status-bar cache.
    pub fn refresh_channel(&mut self) {
        self.channel = self.session.current();
    }

    /// Current input text (joined multiline).
    /// The `$PATH` executable list, scanned on first use.
    pub fn path_bins(&mut self) -> &[String] {
        self.path_bins
            .get_or_insert_with(super::super::shell_complete::scan_path_bins)
            .as_slice()
    }

    /// The session half of what the settings menus mark as in force.
    pub fn current_values(&self) -> super::super::complete::Current {
        super::super::complete::Current {
            session_effort: self.choice.effort,
            session_model: self.choice.model_ref.clone(),
            auto: self.auto_approve,
            verbose: self.cards_expanded,
            skin: super::super::theme::skin_name(self.theme),
            active_channel: self
                .channel
                .as_ref()
                .map(|c| super::super::slash_cmds::handle_of(c.ordinal, &c.handle)),
            following: self.follow.as_ref().map(|f| f.tag()),
            open_findings: super::super::review::open_findings(self),
        }
    }

    pub fn input_text(&self) -> String {
        self.input.lines().join("\n")
    }

    pub fn clear_input(&mut self) {
        self.input = new_input(self.theme);
    }

    /// Ingest a `Task.usage` JSON object: update per-turn and session counters
    /// and refresh `ctx_tokens` if the runtime emitted `context_tokens`.
    pub fn apply_usage(&mut self, usage: &serde_json::Value) {
        let u = super::super::footer::parse_usage(usage);
        self.turn_in = u.input;
        self.turn_out = u.output;
        self.session_in += u.input;
        self.session_out += u.output;
        if let Some(c) = super::super::footer::context_tokens(usage) {
            self.ctx_tokens = c;
        }
        // The runtime reports which model actually answered. Despite the field
        // name this is the provider's model NAME (`LlmResponse.model`), not a
        // registry key — the runtime writes `resp.model` into it.
        //
        // This arrived on every turn and was thrown away here, while the footer
        // priced the session from the configured `model_ref` looked up once at
        // startup. So whenever the fallback chain substituted a model, the
        // `$x est` figure was computed at the wrong rates and nothing said so.
        if let Some(answered) = usage.get("model_ref").and_then(|v| v.as_str()) {
            self.apply_answering_model(answered);
        }
        // A turn is many calls and routing or fallback can answer each with a
        // different model, so `model_ref` (the LAST call's model) cannot price
        // the turn's totals: a metered run ending on a subscription fallback
        // would count as $0 (qa review C1). Price each `by_model` share at its
        // own model; older runtimes without the split fall back to `model_ref`.
        // An unbilled turn adds nothing and erases nothing.
        let priced = super::super::turn_price::price_turn(
            &self.pricing,
            self.pricing_book.as_ref(),
            usage,
            &u,
        );
        if let Some(c) = priced.usd {
            *self.session_spent_usd.get_or_insert(0.0) += c;
        }
        self.note_guessed_models(priced.guessed);
    }

    /// Remember which models were priced at the dearest-rate fallback so the
    /// footer marks the session figure as an upper estimate, and say once per
    /// model which one it was and how to give it a real rate — the footer has
    /// no room for model names. Mirrors the fleet guard's `warn_unpriced`
    /// (#2620).
    fn note_guessed_models(&mut self, guessed: Vec<String>) {
        let fresh: Vec<String> = guessed
            .into_iter()
            .filter(|m| !self.session_guessed.contains(m))
            .collect();
        if fresh.is_empty() {
            return;
        }
        let rates = self
            .pricing_book
            .as_ref()
            .and_then(|b| b.dearest_rates())
            .map(|(i, o)| format!(" (${i}/1k in, ${o}/1k out)"))
            .unwrap_or_default();
        let their = if fresh.len() == 1 { "its" } else { "their" };
        self.push_system(format!(
            "⚠ no rate in models.yaml for {} — {their} tokens are counted at the dearest \
             registered rates{rates}, so the cost shown is an upper estimate. \
             `mur model add <key> … --input-cost --output-cost` records a real rate.",
            fresh.join(", ")
        ));
        self.session_guessed.extend(fresh);
    }

    /// Re-price from the model that actually answered, and say so once when it
    /// is not the configured one.
    fn apply_answering_model(&mut self, answered: &str) {
        let Some(book) = &self.pricing_book else {
            return;
        };
        let Some(key) = book.key_for_model(answered).map(str::to_string) else {
            // A model the registry has never heard of: we cannot price it, and
            // guessing at the configured model's rates is how the wrong number
            // got shown in the first place.
            self.pricing = super::super::footer::Pricing::default();
            super::super::turn_price::forget_answering_model(&mut self.answered_key);
            return;
        };
        self.pricing = book.pricing_for_key(&key);
        let notice = super::super::turn_price::fallback_notice_once(
            book,
            &key,
            answered,
            &mut self.answered_key,
        );
        if let Some(n) = notice {
            self.push_system(n);
        }
    }

    /// Reveal suggestions captured this turn: one → ghost placeholder, many →
    /// completion overlay. With text already in the composer (the user typed
    /// ahead), the options are listed as a transcript line and stay pending
    /// until the composer empties (#2260) — never dropped silently.
    pub fn reveal_suggestions(&mut self) {
        let pending = std::mem::take(&mut self.pending_suggestions);
        let input_empty = self.input_text().is_empty();
        match super::super::suggest::plan_reveal(pending, input_empty) {
            super::super::suggest::Reveal::None => {}
            super::super::suggest::Reveal::Defer(items) => {
                if !self.suggestions_deferred_noted {
                    self.push_system(super::super::suggest::text_fallback(&items));
                    self.suggestions_deferred_noted = true;
                }
                self.pending_suggestions = items;
            }
            // A chip the agent proposed this turn outranks the ghost (spec
            // §2 priority); the one slot holds only one of them.
            super::super::suggest::Reveal::Ghost(text) if self.proposal.is_none() => {
                self.input.set_placeholder_text(text.clone());
                self.proposal = Some(mur_common::proposal::Proposal::reply(text));
            }
            super::super::suggest::Reveal::Ghost(_) => {}
            super::super::suggest::Reveal::Chooser(items) => {
                let candidates: Vec<super::super::complete::Candidate> = items
                    .into_iter()
                    .map(|s| super::super::complete::Candidate {
                        display: s.text.clone(),
                        insert: s.text,
                        desc: s.desc.unwrap_or_default(),
                        has_children: false,
                    })
                    .collect();
                self.completion = Some(super::super::complete::CompletionState {
                    items: candidates,
                    selected: 0,
                    spaced: true,
                    current: None,
                });
            }
        }
    }

    /// Surface options deferred by `reveal_suggestions` once the composer is
    /// empty again. Called after every key; a no-op while a turn is still
    /// streaming (the options belong to the finished reply, not a live one)
    /// or when nothing is pending.
    pub fn reveal_deferred_suggestions(&mut self) {
        if self.streaming || self.pending_suggestions.is_empty() || !self.input_text().is_empty() {
            return;
        }
        self.reveal_suggestions();
    }

    /// Whether the proposal slot holds the ghost (a `suggest_replies` reply).
    pub fn has_suggestion_ghost(&self) -> bool {
        self.proposal.as_ref().is_some_and(|p| p.is_reply())
    }

    /// Clear the ghost placeholder (used when a turn is submitted). A real
    /// chip in the slot is left alone.
    pub fn clear_suggestion_ghost(&mut self) {
        if self.has_suggestion_ghost() {
            self.proposal = None;
            self.input.set_placeholder_text(super::INPUT_PLACEHOLDER);
        }
    }

    /// Replace the input buffer with `text` (used by slash-command completion).
    pub fn set_input(&mut self, text: &str) {
        self.input = new_input(self.theme);
        self.input.insert_str(text);
    }

    /// Columns a message body may use at the current pane width — what a
    /// finished reply's markdown is rendered at (tables need it up front).
    pub fn body_cols(&self) -> usize {
        markdown::body_cols(self.width, self.theme.inner_padding)
    }

    /// The geometry a `!command` child should see: the width its card paints
    /// at (pane minus horizontal padding on both sides — a shell card has no
    /// body indent) and the real terminal height. Read per spawn, so a resize
    /// is picked up by the next command. `None` when there is no terminal to
    /// ask, in which case the child keeps its own default.
    pub fn shell_term_size(&self) -> Option<super::super::shell::TermSize> {
        let (_, rows) = crossterm::terminal::size().ok()?;
        let cols = self
            .width
            .saturating_sub(2 * u16::from(self.theme.inner_padding))
            .max(1);
        Some(super::super::shell::TermSize { cols, rows })
    }

    /// Re-render every cached reply at the current width. A table decided
    /// its column widths when the reply finished; after a resize the pane is
    /// a different width and the cache would either overflow or leave a
    /// margin. Called from the resize rebuild, which replays the transcript
    /// from index 0 anyway, so the fresh render is what gets painted.
    pub fn rerender_markdown(&mut self) {
        let width = self.body_cols();
        let theme = self.theme;
        for m in &mut self.messages {
            if m.rendered.is_some() {
                m.rendered = Some(markdown::render(&m.text, width, theme).lines);
            }
        }
    }

    /// Switch skin for everything murmur can still repaint: the theme, every
    /// cached markdown render (a table's stripe is baked in when it
    /// finishes), and the composer placeholder. Rows already written to the
    /// terminal's scrollback keep their colours; nothing can reach them.
    pub fn apply_theme(&mut self, theme: &'static crate::cmd::agent::cli::theme::Theme) {
        self.theme = theme;
        self.rerender_markdown();
        self.input.set_placeholder_style(theme.muted);
    }

    /// Does the welcome banner belong on screen? While no one has spoken — a
    /// slash command's notice is the UI talking, not a conversation — and this
    /// pane is not live-tailing someone else's channel. Consulted when the
    /// screen is (re)built: startup, `/clear`, a resize.
    pub fn welcome_applies(&self) -> bool {
        self.messages.iter().all(|m| m.role == Role::System) && self.follow.is_none()
    }

    /// Put the welcome back at the head of the band if it applies — the
    /// screen is being (re)built: startup, `/clear`, a resize.
    pub fn reset_welcome_head(&mut self) {
        use super::super::welcome::WelcomeHead;
        self.welcome_head = if self.welcome_applies() {
            WelcomeHead::Live
        } else {
            WelcomeHead::Off
        };
    }

    /// The welcome banner lines for this pane, in this skin.
    pub fn welcome_banner(&self) -> Vec<ratatui::text::Line<'static>> {
        super::super::welcome::welcome_lines(
            self.theme,
            self.mascot_mode,
            &self.agent,
            self.cwd.as_deref(),
        )
    }
}
