import { useCallback, useRef, type MouseEvent } from "react";

/** How long an approval card's buttons ignore clicks after the card moved; the
 *  same wait murmur gives its decision keys (`SWAP_GUARD`). */
const SWAP_GUARD_MS = 800;

/** A click that lands on a card just after it moved was aimed at what was there
 *  before, so it may not answer. Nor may a double click answer twice: a run of
 *  clicks in one place (`detail` counts them) presses one button at most. A key
 *  press (`detail` 0) is for the button that has the focus, wherever that is. */
export function useSwapGuard() {
  const movedAt = useRef(new WeakMap<Element, number>());
  const pressed = useRef(false);
  /** `el` moved: a card, or what holds the cards. */
  const moved = useCallback((el: Element) => void movedAt.current.set(el, performance.now()), []);
  const onClickCapture = useCallback((e: MouseEvent) => {
    if (e.detail === 0) return;
    if (e.detail === 1) pressed.current = false;
    const button = (e.target as Element).closest(".hitl-card__actions button, .hitl-card__grant button");
    if (!button) return;
    let justMoved = false;
    for (let el: Element | null = button; el; el = el.parentElement) {
      justMoved ||= performance.now() - (movedAt.current.get(el) ?? -Infinity) < SWAP_GUARD_MS;
    }
    if (!pressed.current && !justMoved) {
      pressed.current = true;
      return;
    }
    e.preventDefault();
    e.stopPropagation();
  }, []);
  return { moved, onClickCapture };
}
