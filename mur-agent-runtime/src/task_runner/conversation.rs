use super::*;

/// Conversation keys come off the wire as `context.task_id`, so they reach the
/// filename path. Only these characters are allowed through; anything else
/// keeps the conversation in memory rather than naming a file.
pub(super) fn conversation_file_stem(key: &str) -> Option<&str> {
    let ok = !key.is_empty()
        && key.len() <= 128
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    ok.then_some(key)
}

/// Estimated token cost of a stored history. Text and the rendered turn
/// ledger are counted; images are never stored (see
/// [`TaskRunner::remember_turn`]) and raw tool scaffolding is dropped before a
/// turn is remembered — the ledger is its compact form.
pub(super) fn estimated_tokens(history: &[crate::llm::RichMessage]) -> u64 {
    (history_chars(history) / CHARS_PER_TOKEN_ESTIMATE) as u64
}

fn history_chars(history: &[crate::llm::RichMessage]) -> usize {
    use crate::llm::RichMessage as M;
    history
        .iter()
        .map(|m| match m {
            M::Text { content, .. } | M::TurnContext { content } => content.len(),
            M::ImageText { text, .. } => text.len(),
            M::ToolUse { text, .. } => text.as_ref().map_or(0, String::len),
            M::ToolResults { results } => results.iter().map(|r| r.content.len()).sum(),
            M::TurnLedger { turn, memory } => {
                crate::turn_ledger::render_memory(*turn, memory).len()
            }
        })
        .sum()
}

/// Fraction of the model's context window used by the most recent LLM call —
/// the input to the adaptive injection cutoff. Before the first call
/// `last_call_input_tokens` is 0, so the first turn is never cut.
pub(super) fn context_fill_ratio(
    last_call_input_tokens: u64,
    model_max_context_tokens: u64,
) -> f64 {
    if model_max_context_tokens == 0 {
        return 0.0;
    }
    (last_call_input_tokens as f64 / model_max_context_tokens as f64).clamp(0.0, 1.0)
}

/// Does this message open a turn — a user-authored `Text`/`ImageText`?
///
/// The pinned `<project_instructions>` message is a user `Text` too, so this
/// would count it as a turn. It is safe today because the block is never
/// stored (`remember` / `drop_oldest_turn` never see it) and send-time trim
/// ([`trim_for_send`]) runs on `prior` before the block is added. A future
/// trimmer of the *sent* list (e.g. near `sanitize_dangling_tool_uses`) must
/// treat index 1 as fixed when a block is pinned (spec §4.4).
pub(super) fn opens_turn(m: &crate::llm::RichMessage) -> bool {
    use crate::llm::RichMessage as M;
    matches!(m, M::Text { role, .. } | M::ImageText { role, .. } if role == "user")
}

pub(super) fn turn_count(history: &[crate::llm::RichMessage]) -> usize {
    history.iter().filter(|m| opens_turn(m)).count()
}

/// Is a stored history within `1/divisor` of the token budget and of the
/// message ceiling?
pub(super) fn within_limits(
    history: &[crate::llm::RichMessage],
    budget_tokens: u64,
    divisor: u64,
) -> bool {
    estimated_tokens(history) <= budget_tokens / divisor
        && history.len() as u64 <= MAX_CONV_MESSAGES as u64 / divisor
}

/// Remove the oldest turn: index 0 up to (not including) the next message
/// that opens a turn. On a history that does not start with a user message
/// (nothing today writes one) this still removes up to the next user turn.
pub(super) fn drop_oldest_turn(history: &mut Vec<crate::llm::RichMessage>) {
    let end = history
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, m)| opens_turn(m))
        .map_or(history.len(), |(i, _)| i);
    history.drain(0..end);
}

