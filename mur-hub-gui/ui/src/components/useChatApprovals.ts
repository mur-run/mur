//! Where the chat log goes while approvals wait, and which of them still do.

import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { HitlRequest } from "../types";
import { useSwapGuard } from "./useSwapGuard";

/** How often open cards are checked for an answer given somewhere else. */
const ELSEWHERE_CHECK_MS = 1000;

/** How often the look after the last card closed is tried before giving up: a
 *  brief failure must not hide an answer, but an agent that is gone stays gone. */
const LAST_LOOK_TRIES = 10;

const REDUCED_MOTION = "(prefers-reduced-motion: reduce)";

interface HitlAnswer {
  hitl_id: string;
  allow: boolean;
}

/** Where `card` is in the visible part of the log. */
function place(card: Element, log: Element) {
  const [c, l] = [card.getBoundingClientRect(), log.getBoundingClientRect()];
  return { top: c.top - l.top, whole: c.top >= l.top && c.bottom <= l.bottom, any: c.bottom > l.top && c.top < l.bottom };
}

/** `chat` names the conversation; `content` is what the log shows besides the cards. */
export function useChatApprovals(
  agentName: string,
  chat: string,
  requests: HitlRequest[],
  content: { messages: unknown; busy: boolean; streaming: string | null },
) {
  // Cards that no longer wait, however they ended.
  const [settled, setSettled] = useState<ReadonlySet<string>>(new Set());
  // Cards the conversation has moved past: they may wait, but hold nothing.
  const [released, setReleased] = useState<ReadonlySet<string>>(new Set());
  // Answers given in another window, in murmur or from the CLI: id → allowed.
  const [elsewhere, setElsewhere] = useState<ReadonlyMap<string, boolean>>(new Map());

  const waits = (r: HitlRequest) => !r.auto_allowed && !settled.has(r.hitl_id);
  // The card the log stays on: the oldest that still holds it.
  const heldId = requests.find((r) => waits(r) && !released.has(r.hitl_id))?.hitl_id ?? null;

  const open = requests.some(waits);
  const wasOpen = useRef(false);
  useEffect(() => {
    // One more look after the last card closed: an answer given just before the
    // time ran out must not stay shown as "no answer".
    if (!open && !wasOpen.current) return;
    wasOpen.current = open;
    let live = true;
    let timer: ReturnType<typeof setTimeout>;
    let triesLeft = LAST_LOOK_TRIES;
    // One at a time: calls to an agent that does not respond must not pile up.
    const next = () => {
      if (live) timer = setTimeout(check, ELSEWHERE_CHECK_MS);
    };
    const check = () => {
      invoke<HitlAnswer[]>("agent_hitl_answers", { name: agentName })
        .then((answers) => {
          if (!live) return;
          triesLeft = 0;
          // An answer never changes, so without a new one nothing is drawn again.
          setElsewhere((known) =>
            answers.every((a) => known.has(a.hitl_id)) ? known : new Map(answers.map((a) => [a.hitl_id, a.allow])),
          );
        })
        // An agent that cannot be asked says nothing about any card.
        .catch(() => {})
        .finally(() => {
          triesLeft -= 1;
          if (open || triesLeft > 0) next();
        });
    };
    if (open) next();
    else check();
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [open, agentName]);

  const logRef = useRef<HTMLDivElement>(null);
  const endRef = useRef<HTMLDivElement>(null);
  const cards = useRef(new Map<string, HTMLElement>());
  const shownRef = useRef<string | null>(null);
  // Where the held card was when the log last came to rest; null when out of sight.
  const restRef = useRef<number | null>(null);
  const { moved, onClickCapture } = useSwapGuard();
  const { messages, busy, streaming } = content;
  const rest = useCallback(() => {
    const card = cards.current.get(shownRef.current ?? "");
    const at = card && logRef.current ? place(card, logRef.current) : null;
    // The log scrolls in whole pixels. Taking the remainder for a move by the
    // reader would let the card creep away as the text grows.
    if (at?.any && restRef.current !== null && Math.abs(at.top - restRef.current) < 1) return;
    restRef.current = at?.any ? at.top : null;
  }, []);
  // An approval has a countdown, so it must not land off-screen. Show it from its
  // top, since a long command must be read from the start, and then keep it
  // there, also when a reply grows above it. Once nothing holds the log, follow
  // the latest content again.
  useLayoutEffect(() => {
    const log = logRef.current;
    if (!log) return;
    if (heldId === null) {
      if (shownRef.current !== null) moved(log);
      shownRef.current = null;
      endRef.current?.scrollIntoView({ behavior: window.matchMedia?.(REDUCED_MOTION).matches ? "auto" : "smooth" });
      return;
    }
    const card = cards.current.get(heldId);
    if (!card) return;
    const at = place(card, log);
    if (heldId !== shownRef.current) {
      shownRef.current = heldId;
      if (!at.whole) {
        card.scrollIntoView({ block: "start" });
        moved(log);
      }
      rest();
    } else if (restRef.current !== null) {
      log.scrollTop += at.top - restRef.current;
    }
  }, [heldId, moved, rest, requests, messages, busy, streaming]);

  /** A card grew or shrank by itself. Keep the held card where it is if that is
   *  below; any other card further down has moved under the pointer. */
  const resized = useCallback((hitlId: string) => {
    const log = logRef.current;
    const card = cards.current.get(hitlId);
    if (!log || !card) return;
    const below = (a: Element, b: Element) => !!(b.compareDocumentPosition(a) & Node.DOCUMENT_POSITION_FOLLOWING);
    const held = cards.current.get(shownRef.current ?? "");
    let steady = false;
    if (held && below(held, card) && restRef.current !== null) {
      log.scrollTop += place(held, log).top - restRef.current;
      // The log may be unable to scroll that far.
      steady = Math.abs(place(held, log).top - restRef.current) < 1;
    }
    for (const el of cards.current.values()) {
      if (!below(el, card)) continue;
      if (steady && held && (el === held || below(el, held))) continue;
      moved(el);
    }
  }, [moved]);

  const latest = useRef({ chat, requests });
  latest.current = { chat, requests };
  /** The conversation `of` moved on: a new message, or its turn is over. */
  const release = useCallback((of: string) => {
    if (of !== latest.current.chat) return;
    setReleased(new Set(latest.current.requests.map((r) => r.hitl_id)));
  }, []);
  const settle = useCallback((hitlId: string) => {
    setSettled((s) => (s.has(hitlId) ? s : new Set(s).add(hitlId)));
  }, []);

  return {
    endRef,
    release,
    /** For the log itself. */
    logProps: { ref: logRef, onClickCapture, onScroll: rest },
    cardRef: (id: string) => (el: HTMLElement | null) => {
      if (el) cards.current.set(id, el);
      else cards.current.delete(id);
    },
    /** What `HitlCard` needs to know from the rest of the log. */
    cardProps: (req: HitlRequest) => ({
      answeredElsewhere: elsewhere.get(req.hitl_id),
      othersWaiting: requests.some((r) => r.hitl_id !== req.hitl_id && waits(r)),
      onSettled: settle,
      onResized: resized,
    }),
  };
}
