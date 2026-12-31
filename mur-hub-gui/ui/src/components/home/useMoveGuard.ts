//! Keeps a click on Home from answering an approval that has just moved.

import { useCallback, useLayoutEffect, useRef, type MouseEvent } from "react";
import { useSwapGuard } from "../useSwapGuard";

/** Fewer pixels than this are a remainder, not a move: scrolling may round to whole ones. */
const MOVE_PX = 1;

interface Seen {
  /** Where each button was on the screen. */
  at: Map<Element, { left: number; top: number }>;
  size: string;
  scrollTop: number;
}

/** What scrolls the list. */
const pageOf = (list: Element) => list.closest(".home-page") ?? document.documentElement;

/** For the list of cards (`listRef`) and what holds it (`onClickCapture`). The
 *  buttons are compared, not their cards: text that wraps differently moves them
 *  inside a card that stays where it is. */
export function useMoveGuard(items: readonly unknown[]) {
  const { moved, onClickCapture: guardClick } = useSwapGuard();
  const listRef = useRef<HTMLDivElement>(null);
  const seen = useRef<Seen | null>(null);

  const look = useCallback(() => {
    const list = listRef.current;
    const before = seen.current;
    if (!list) {
      seen.current = { at: new Map(), size: "", scrollTop: 0 };
      return;
    }
    const page = pageOf(list);
    const { scrollTop } = page;
    const size = `${page.clientWidth}x${page.clientHeight}/${page.scrollHeight}`;
    // In a page that kept its size, scrolling is the reader's and moves nothing.
    // One that got shorter may have scrolled by itself.
    const scrolled = before?.size === size ? scrollTop - before.scrollTop : 0;
    const at: Seen["at"] = new Map();
    for (const button of list.querySelectorAll(".hitl-card__actions button")) {
      const { left, top } = button.getBoundingClientRect();
      at.set(button, { left, top });
      if (!before) continue; // Home was just opened: nothing was there to aim at.
      const was = before.at.get(button);
      if (!was || Math.abs(left - was.left) >= MOVE_PX || Math.abs(top + scrolled - was.top) >= MOVE_PX) moved(button);
    }
    seen.current = { at, size, scrollTop };
  }, [moved]);

  useLayoutEffect(look, [look, items]);

  // A card, or the window, can change its size without a change of the items.
  const empty = items.length === 0;
  useLayoutEffect(() => {
    const list = listRef.current;
    if (empty || !list) return;
    const page = pageOf(list);
    const watch = new ResizeObserver(look);
    watch.observe(list);
    watch.observe(page);
    page.addEventListener("scroll", look, { passive: true });
    return () => {
      watch.disconnect();
      page.removeEventListener("scroll", look);
    };
  }, [look, empty]);

  /** Looks once more first: a click can come before a new size is reported. */
  const onClickCapture = useCallback((e: MouseEvent) => {
    look();
    guardClick(e);
  }, [look, guardClick]);

  return { listRef, onClickCapture };
}