/// Byte cap for the pinned project-instructions block: half the history
/// budget, never above the module's hard ceiling. The block comes out of the
/// history budget, so history + block stays within the quarter share (§5.3).
pub(super) fn pinned_cap_bytes(budget_tokens: u64) -> usize {
    let half = usize::try_from(budget_tokens)
        .unwrap_or(usize::MAX)
        .saturating_mul(CHARS_PER_TOKEN_ESTIMATE)
        / 2;
    half.min(crate::project_instructions::MAX_PROJECT_INSTRUCTIONS_BYTES)
}

/// Tokens left for prior turns once a pinned block of `pinned_len` bytes is
/// sent. Same divisor as [`estimated_tokens`] so the two can never disagree.
pub(super) fn trim_room(budget_tokens: u64, pinned_len: usize) -> u64 {
    budget_tokens.saturating_sub((pinned_len / CHARS_PER_TOKEN_ESTIMATE) as u64)
}

/// Send-time trim (§5.4): drop the oldest turns of a *copy* of the stored
/// history until it fits beside the pinned block. The newest turn is always
/// kept, the same guard `remember` uses. The block is never a candidate.
///
/// The cut is not stored, so it is worked out by adding the turns one at a
/// time and cutting to [`HISTORY_CUT_DIVISOR`] each time they go over, as the
/// earlier sends did. One more turn therefore leaves the start where the last
/// send had it, until the next cut.
pub(super) fn trim_for_send(
    mut prior: Vec<crate::llm::RichMessage>,
    budget_tokens: u64,
    pinned_len: usize,
) -> Vec<crate::llm::RichMessage> {
    let room = trim_room(budget_tokens, pinned_len);
    let tokens = |chars: usize| (chars / CHARS_PER_TOKEN_ESTIMATE) as u64;
    // Where each turn starts. Anything before the first user message is a
    // piece of its own, as in `drop_oldest_turn`.
    let starts: Vec<usize> = (0..prior.len())
        .filter(|&i| i == 0 || opens_turn(&prior[i]))
        .collect();
    let sizes: Vec<usize> = starts
        .iter()
        .enumerate()
        .map(|(t, &from)| {
            let to = starts.get(t + 1).copied().unwrap_or(prior.len());
            history_chars(&prior[from..to])
        })
        .collect();
    let (mut first, mut chars) = (0, 0);
    for (newest, size) in sizes.iter().enumerate() {
        chars += size;
        if tokens(chars) > room {
            while first < newest && tokens(chars) > room / HISTORY_CUT_DIVISOR {
                chars -= sizes[first];
                first += 1;
            }
        }
    }
    if first > 0 {
        prior.drain(..starts[first]);
    }
    prior
}

/// Build one turn's LLM message list:
/// `[system?, pinned?, prior…, turn_context?, current]`.
/// `turn_context` goes after everything the next turn replays unchanged.
/// `pinned` is a separate argument, never part of `prior`, so nothing that
/// trims or stores history can touch it (spec §4.2). `prior` arrives already
/// fetched and trimmed by the caller. With no system prompt, no
/// block and no prior this is just `[user]`.
pub(super) fn seed_history(
    system: String,
    pinned: Option<String>,
    prior: Vec<crate::llm::RichMessage>,
    turn_context: Option<String>,
    input: &Message,
) -> Vec<crate::llm::RichMessage> {
    use crate::llm::RichMessage as M;
    let mut h = Vec::with_capacity(prior.len() + 4);
    if !system.is_empty() {
        h.push(M::Text {
            role: "system".into(),
            content: system,
        });
    }
    if let Some(block) = pinned {
        h.push(M::Text {
            role: "user".into(),
            content: block,
        });
    }
    h.extend(prior);
    if let Some(content) = turn_context {
        h.push(M::TurnContext { content });
    }
    h.push(user_message(input));
    h
}

