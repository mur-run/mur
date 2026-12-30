//! Two-way chat with an agent (H1) with live token streaming. The backend
//! `agent_chat_send` command emits `chat-delta` events as the reply generates;
//! we append them to a live bubble, then commit the final reply when the call
//! resolves. Multi-turn context is threaded via the previous turn's task id.

import { useEffect, useReducer, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useT } from "../i18n";
import { useConversations } from "../conversation/ConversationContext";
import { HitlCard } from "./HitlCard";
import { Markdown } from "./Markdown";
import type { AgentDetail, HitlBatchPayload, HitlRequest, PermissionsView } from "../types";
import { expandBatch, groupBatches } from "./hitlModel";
import { ProposalChip } from "./ProposalChip";
import { chipReducer, NO_CHIP, PROPOSAL_EVENT, type ProposalChipPayload } from "./proposalChipModel";

export interface ChatMsg {
  role: "user" | "agent" | "error" | "consult";
  text: string;
  /** True when this agent reply was committed early by a Stop action. */
  stopped?: boolean;
  /** Model that produced this reply (Task 6 usage passthrough). */
  modelRef?: string;
  /** Why routing picked it: "interactive" | "smart-background" | "fallback-advance". */
  routeReason?: string;
}

/** Turn usage the runtime attaches to each reply (Task 6). */
interface TurnUsage {
  model_ref?: string | null;
  route_reason?: string | null;
}

/** Human label for a route decision; empty for plain interactive turns. */
export function routeLabel(
  reason: string | undefined,
  t: (k: "chat.route.smart" | "chat.route.fallback") => string,
): string {
  switch (reason) {
    case "smart-background":
      return t("chat.route.smart");
    case "fallback-advance":
      return t("chat.route.fallback");
    default:
      return "";
  }
}

function usageFields(usage: TurnUsage | undefined | null): Pick<ChatMsg, "modelRef" | "routeReason"> {
  if (!usage?.model_ref) return {};
  return { modelRef: usage.model_ref, routeReason: usage.route_reason ?? undefined };
}

/** Fresh per-turn task id, sent with each message so a Stop can cancel by it. */
export function newTaskId(): string {
  return `task-${crypto.randomUUID()}`;
}

/** Build the agent message committed when a turn is stopped — the partial
 *  streamed buffer, tagged so the UI can mark it. Returns a stopped marker even
 *  when nothing streamed yet. */
export function buildStoppedMessage(partial: string): ChatMsg {
  return { role: "agent", text: partial, stopped: true };
}

export interface ChatReply {
  reply: string;
  task_id: string;
  streamed: boolean;
  usage?: TurnUsage;
  /** Set when the turn ended without a reply (stopped, failed, approval
   *  timed out): the runtime's cause. `task_id` is then the ended turn's id
   *  only if the runtime remembered it, else empty. */
  ended?: string;
}

/** The task id the next send threads onto (`contextTaskId`). An ended turn
 *  the runtime remembered counts too, so the next turn sees its ledger
 *  (#2445); an empty id keeps the previous thread. */
export function nextContextTaskId(current: string | null, res: ChatReply): string | null {
  return res.task_id || current;
}

interface ChatDelta {
  agent: string;
  text: string;
  thinking: boolean;
  /** Turn id the runtime stamps on each delta (empty for older agents). */
  task_id: string;
}

/** One persisted line from the shared channel store (`channel_load`). Mirrors
 *  `mur_common::channel::ChannelEvent` over serde. `actor` is internally
 *  tagged on `kind` (kebab-case): `{kind:"human",name}` / `{kind:"agent",id}` /
 *  `{kind:"system"}`. The event `kind` is also kebab-case ("message", "note",
 *  "tool-call", …) and `payload` is free-form JSON. */
export interface ChannelEvent {
  seq: number;
  ts: string;
  actor:
    | { kind: "human"; name?: string }
    | { kind: "agent"; id?: string }
    | { kind: "system" };
  kind: string;
  payload: {
    text?: string;
    task_id?: string;
    usage?: TurnUsage;
    /** `ask` only: the answering agent and the question. */
    to?: string;
    question?: string;
    /** `retract` only: the withdrawn event's seq. */
    target_seq?: number;
    /** Agent `note` only: the runtime refused that retract (the turn had
     *  already run tools), so the model still sees the message. */
    retract_refused?: { target_seq?: number };
  };
  idempotency_key?: string | null;
}

