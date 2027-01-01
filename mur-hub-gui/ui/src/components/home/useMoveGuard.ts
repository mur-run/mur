//! Keeps a click on Home from answering an approval that has just moved.

import { useCallback, useLayoutEffect, useRef, type MouseEvent } from "react";
import { useSwapGuard } from "../useSwapGuard";

/** Fewer pixels than this are a remainder, not a move: scrolling may round to whole ones. */
const MOVE_PX = 1;

interface Seen {
  /** Where each button was on the screen. */
  buttons: Map<Element, { left: number; top: number }>;
  /** Where the cards, and the parts of the page, started in what is scrolled. */
  starts: Map<Element, number>;
  scrollTop: number;
  /** The end of what could be seen, and how far down the page could be scrolled. */
  bottom: number;
  maxScroll: number;
}

const NOTHING: Seen = { buttons: new Map(), starts: new Map(), scrollTop: 0, bottom: 0, maxScroll: 0 };

/** What scrolls the list. */
const pageOf = (list: Element) => list.closest(".home-page") ?? document.documentElement;

const near = (a: number, b: number) => Math.abs(a - b) < MOVE_PX;

/** Was it the reader who scrolled? The browser does it too: to keep its place when
 *  something in view or above it changes its size, and when the page gets too
 *  short. What changes further down scrolls nothing. */
function readerScrolled(before: Seen, now: Seen) {
  const cutShort = now.maxScroll < before.maxScroll && now.scrollTop > now.maxScroll - MOVE_PX;
  return !cutShort && [...before.starts].every(([el, was]) => was >= before.bottom || near(now.starts.get(el) ?? was, was));
}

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
      seen.current = NOTHING;
      return;
    }
    const page = pageOf(list);
    const { scrollTop, clientHeight, scrollHeight } = page;
    const now: Seen = { buttons: new Map(), starts: new Map(), scrollTop, bottom: scrollTop + clientHeight, maxScroll: scrollHeight - clientHeight };
    for (const el of [...page.children, ...list.children]) {
      const [was, start] = [before?.starts.get(el), el.getBoundingClientRect().top + scrollTop];
      // A remainder is not taken over, here and below: many of them are a move.
      now.starts.set(el, was !== undefined && near(start, was) ? was : start);
    }
    const scrolled = before && readerScrolled(before, now) ? scrollTop - before.scrollTop : 0;
    for (const button of list.querySelectorAll(".hitl-card__actions button")) {
      const { left, top } = button.getBoundingClientRect();
      const was = before?.buttons.get(button);
      const stayed = was && near(left, was.left) && near(top, was.top - scrolled);
      now.buttons.set(button, stayed ? { left: was.left, top: was.top - scrolled } : { left, top });
      // When Home was just opened, nothing was there to aim at.
      if (before && !stayed) moved(button);
    }
    seen.current = now;
  }, [moved]);

  // Each time Home is drawn, also for what is below the list.
  useLayoutEffect(look);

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