/// Multi-turn chat memory. The CLI and Hub thread `context.task_id` = the prior
/// reply's id on every send, so we key stored history by the id of the turn that
/// produced it; the next turn's `context.task_id` then recalls its predecessor.
/// Stores text only — a pasted image was seen the turn it arrived and is not
/// re-sent on later turns.
///
/// Backed by disk when `dir` is set (issue #1199): a restart used to drop every
/// conversation on the floor mid-session, which is not a rare event — editing an
/// entitlement forces one, so the ordinary "hit a denial, grant the path,
/// restart, carry on" loop destroyed the conversation that motivated the grant.
/// The memory map stays the fast path; disk is read only when a key misses,
/// which after a restart is once per conversation.
pub(super) struct ConversationStore {
    pub(super) map: HashMap<String, Vec<crate::llm::RichMessage>>,
    /// Insertion order for LRU eviction past `MAX_CONVERSATIONS`.
    pub(super) order: VecDeque<String>,
    /// Directory holding one JSON file per conversation key. `None` keeps the
    /// store purely in memory (stub runners, most tests).
    pub(super) dir: Option<std::path::PathBuf>,
    /// Estimated-token ceiling for one conversation's stored history.
    pub(super) budget_tokens: u64,
    /// Files left by earlier processes are swept once, on first write.
    pub(super) swept: bool,
}

impl Default for ConversationStore {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            dir: None,
            budget_tokens: DEFAULT_CONV_BUDGET_TOKENS,
            swept: false,
        }
    }
}

impl ConversationStore {
    /// Prior conversation for `key` (the caller's `context.task_id`), or empty.
    ///
    /// A miss falls through to disk: after a restart the caller still threads the
    /// id of a reply this process never produced, and that is precisely the case
    /// worth recovering.
    pub(super) fn prior(&self, key: Option<&str>) -> Vec<crate::llm::RichMessage> {
        let Some(k) = key else {
            return Vec::new();
        };
        if let Some(h) = self.map.get(k) {
            return h.clone();
        }
        self.load(k)
    }

    /// Path holding `key`'s history, or `None` when persistence is off or the
    /// key is not a name we are willing to put in a path.
    pub(super) fn path_for(&self, key: &str) -> Option<std::path::PathBuf> {
        let dir = self.dir.as_ref()?;
        let stem = conversation_file_stem(key)?;
        Some(dir.join(format!("{stem}.json")))
    }

    pub(super) fn load(&self, key: &str) -> Vec<crate::llm::RichMessage> {
        let Some(path) = self.path_for(key) else {
            return Vec::new();
        };
        let Ok(bytes) = std::fs::read(&path) else {
            return Vec::new();
        };
        match serde_json::from_slice::<Vec<crate::llm::RichMessage>>(&bytes) {
            Ok(h) => {
                tracing::debug!(key, messages = h.len(), "conversation recovered from disk");
                h
            }
            // A truncated or stale-format file is not worth failing a turn over;
            // the conversation simply starts fresh, as it did before #1199.
            Err(e) => {
                tracing::warn!(key, error = %e, "unreadable conversation file; ignoring");
                Vec::new()
            }
        }
    }

