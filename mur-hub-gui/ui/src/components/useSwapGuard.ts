import { useCallback, useRef, type MouseEvent } from "react";

/** How long an approval card's buttons ignore clicks after the cards moved; the
 *  same wait murmur gives its decision keys (`SWAP_GUARD`). */
const SWAP_GUARD_MS = 800;

/** A click that lands on a card just after it moved was aimed at what was there
 *  before: the second half of a double click must not answer the next card. */
export function useSwapGuard() {
  const movedAt = useRef(-Infinity);
  const moved = useCallback(() => {
    movedAt.current = performance.now();
  }, []);
  const onClickCapture = useCallback((e: MouseEvent) => {
    if (performance.now() - movedAt.current >= SWAP_GUARD_MS) return;
    if (!(e.target as Element).closest(".hitl-card__actions button, .hitl-card__grant button")) return;
    e.preventDefault();
    e.stopPropagation();
  }, []);
  return { moved, onClickCapture };
}