/** One `consult` row for an agent-to-agent `ask` / `ask-reply`, or null for
 *  anything else. These render muted, never as the agent's reply to the user. */
export function consultLine(ev: ChannelEvent): ChatMsg | null {
  const who = (ev.actor.kind === "agent" && ev.actor.id) || "?";
  if (ev.kind === "ask") {
    return { role: "consult", text: `${who} → ${ev.payload?.to ?? "?"}: ${ev.payload?.question ?? ""}` };
  }
  if (ev.kind === "ask-reply") {
    return { role: "consult", text: `${who} ↩ ${ev.payload?.text ?? ""}` };
  }
  return null;
}

/** Seqs of human messages a valid `retract` withdrew — the same rule as
 *  `mur_channel::conversation::retract`: the target is an earlier human
 *  `message` by the same actor, and no agent `message` or system `note` lies
 *  between the two. Any agent's reply counts as an answer here (the Rust rule
 *  only counts the channel's own agent); erring that way keeps a message
 *  visible rather than hiding one the model still sees. A retract the
 *  runtime refused — an agent `note` carrying `retract_refused` for the same
 *  target, after the retract — withdraws nothing: the model kept it. Any
 *  agent's refusal counts, for the same reason. */
export function withdrawnSeqs(events: ChannelEvent[]): Set<number> {
  const bySeq = new Map(events.map((e) => [e.seq, e]));
  const out = new Set<number>();
  for (const r of events) {
    if (r.kind !== "retract" || r.actor.kind !== "human") continue;
    const t = r.payload?.target_seq;
    if (typeof t !== "number" || t >= r.seq) continue;
    const target = bySeq.get(t);
    if (
      !target ||
      target.kind !== "message" ||
      target.actor.kind !== "human" ||
      target.actor.name !== r.actor.name
    )
      continue;
    const answered = events.some(
      (e) =>
        e.seq > t &&
        e.seq < r.seq &&
        ((e.actor.kind === "agent" && e.kind === "message") ||
          (e.actor.kind === "system" && e.kind === "note")),
    );
    const refused = events.some(
      (e) =>
        e.seq > r.seq &&
        e.actor.kind === "agent" &&
        e.kind === "note" &&
        e.payload?.retract_refused?.target_seq === t,
    );
    if (!answered && !refused) out.add(t);
  }
  return out;
}

/** Map persisted channel events to the committed message list. We render
 *  `message` events, plus agent-to-agent consults as muted `consult` rows;
 *  other kinds (notes, tool calls, state changes …) are not displayed here.
 *  System-actor messages are skipped — this view has no system role and
 *  rendering them as the agent would mislabel them. A message a `retract`
 *  withdrew is skipped (see `withdrawnSeqs`). */
export function channelEventsToMessages(events: ChannelEvent[]): ChatMsg[] {
  const out: ChatMsg[] = [];
  const withdrawn = withdrawnSeqs(events);
  for (const ev of events) {
    // A message the user took back (ESC in murmur) is not part of the
    // conversation; the `retract` line itself is skipped below with the other
    // non-message kinds.
    if (withdrawn.has(ev.seq)) continue;
    const consult = consultLine(ev);
    if (consult) {
      out.push(consult);
      continue;
    }
    if (ev.kind !== "message") continue;
    const text = ev.payload?.text ?? "";
    switch (ev.actor.kind) {
      case "agent":
        out.push({ role: "agent", text, ...usageFields(ev.payload?.usage) });
        break;
      case "human":
        out.push({ role: "user", text });
        break;
      case "system":
        // No system role in this view — skip rather than mislabel.
        break;
    }
  }
  return out;
}

/** Whether a batch on screen still has a card without an answer. */
function stillWaiting(batch: Element | null): boolean {
  return !!batch?.isConnected && batch.querySelector(".hitl-card:not(.hitl-card--resolved)") !== null;
}

interface Props {
  agentName: string;
  displayName: string;
  /** Slot rendered between the message log and the composer (e.g. TaskPill). */
  aboveCompose?: React.ReactNode;
  /** Channel picked in the chat window's rail; null/undefined = the agent's latest. */
  channelId?: string | null;
}