    /// Write `history` for `key`, atomically (temp + rename, as the YAML stores
    /// do). Best-effort throughout: persistence must never fail a turn.
    pub(super) fn persist(&self, key: &str, history: &[crate::llm::RichMessage]) {
        let Some(path) = self.path_for(key) else {
            return;
        };
        let Some(dir) = path.parent() else {
            return;
        };
        if let Err(e) = std::fs::create_dir_all(dir) {
            tracing::warn!(error = %e, "cannot create conversation dir; memory only");
            return;
        }
        let Ok(json) = serde_json::to_vec(history) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &json).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    pub(super) fn forget_file(&self, key: &str) {
        if let Some(path) = self.path_for(key) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Drop conversation files left by earlier processes once this one starts
    /// writing. Without it the directory grows by one file per turn forever,
    /// since the in-memory LRU that bounds `map` starts empty on every boot.
    pub(super) fn sweep_stale_files(&mut self) {
        if self.swept {
            return;
        }
        self.swept = true;
        let Some(dir) = self.dir.clone() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| {
                let m = e.metadata().ok()?.modified().ok()?;
                Some((m, e.path()))
            })
            .collect();
        if files.len() <= MAX_CONVERSATIONS {
            return;
        }
        files.sort_by_key(|(m, _)| *m);
        let excess = files.len() - MAX_CONVERSATIONS;
        for (_, path) in files.into_iter().take(excess) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Store `history` under `key`, trimming the oldest turns once it is over
    /// the token budget and evicting the oldest conversation if over the cap.
    /// A trim goes down to [`HISTORY_CUT_DIVISOR`], so the next is turns away.
    ///
    /// A turn is `[user, agent, ledger?]`; trimming drops whole turns so a
    /// ledger never outlives the text it describes and the history keeps
    /// starting on a `user` message (Anthropic requires that). The newest
    /// turn is always kept.
    pub(super) fn remember(&mut self, key: String, mut history: Vec<crate::llm::RichMessage>) {
        if !within_limits(&history, self.budget_tokens, 1) {
            while turn_count(&history) > 1
                && !within_limits(&history, self.budget_tokens, HISTORY_CUT_DIVISOR)
            {
                drop_oldest_turn(&mut history);
            }
        }
        self.sweep_stale_files();
        self.persist(&key, &history);
        if self.map.insert(key.clone(), history).is_none() {
            self.order.push_back(key);
            while self.order.len() > MAX_CONVERSATIONS {
                if let Some(old) = self.order.pop_front() {
                    self.map.remove(&old);
                    self.forget_file(&old);
                }
            }
        }
    }
}

impl TaskRunner {
    /// Stored conversation threaded via `ctx` (the caller's `context.task_id`),
    /// or empty. A copy: trimming it for one send never touches the store.
    pub(super) fn stored_prior(&self, ctx: Option<&str>) -> Vec<crate::llm::RichMessage> {
        self.conversations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .prior(ctx)
    }

    /// This turn's pinned `<project_instructions>` block and the stored prior,
    /// trimmed so both fit the history budget (spec §5.3–5.4). Rendered once
    /// per turn by the caller, before any tool-loop step, so a file edited
    /// mid-turn does not change what later steps see (§3.1). The block is
    /// returned separately and is never stored.
    ///
    /// `channel_prior` is a channel turn's reconciled history (at-mention
    /// §3.4, [`Self::channel_prior`]); when present it replaces the task-id
    /// prior and gets the same send-time trim.
    pub(super) fn pinned_and_prior(
        &self,
        turn: &str,
        ctx: Option<&str>,
        channel_prior: Option<Vec<crate::llm::RichMessage>>,
    ) -> (Option<String>, Vec<crate::llm::RichMessage>) {
        let (budget_tokens, prior) = {
            let store = self.conversations.lock().unwrap_or_else(|e| e.into_inner());
            let prior = match channel_prior {
                Some(p) => p,
                None => store.prior(ctx),
            };
            (store.budget_tokens, prior)
        };
        let pinned = match (&self.project_instructions, self.working_dir(Some(turn))) {
            (Some(p), Some(dir)) => p
                .render(&dir, pinned_cap_bytes(budget_tokens))
                .map(|r| r.text),
            _ => None,
        };
        let pinned_len = pinned.as_ref().map_or(0, String::len);
        (pinned, trim_for_send(prior, budget_tokens, pinned_len))
    }

