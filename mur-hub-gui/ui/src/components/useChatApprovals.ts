//! Where the chat log goes while approvals wait, and which of them still do.

import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { HitlRequest } from "../types";
import { groupBatches } from "./hitlModel";
import { useSwapGuard } from "./useSwapGuard";

/** How often open cards are checked for an answer given somewhere else. */
const ELSEWHERE_CHECK_MS = 1000;

const REDUCED_MOTION = "(prefers-reduced-motion: reduce)";

interface HitlAnswer {
  hitl_id: string;
  allow: boolean;
}

/** `content` is what the log shows besides the cards. */
export function useChatApprovals(
  agentName: string,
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
  const holds = (r: HitlRequest) => waits(r) && !released.has(r.hitl_id);
  // The batch the log stays on: the oldest that still holds it.
  const heldId = groupBatches(requests).find((g) => g.some(holds))?.[0].hitl_id ?? null;

  const open = requests.some(waits);
  useEffect(() => {
    if (!open) return;
    let live = true;
    let timer: ReturnType<typeof setTimeout>;
    // One at a time: calls to an agent that does not respond must not pile up.
    const next = () => {
      if (live) timer = setTimeout(check, ELSEWHERE_CHECK_MS);
    };
    const check = () => {
      invoke<HitlAnswer[]>("agent_hitl_answers", { name: agentName })
        .then((answers) => {
          if (!live) return;
          // An answer never changes, so without a new one nothing is drawn again.
          setElsewhere((known) =>
            answers.every((a) => known.has(a.hitl_id)) ? known : new Map(answers.map((a) => [a.hitl_id, a.allow])),
          );
        })
        // An agent that cannot be asked says nothing about any card.
        .catch(() => {})
        .finally(next);
    };
    next();
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [open, agentName]);

  const endRef = useRef<HTMLDivElement>(null);
  const batches = useRef(new Map<string, HTMLElement>());
  const shownRef = useRef<string | null>(null);
  const { moved, onClickCapture } = useSwapGuard();
  const { messages, busy, streaming } = content;
  // An approval has a countdown, so it must not land off-screen. Show it from its
  // top, since a long command must be read from the start, and then leave it
  // there. Once nothing holds the log, follow the latest content again.
  useEffect(() => {
    if (heldId === null) {
      if (shownRef.current !== null) moved();
      shownRef.current = null;
      endRef.current?.scrollIntoView({ behavior: window.matchMedia?.(REDUCED_MOTION).matches ? "auto" : "smooth" });
    } else if (heldId !== shownRef.current) {
      shownRef.current = heldId;
      batches.current.get(heldId)?.scrollIntoView({ block: "start" });
      moved();
    }
  }, [heldId, moved, requests, messages, busy, streaming]);

  const requestsRef = useRef(requests);
  requestsRef.current = requests;
  /** The conversation moved on (a new message, or the turn is over). */
  const release = useCallback(() => {
    setReleased(new Set(requestsRef.current.map((r) => r.hitl_id)));
  }, []);
  const settle = useCallback((hitlId: string) => {
    setSettled((s) => (s.has(hitlId) ? s : new Set(s).add(hitlId)));
  }, []);

  return {
    endRef,
    onClickCapture,
    release,
    batchRef: (id: string) => (el: HTMLElement | null) => {
      if (el) batches.current.set(id, el);
      else batches.current.delete(id);
    },
    /** What `HitlCard` needs to know from the rest of the log. */
    cardProps: (req: HitlRequest) => ({
      answeredElsewhere: elsewhere.get(req.hitl_id),
      othersWaiting: requests.some((r) => r.hitl_id !== req.hitl_id && waits(r)),
      onSettled: settle,
    }),
  };
}
