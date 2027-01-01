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

/** Fewer pixels than this are a remainder, not a move: scrolling may round to whole ones. */
const MOVE_PX = 1;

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

const sizeOf = (log: Element) => `${log.clientWidth}x${log.clientHeight}`;

/** Looked up in the page: while React draws the log, refs to the cards may be unset. */
const cardsIn = (log: Element) => [...log.querySelectorAll<HTMLElement>("[data-hitl-id]")];
const cardIn = (log: Element, id: string | null) => cardsIn(log).find((el) => el.dataset.hitlId === id);

/** `chat` names the conversation; `content` is what the log follows besides the cards. */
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
  const shownRef = useRef<string | null>(null);
  // Where the cards were when the log last came to rest.
  const seen = useRef(new Map<Element, ReturnType<typeof place>>());
  const seenSize = useRef("");
  const seenTop = useRef(0);
  const { moved, onClickCapture } = useSwapGuard();
  const { messages, busy, streaming } = content;
  const rest = useCallback(() => {
    const log = logRef.current;
    if (!log) return;
    const before = seen.current;
    seenSize.current = sizeOf(log);
    seenTop.current = log.scrollTop;
    seen.current = new Map(cardsIn(log).map((el) => {
      const [was, at] = [before.get(el), place(el, log)];
      // Taking the remainder for a move by the reader would let the card creep
      // away as the text grows.
      return [el, was && Math.abs(at.top - was.top) < MOVE_PX ? { ...at, top: was.top } : at];
    }));
  }, []);
  /** How far a card went since then; NaN for a new one, which was nowhere before. */
  const shift = useCallback((el: Element, log: Element) => place(el, log).top - (seen.current.get(el)?.top ?? NaN), []);
  /** Cards that are not where they were take no click for a while. */
  const guard = useCallback((log: Element) => {
    for (const el of cardsIn(log)) if (Math.abs(shift(el, log)) >= MOVE_PX) moved(el);
    rest();
  }, [moved, rest, shift]);
  /** Did a new size of the log leave `card` where it was in the content? Then only
   *  scrolling moved it on the screen, and that may have been the reader's. */
  const onlyScrolled = useCallback((card: Element, log: Element) => {
    const inContent = shift(card, log) + log.scrollTop - seenTop.current;
    return sizeOf(log) !== seenSize.current && Math.abs(inContent) < MOVE_PX;
  }, [shift]);
  /** The log, or a card in it, was drawn again or has a new size. Whatever changed,
   *  keep the held card where it is, unless that takes back what the reader
   *  scrolled; one that moved all the same is guarded. */
  const drawn = useCallback(() => {
    const log = logRef.current;
    if (!log) return;
    const held = cardIn(log, shownRef.current);
    if (held && seen.current.get(held)?.any && !onlyScrolled(held, log)) log.scrollTop += shift(held, log);
    guard(log);
  }, [guard, onlyScrolled, shift]);
  /** A log that gets taller at its end scrolls by itself, and that may be reported
   *  before the new size is. Only guard then: the reader may be scrolling too. */
  const onScroll = useCallback(() => {
    const log = logRef.current;
    if (log && sizeOf(log) !== seenSize.current) guard(log);
    else rest();
  }, [guard, rest]);
  // The window, or what is below the log, can change its size without drawing it.
  useLayoutEffect(() => {
    if (!logRef.current) return;
    const watch = new ResizeObserver(drawn);
    watch.observe(logRef.current);
    return () => watch.disconnect();
  }, [drawn]);
  // Cards left over from an earlier turn hold nothing. The next reply pushes them
  // on for as long as it runs, and they must not be out of reach all that time. A
  // new size of the log is over soon, so that guards them too.
  useLayoutEffect(() => {
    const log = logRef.current;
    if (log && shownRef.current === null && sizeOf(log) === seenSize.current) rest();
    else drawn();
  });
  // An approval has a countdown, so it must not land off-screen. Show it from its
  // top, since a long command must be read from the start. Once nothing holds the
  // log, follow the latest content again.
  useLayoutEffect(() => {
    const log = logRef.current;
    if (!log) return;
    if (heldId === null) {
      if (shownRef.current !== null) moved(log);
      shownRef.current = null;
      endRef.current?.scrollIntoView({ behavior: window.matchMedia?.(REDUCED_MOTION).matches ? "auto" : "smooth" });
      return;
    }
    const card = cardIn(log, heldId);
    if (!card || heldId === shownRef.current) return;
    shownRef.current = heldId;
    if (place(card, log).whole) return;
    card.scrollIntoView({ block: "start" });
    moved(log);
    rest();
  }, [heldId, moved, rest, requests, messages, busy, streaming]);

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
    logProps: { ref: logRef, onClickCapture, onScroll },
    /** What `HitlCard` needs to know from the rest of the log. */
    cardProps: (req: HitlRequest) => ({
      answeredElsewhere: elsewhere.get(req.hitl_id),
      othersWaiting: requests.some((r) => r.hitl_id !== req.hitl_id && waits(r)),
      onSettled: settle,
      onResized: drawn,
    }),
  };
}