    /// Persist this turn into multi-turn memory keyed by `key` (this turn's id),
    /// so the next send — whose `context.task_id` equals `key` — recalls it.
    ///
    /// Stores the user text, the reply text, and a `TurnLedger` projected from
    /// the reply's ledger Data part (spec 2026-09-19-turn-ledger-memory). A
    /// pasted image is not stored, but its presence is (`attachments`). A reply
    /// with no readable ledger — single-call paths, stub backends — is
    /// remembered as `narrative_only`, because "ran nothing" is the fact the
    /// next turn most needs. Roles `user`/`agent` map to Anthropic
    /// `user`/`assistant`.
    ///
    /// A channel turn (`channel` is `Some`) is remembered in the channel store
    /// instead, keyed by the channel, with `reply_pre_settlement` — the reply
    /// text before the settlement card — as its provisional tail (§3.4).
    ///
    /// A turn the model declined keeps its shape and its ledger, but not its
    /// words (#3157): placeholders stand in for the request and the reply, the
    /// same ones a channel log projects.
    pub(super) fn remember_turn(
        &self,
        key: &str,
        ctx: Option<&str>,
        channel: Option<&crate::protocol::methods::message_send::ChannelContext>,
        input: &Message,
        reply: &Message,
        reply_pre_settlement: &str,
    ) {
        let attachments = image_count(input);
        let ledger = ledger_of(reply);
        let declined = ledger.as_ref().is_some_and(|l| l.stop.is_refusal());
        let (user, reply_text, reply_pre_settlement) = if declined {
            use mur_common::channel::{DECLINED_REPLY_PLACEHOLDER, DECLINED_REQUEST_PLACEHOLDER};
            (
                DECLINED_REQUEST_PLACEHOLDER.to_string(),
                DECLINED_REPLY_PLACEHOLDER.to_string(),
                DECLINED_REPLY_PLACEHOLDER,
            )
        } else {
            (text_of(input), text_of(reply), reply_pre_settlement)
        };
        let memory = match ledger {
            Some(l) => crate::turn_ledger::TurnMemory::project(&l, attachments),
            None => crate::turn_ledger::TurnMemory::empty(attachments),
        };
        let turn = u32::try_from(self.turn_counter.load(Ordering::Relaxed)).unwrap_or(u32::MAX);
        if let (Some(ch), Some(cc)) = (channel, &self.channel_conversations) {
            cc.store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remember_turn(
                    &ch.channel_id,
                    ch.channel_seq,
                    mur_channel::conversation::normalize_user_text(&user),
                    reply_pre_settlement,
                    crate::llm::RichMessage::TurnLedger { turn, memory },
                );
            return;
        }
        let mut store = self.conversations.lock().unwrap_or_else(|e| e.into_inner());
        let mut h = store.prior(ctx);
        h.push(crate::llm::RichMessage::Text {
            role: "user".into(),
            content: user,
        });
        h.push(crate::llm::RichMessage::Text {
            role: "agent".into(),
            content: reply_text,
        });
        h.push(crate::llm::RichMessage::TurnLedger { turn, memory });
        store.remember(key.to_string(), h);
    }

    /// Park the loop's ledger for turn `turn` so a failure can still be
    /// remembered (#2071). Called by the loop right before it returns `Err`;
    /// overwrites, so the newest copy wins.
    pub(super) fn park_partial_ledger(&self, turn: &str, ledger: &crate::turn_ledger::TurnLedger) {
        let mut slot = self
            .partial_ledgers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        slot.insert(turn.to_string(), ledger.clone());
    }

    /// Checkpoint a tool batch that is still running (#2071, review P2 on
    /// #2275). `results` holds the calls of `calls` that have completed so
    /// far, positionally; the loop's own `ledger` does not have them yet —
    /// it records the whole batch once it settles. A `tasks/cancel` drops
    /// the loop between two calls, so the parked copy is a clone of the
    /// ledger with those completed calls appended. The clone is what keeps
    /// the real ledger free of duplicates when the batch does settle.
    pub(super) fn checkpoint_batch(
        &self,
        turn: &str,
        ledger: &crate::turn_ledger::TurnLedger,
        iteration: u32,
        calls: &[crate::llm::ToolCallResult],
        results: &[crate::llm::ToolResultEntry],
    ) {
        let mut snapshot = ledger.clone();
        record_completed(&mut snapshot, calls, results, self.secrets.as_deref());
        snapshot.iterations = iteration;
        self.park_partial_ledger(turn, &snapshot);
    }