export function ChatTab({ agentName, displayName, aboveCompose, channelId }: Props) {
  const { t } = useT();
  const { drafts, clearDraft } = useConversations();
  const [messages, setMessages] = useState<ChatMsg[]>([]);
  const [hitlRequests, setHitlRequests] = useState<HitlRequest[]>([]);
  // P1 permissions, for the approval card's grant hint. Loaded once per agent;
  // null when the detail cannot be read (the card then offers no grant).
  const [perms, setPerms] = useState<PermissionsView | null>(null);
  useEffect(() => {
    let live = true;
    invoke<AgentDetail>("get_agent_detail", { name: agentName })
      .then((d) => {
        if (live) setPerms(d.permissions ?? null);
      })
      .catch(() => {
        if (live) setPerms(null);
      });
    return () => {
      live = false;
    };
  }, [agentName]);
  const [input, setInput] = useState("");
  const [chip, chipDispatch] = useReducer(chipReducer, NO_CHIP);
  // Bumped per offer so a replacing chip remounts (fresh "copied" state).
  const [chipSeq, setChipSeq] = useState(0);
  const [busy, setBusy] = useState(false);
  // Live answer text accumulating from `chat-delta` events (null when idle).
  const [streaming, setStreaming] = useState<string | null>(null);
  // Live "thinking" reasoning, shown transiently until the answer starts.
  const [thinking, setThinking] = useState<string | null>(null);

  // Consume a staged draft (e.g. from dropping a file on this agent's pet):
  // prefill the input once, then clear it so it doesn't re-apply.
  useEffect(() => {
    const d = drafts[agentName];
    if (!d) return;
    setInput((prev) => (prev ? `${prev}\n\n${d}` : d));
    clearDraft(agentName);
  }, [drafts, agentName, clearDraft]);
  const streamingRef = useRef("");
  const thinkingRef = useRef("");
  const taskIdRef = useRef<string | null>(null);
  // The id of the turn currently in flight (for Stop); null when idle.
  const currentTaskIdRef = useRef<string | null>(null);
  // Set when Stop fired this turn, so the resolving send() doesn't append a
  // second (full or empty) agent bubble after we already committed the partial.
  const stoppedRef = useRef(false);
  // Mirrors `busy` so the `channel-updated` listener can read the live in-flight
  // state without re-subscribing (a stale closure would skip the guard).
  const busyRef = useRef(false);
  const endRef = useRef<HTMLDivElement>(null);
  // The approval batch the log was last moved to.
  const shownBatchRef = useRef<Element | null>(null);
  const thinkRef = useRef<HTMLDivElement>(null);

  // Keep the busy mirror in sync for the channel-updated listener's guard.
  useEffect(() => {
    busyRef.current = busy;
  }, [busy]);

  // Keep the reasoning box scrolled to the latest line (vertical flow).
  useEffect(() => {
    if (thinkRef.current) thinkRef.current.scrollTop = thinkRef.current.scrollHeight;
  }, [thinking]);

  // Fresh conversation when the selected agent changes, then hydrate the
  // committed history from the shared channel store and keep it live-updated.
  useEffect(() => {
    let alive = true;

    setMessages([]);
    setHitlRequests([]);
    // Session answers die with the cards they came from.
    void invoke("hitl_session_reset", { name: agentName }).catch(() => {});
    setStreaming(null);
    setThinking(null);
    streamingRef.current = "";
    thinkingRef.current = "";
    taskIdRef.current = null;

    // Load prior history so conversations survive a Hub restart. The in-flight
    // streamed reply is separate transient state (`streaming`), so replacing the
    // whole list here never duplicates the live bubble.
    async function hydrate() {
      try {
        const events = await invoke<ChannelEvent[]>("channel_load", {
          name: agentName,
          channelId: channelId ?? null,
        });
        if (!alive) return;
        setMessages(channelEventsToMessages(events));
      } catch {
        // Best-effort: a missing/unreadable channel just leaves history empty.
      }
    }
    void hydrate();

    // Re-hydrate when any surface (CLI, another window) appends to this agent's
    // channel — UNLESS we're mid-stream locally, in which case the local path
    // already shows the reply and a re-hydrate would clobber the in-flight
    // bubble. The next mount / channel-updated reconciles afterward.
    const unChannel = listen<string>("channel-updated", () => {
      if (busyRef.current) return;
      void hydrate();
    });

    return () => {
      alive = false;
      void unChannel.then((f) => f());
    };
    // ponytail: switching channel resets the agent context (taskIdRef) like an
    // agent switch does; resuming the runtime conversation behind an older
    // channel is the upgrade path.
  }, [agentName, channelId]);

  // Subscribe to token deltas for this agent.
  useEffect(() => {
    const un = listen<ChatDelta>("chat-delta", (e) => {
      if (e.payload.agent !== agentName) return;
      if (e.payload.thinking) {
        thinkingRef.current += e.payload.text;
        setThinking(thinkingRef.current);
      } else {
        streamingRef.current += e.payload.text;
        setStreaming(streamingRef.current);
        // Keep the reasoning visible (collapsed) above the answer once it
        // starts — like DeepSeek's deepthink — rather than dropping it.
      }
    });
    const unHitl = listen<HitlBatchPayload>("hitl-approval-needed", (e) => {
      if (e.payload.agent !== agentName) return;
      setHitlRequests((prev) => [...prev, ...expandBatch(e.payload)]);
    });
    const unChip = listen<ProposalChipPayload>(PROPOSAL_EVENT, (e) => {
      if (e.payload.agent !== agentName) return;
      chipDispatch({ type: "offer", chip: e.payload, agent: agentName });
      setChipSeq((n) => n + 1);
    });
    return () => {
      void un.then((f) => f());
      void unHitl.then((f) => f());
      void unChip.then((f) => f());
      // A chip belongs to one conversation; switching agent drops it.
      chipDispatch({ type: "dismiss" });
    };
  }, [agentName]);

  // Keep the latest content in view, but never move an approval being read.
  useEffect(() => {
    if (!stillWaiting(shownBatchRef.current)) endRef.current?.scrollIntoView({ behavior: "smooth" });
  }, [messages, busy, streaming]);

  // An approval has a countdown, so it must not land off-screen. Show it from its
  // top: a long command must be read from the start. Answering does not move the
  // log: that would put the next card's Allow under a double click.
  useEffect(() => {
    if (stillWaiting(shownBatchRef.current)) return;
    const newest = hitlRequests.length > 0 ? (endRef.current?.previousElementSibling ?? null) : null;
    shownBatchRef.current = newest;
    newest?.scrollIntoView({ block: "start" });
  }, [hitlRequests]);

  async function send() {
    const text = input.trim();
    if (!text || busy) return;
    setInput("");
    // Sending moves the conversation on; the old proposal no longer applies, and
    // an approval left open by a stopped turn must not hold the log.
    chipDispatch({ type: "dismiss" });
    shownBatchRef.current = null;
    setMessages((m) => [...m, { role: "user", text }]);
    setBusy(true);
    streamingRef.current = "";
    thinkingRef.current = "";
    setStreaming("");
    setThinking(null);
    stoppedRef.current = false;
    const taskId = newTaskId();
    currentTaskIdRef.current = taskId;
    try {
      const res = await invoke<ChatReply>("agent_chat_send", {
        name: agentName,
        text,
        taskId,
        contextTaskId: taskIdRef.current,
        channelId: channelId ?? null,
      });
      taskIdRef.current = nextContextTaskId(taskIdRef.current, res);
      // If Stop already committed the partial reply, don't append again.
      if (!stoppedRef.current) {
        const msg: ChatMsg =
          res.ended !== undefined
            ? { role: "error", text: res.ended.split("\n")[0].slice(0, 200) }
            : { role: "agent", text: res.reply, ...usageFields(res.usage) };
        setMessages((m) => [...m, msg]);
      }
    } catch (e) {
      // A stopped turn resolves as a Cancelled result, sometimes via the error
      // path with no body — the partial is already committed, so stay quiet.
      if (!stoppedRef.current) {
        const msg = String(e).split("\n")[0].slice(0, 200);
        setMessages((m) => [...m, { role: "error", text: msg }]);
      }
    } finally {
      setStreaming(null);
      setThinking(null);
      streamingRef.current = "";
      thinkingRef.current = "";
      currentTaskIdRef.current = null;
      setBusy(false);
    }
  }

  async function stop() {
    if (!busy) return;
    // Snapshot whatever streamed so far and commit it as the reply, tagged
    // "stopped", before asking the backend to cancel generation.
    stoppedRef.current = true;
    const partial = streamingRef.current;
    setMessages((m) => [...m, buildStoppedMessage(partial)]);
    setStreaming(null);
    setThinking(null);
    streamingRef.current = "";
    thinkingRef.current = "";
    try {
      await invoke("agent_chat_cancel", { name: agentName });
    } catch {
      // Benign: the turn may have already finished server-side.
    }
  }

  function onKeyDown(e: React.KeyboardEvent<HTMLTextAreaElement>) {
    if (e.key === "Escape" && busy) {
      e.preventDefault();
      void stop();
      return;
    }
    if (e.key === "Escape" && chip.phase !== "none") {
      e.preventDefault();
      chipDispatch({ type: "dismiss" });
      return;
    }
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      void send();
    }
  }

  const idle = messages.length === 0 && !busy && streaming === null && thinking === null;
  const hasAnswer = streaming !== null && streaming.length > 0;
  // Show the dots only before anything (thinking or answer) has streamed.
  const awaitingFirstToken = busy && !hasAnswer && (thinking === null || thinking.length === 0);

  function handleSuggest(text: string) {
    setInput(text);
  }

  function handleTextareaChange(e: React.ChangeEvent<HTMLTextAreaElement>) {
    setInput(e.target.value);
    e.target.style.height = "auto";
    e.target.style.height = Math.min(e.target.scrollHeight, 120) + "px";
  }

  return (
    <div className="chat">
      <div className="chat__log">
        {idle && (
          <div className="chat__empty-wrap">
            <p className="chat__empty">{t("chat.empty", { name: displayName })}</p>
            <div className="chat__suggestions">
              {(["chat.suggest.0", "chat.suggest.1", "chat.suggest.2"] as const).map((k) => (
                <button
                  key={k}
                  className="chat__suggest-btn"
                  onClick={() => handleSuggest(t(k))}
                >
                  {t(k)}
                </button>
              ))}
            </div>
          </div>
        )}
        {messages.map((m, i) => (
          <div
            key={i}
            className={`chat__msg chat__msg--${m.role}${m.stopped ? " chat__msg--stopped" : ""}`}
          >
            {m.role === "agent" ? <Markdown>{m.text}</Markdown> : m.text}
            {m.stopped && <span className="chat__stopped-tag"> · {t("chat.stopped")}</span>}
            {m.role === "agent" && m.modelRef && (
              <div className="chat__route" title={t("chat.route.tip")}>
                ⚡ {m.modelRef}
                {routeLabel(m.routeReason, t) && ` · ${routeLabel(m.routeReason, t)}`}
              </div>
            )}
          </div>
        ))}
        {thinking !== null && thinking.length > 0 && (
          <div className={`chat__think${hasAnswer ? " chat__think--collapsed" : ""}`}>
            <div className="chat__think-label">{t("chat.thinking")}</div>
            <div className="chat__think-scroll" ref={thinkRef}>
              {thinking}
            </div>
          </div>
        )}
        {hasAnswer && (
          <div className="chat__msg chat__msg--agent">
            {streaming}
            <span className="chat__caret" />
          </div>
        )}
        {awaitingFirstToken && (
          <div className="chat__msg chat__msg--agent chat__typing">
            <span className="chat__dot" />
            <span className="chat__dot" />
            <span className="chat__dot" />
          </div>
        )}
        {groupBatches(hitlRequests).map((group) => (
          <div key={group[0].hitl_id} className="hitl-batch">
            {group.length > 1 && (
              <div className="hitl-batch__title">{t("hitl.batchTitle", { n: group.length })}</div>
            )}
            {group.map((req) => (
              // A chat is only open against a running agent, so a profile write
              // made from here always needs the restart to land.
              <HitlCard key={req.hitl_id} request={req} perms={perms} isRunning={true} />
            ))}
          </div>
        ))}
        <div ref={endRef} />
      </div>
      {aboveCompose}
      <ProposalChip key={chipSeq} agentName={agentName} state={chip} dispatch={chipDispatch} />
      <div className="chat__compose">
        <textarea
          className="chat__input"
          value={input}
          onChange={handleTextareaChange}
          onKeyDown={onKeyDown}
          placeholder={t("chat.placeholder", { name: displayName })}
          rows={1}
        />
        {busy ? (
          <button
            className="chat__send chat__stop"
            onClick={() => void stop()}
            title={t("chat.stop")}
          >
            {t("chat.stop")}
          </button>
        ) : (
          <button
            className="chat__send"
            onClick={() => void send()}
            disabled={!input.trim()}
          >
            {t("chat.send")}
          </button>
        )}
      </div>
    </div>
  );
}
