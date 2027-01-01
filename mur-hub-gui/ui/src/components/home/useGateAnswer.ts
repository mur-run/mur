//! The answer to an approval on Home, kept outside its card.

import { useCallback, useEffect, useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { RawHitl } from "./useInbox";

interface Answer {
  busy: boolean;
  err: string | null;
}

const NONE: Answer = { busy: false, err: null };

// Leaving Home unmounts the cards while an answer is still being written. Held
// in the card, `busy` would be lost, and the card that comes back would take a
// second, opposite answer.
const answers = new Map<string, Answer>();
const listeners = new Set<() => void>();

function set(key: string, answer: Answer) {
  if (answer === NONE) answers.delete(key);
  else answers.set(key, answer);
  listeners.forEach((l) => l());
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}

/** `onResolved` runs once the answer is recorded, also when the card is gone by then. */
export function useGateAnswer(raw: RawHitl, onResolved: () => void) {
  const { channel_id: channelId, hitl_id: hitlId } = raw;
  const key = `${channelId}:${hitlId}`;
  const answer = useSyncExternalStore(subscribe, () => answers.get(key) ?? NONE);

  // An error the reader has seen goes with the card. One that comes while the
  // card is away is kept, and shown when it is back.
  useEffect(() => () => {
    if (!answers.get(key)?.busy) answers.delete(key);
  }, [key]);

  const respond = useCallback(
    async (allow: boolean) => {
      if (answers.get(key)?.busy) return;
      set(key, { busy: true, err: null });
      try {
        await invoke("channel_hitl_respond", { channelId, hitlId, allow, reason: null });
      } catch (e) {
        set(key, { busy: false, err: String(e) });
        return;
      }
      // First the card goes, then its buttons would work again.
      onResolved();
      set(key, NONE);
    },
    [key, channelId, hitlId, onResolved],
  );

  return { ...answer, respond };
}