    /// Take turn `turn`'s parked ledger. Taken on every outcome so the table
    /// never grows past the turns in flight.
    pub(super) fn take_partial_ledger(&self, turn: &str) -> Option<crate::turn_ledger::TurnLedger> {
        let mut slot = self
            .partial_ledgers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        slot.remove(turn)
    }

    /// Persist a turn that ended without a reply — failed or cancelled —
    /// as `[user, marker, ledger]` (#2071). The marker (`turn ended: …`)
    /// stands in for the agent text so the history keeps its `[user, agent,
    /// ledger]` shape and the next turn threads onto this one. The ledger is
    /// whatever the loop had recorded before it stopped: the five bash steps
    /// that ran before the sixth timed out are the fact the next turn needs.
    pub(super) fn remember_ended_turn(
        &self,
        key: &str,
        ctx: Option<&str>,
        channel: Option<&crate::protocol::methods::message_send::ChannelContext>,
        input: &Message,
        stop: crate::turn_ledger::StopKind,
    ) -> String {
        let mut ledger = self.take_partial_ledger(key).unwrap_or_default();
        ledger.stop = stop;
        // A ledger carries the agent name once the loop has started; a turn
        // that failed before the loop (bounds parse, cli-spawn) has none.
        if ledger.agent.is_empty() {
            ledger.agent = self.agent_name.clone();
        }
        let remedy = ledger.stop.remedy(&ledger.agent);
        let text = mur_common::channel::turn_ended_marker(ledger.stop.as_str(), remedy.as_deref());
        let reply = settle(text.clone(), &ledger);
        self.remember_turn(key, ctx, channel, input, &reply, &text);
        // The marker, for a backgrounded turn's channel reply (#2712).
        text
    }
}

/// Put the completed prefix of a tool batch on `ledger`: `results[i]` is the
/// result of `calls[i]`, so the zip stops at the first call still running.
/// No excerpt — that is settlement detail; memory only needs what ran.
pub(super) fn record_completed(
    ledger: &mut crate::turn_ledger::TurnLedger,
    calls: &[crate::llm::ToolCallResult],
    results: &[crate::llm::ToolResultEntry],
    vault: Option<&crate::secrets::SecretVault>,
) {
    for (call, entry) in calls.iter().zip(results.iter()) {
        ledger.record(crate::turn_ledger::Action {
            tool: call.tool_name.clone(),
            target: crate::turn_ledger::describe_target_with_result(
                &call.tool_name,
                &call.input,
                &entry.content,
                vault,
            ),
            outcome: crate::turn_ledger::classify(&entry.content, entry.is_error, &entry.status),
            excerpt: None,
        });
    }
}

impl TaskRunner {
    /// Open this turn's cwd slot: the caller's `cwd` when one was supplied and
    /// it is entitled, else the directory of the turn it continues
    /// (`context_task_id`), else the agent home. Absent means "a client with
    /// no notion of cwd" (Hub, `mur agent send`) — it keeps its conversation's
    /// directory and never inherits another conversation's.
    pub(super) fn adopt_cwd(
        &self,
        turn: &str,
        parent: Option<&str>,
        requested: Option<&std::path::Path>,
    ) {
        let Some((session, roots)) = &self.session_cwd else {
            return;
        };
        // An empty `context.cwd` carries no directory: treat it as absent
        // rather than refusing a path with nothing to name.
        let requested = requested.filter(|p| !p.as_os_str().is_empty());
        // The refused path, and its reason when the shape alone decides it;
        // `None` leaves the reason to `classify_cwd_denial`.
        let mut refused: Option<(
            std::path::PathBuf,
            Option<crate::tools::cwd_denial::CwdDenial>,
        )> = None;
        // `mur_track::turn::canonicalize`, not `std::fs`: on Windows the latter
        // yields a `\\?\` verbatim path that git refuses in `worktree add`
        // and that never equals the project path the track was opened from.
        //
        // These checks route the turn and explain a refusal; they are not the
        // security boundary. The kernel sandbox enforces the grants whatever
        // directory the turn ends up in.
        //
        // A relative path is refused before it is resolved: it would resolve
        // against this process's own directory, which may be a different
        // entitled project than the caller meant. A path that resolves to a
        // file is refused too — nothing can run "in" it.
        let entitled = requested.and_then(|req| {
            use crate::tools::cwd_denial::{CwdDenial, cwd_shape_denial};
            if let Some(why) = cwd_shape_denial(req) {
                tracing::warn!(cwd = %req.display(), why = ?why, "turn cwd refused by its shape; keeping conversation cwd");
                refused = Some((req.to_path_buf(), Some(why)));
                return None;
            }
            match mur_track::turn::canonicalize(req) {
                // Entitlement first, so a path outside every grant is refused
                // as such and its file-or-directory shape is never reported.
                Ok(c) if crate::tools::fs_policy::under_any_or_worktree(roots, &c) => {
                    if c.is_dir() {
                        Some(c)
                    } else {
                        tracing::warn!(cwd = %req.display(), "turn cwd is not a directory; keeping conversation cwd");
                        refused = Some((req.to_path_buf(), Some(CwdDenial::NotADirectory)));
                        None
                    }
                }
                Ok(_) => {
                    tracing::warn!(cwd = %req.display(), "turn cwd outside entitlements; keeping conversation cwd");
                    refused = Some((req.to_path_buf(), None));
                    None
                }
                Err(_) => {
                    tracing::warn!(cwd = %req.display(), "turn cwd does not exist; keeping conversation cwd");
                    refused = Some((req.to_path_buf(), None));
                    None
                }
            }
        });
        session.begin_turn(turn, parent, entitled);
        // Record the refusal where the prompt and the reply can both see it.
        // Silent fallback is the bug: the agent then works in the wrong
        // directory and asks the user where their project is (channel
        // 01a11025). The agent dir is the session home (`SessionCwd::new`
        // is given `agent_home` in production); that is where `running.lock`
        // and `profile.yaml` live.
        let mut table = self.refused_cwd.lock().unwrap_or_else(|e| e.into_inner());
        match refused {
            Some((requested, why)) => {
                let actual = session.for_turn(turn);
                let why = why.unwrap_or_else(|| {
                    crate::tools::cwd_denial::classify_cwd_denial(&requested, session.home())
                });
                table.insert(
                    turn.to_string(),
                    super::RefusedCwd {
                        requested,
                        actual,
                        why,
                    },
                );
            }
            None => {
                table.remove(turn);
            }
        }
    }

    /// The note explaining turn `turn`'s refused cwd, if it had one. Peeks
    /// (prompt assembly); [`Self::take_refused_cwd_hint`] consumes.
    pub(super) fn refused_cwd_hint(&self, turn: &str) -> Option<String> {
        let table = self.refused_cwd.lock().unwrap_or_else(|e| e.into_inner());
        table.get(turn).map(|r| self.render_refused_cwd(r))
    }

    /// Remove and render turn `turn`'s refused-cwd note for the reply footer.
    pub(super) fn take_refused_cwd_hint(&self, turn: &str) -> Option<String> {
        let mut table = self.refused_cwd.lock().unwrap_or_else(|e| e.into_inner());
        table.remove(turn).map(|r| self.render_refused_cwd(&r))
    }

    fn render_refused_cwd(&self, r: &super::RefusedCwd) -> String {
        crate::tools::cwd_denial::cwd_denied_hint(&r.requested, &r.actual, &self.agent_name, &r.why)
    }

    /// Turn `turn`'s working directory (`None` outside a turn: the home).
    pub(super) fn working_dir(&self, turn: Option<&str>) -> Option<std::path::PathBuf> {
        let (cwd, _) = self.session_cwd.as_ref()?;
        Some(match turn {
            Some(t) => cwd.for_turn(t),
            None => cwd.current(),
        })
    }
}
