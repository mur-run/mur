// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { LanguageProvider } from "../../i18n";
import type { InboxItem } from "./inbox";

const invoke = vi.fn((_cmd: string, _args?: unknown): Promise<unknown> => Promise.resolve(null));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
const { NeedsYou } = await import("./NeedsYou");

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: () => "en", setItem: () => {}, removeItem: () => {}, clear: () => {}, key: () => null, length: 0 },
});

// jsdom has no layout. Here a card is 100 high, its text wraps to 60 more in a
// narrow window, and an error adds 50. The buttons come after the text. `gap` is
// above the second card, and `below` is where the part after the list starts.
const START = { narrow: false, left: 0, nudge: 0, gap: 0, below: 400, scrollTop: 0, scrollHeight: 1000, clientHeight: 300 };
const layout = { ...START };
const cardHeight = (card: Element) => 100 + (layout.narrow ? 60 : 0) + (card.querySelector(".home-card__err") ? 50 : 0);
HTMLElement.prototype.getBoundingClientRect = function (this: HTMLElement) {
  const cards = [...document.querySelectorAll(".home-card")];
  const card = cards.findIndex((c) => c.contains(this));
  let top = this.id === "below" ? layout.below : 0;
  if (card >= 0) top = cards.slice(0, card).reduce((h, c) => h + cardHeight(c), layout.nudge) + (card > 0 ? layout.gap : 0);
  if (card >= 0 && this !== cards[card]) top += layout.narrow ? 110 : 50;
  return new DOMRect(layout.left, top - layout.scrollTop, 80, 28);
};
for (const key of ["scrollTop", "scrollHeight", "clientHeight"] as const) {
  Object.defineProperty(HTMLElement.prototype, key, { configurable: true, get: () => layout[key] });
}
const observers = new Set<{ report: () => void; targets: Set<Element> }>();
globalThis.ResizeObserver = class {
  private entry;
  constructor(cb: ResizeObserverCallback) { this.entry = { report: () => cb([], this), targets: new Set<Element>() }; }
  observe(el: Element) { this.entry.targets.add(el); observers.add(this.entry); }
  unobserve() {}
  disconnect() { observers.delete(this.entry); }
};
/** The browser reports a new size of the list, or of what `selector` names. */
const resized = (selector = ".home-cards") =>
  act(async () => observers.forEach((o) => { if (o.targets.has(document.querySelector(selector)!)) o.report(); }));
const scrolled = () => act(async () => void document.querySelector(".home-page")!.dispatchEvent(new Event("scroll")));
const wait = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));

let refresh: (ids: string[]) => void = () => {};
const gate = (id: string): InboxItem => ({
  kind: "hitl", id: `wf:${id}`, ts: 0, title: id, subtitle: `run ${id}`, agent: "mur",
  payload: { channel_id: "wf", hitl_id: id, agent: "mur", summary: `run ${id}`, action: `run ${id}`, note: null, risk: "destructive", ts: "" },
});
/** Home drops what was answered from the list, so the next card moves up. */
function Home() {
  const [items, setItems] = useState([gate("g1"), gate("g2")]);
  refresh = (ids) => setItems(ids.map(gate));
  return (
    <div className="home-page">
      <NeedsYou items={items} incomplete={false} onRefresh={() => setItems((l) => l.filter((i) => !approved().includes((i.payload as { hitl_id: string }).hitl_id)))} onDismiss={() => {}} onPeekAgent={() => {}} />
      <section id="below" />
    </div>
  );
}

let root: Root;
beforeEach(async () => {
  vi.useFakeTimers();
  Object.assign(layout, START);
  root = createRoot(document.body.appendChild(document.createElement("div")));
  await act(async () => root.render(<LanguageProvider><Home /></LanguageProvider>));
});
afterEach(async () => {
  await act(async () => root.unmount());
  invoke.mockClear();
  document.body.innerHTML = "";
  vi.useRealTimers();
});

/** `detail` is 1 for a click and 0 for a key. */
const approve = (card: number, detail = 1) =>
  act(async () => void document.querySelectorAll(".hitl-card__btn--allow")[card].dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, detail })));
const approveFirst = (detail = 1) => approve(0, detail);
const approved = () => invoke.mock.calls.filter(([c]) => c === "channel_hitl_respond").map(([, a]) => (a as { hitlId: string }).hitlId);

it("a click approves one card, not the one that takes its place", async () => {
  await approveFirst();
  await approveFirst();
  expect(approved()).toEqual(["g1"]);
  await act(async () => vi.advanceTimersByTime(1000));
  await approveFirst();
  expect(approved()).toEqual(["g1", "g2"]);
});

it("a card added below does not hold back the buttons above it", async () => {
  await act(async () => refresh(["g1", "g3", "g2"]));
  await approveFirst();
  expect(approved()).toEqual(["g1"]);
});

it("a card added on top holds back a click, but not a key", async () => {
  await act(async () => refresh(["g0", "g1", "g2"]));
  await approveFirst();
  expect(approved()).toEqual([]);
  await approveFirst(0);
  expect(approved()).toEqual(["g0"]);
});

it("the first card to appear pushes the page down, so it holds back a click", async () => {
  await act(async () => refresh([]));
  await act(async () => vi.advanceTimersByTime(1000));
  await act(async () => refresh(["g3"]));
  await approveFirst();
  expect(approved()).toEqual([]);
});

/** The first answer cannot be recorded, so its card shows why. */
const failFirst = async () => {
  invoke.mockImplementationOnce(() => Promise.reject("no such request"));
  await approve(0);
  expect(document.querySelectorAll(".home-card__err")).toHaveLength(1);
  invoke.mockClear();
};

it("an error in one card holds back the card it pushes down, but not its own", async () => {
  await failFirst();
  await resized();
  await approve(1);
  expect(approved()).toEqual([]);
  await approve(1, 0);
  expect(approved()).toEqual(["g2"]);
  await approve(0);
  expect(approved()).toEqual(["g2", "g1"]);
});

it("the card that was pushed down takes a click again after 800 ms", async () => {
  await failFirst();
  await resized();
  await wait(799);
  await approve(1);
  expect(approved()).toEqual([]);
  await wait(1);
  await approve(1);
  expect(approved()).toEqual(["g2"]);
});

it("holds back a click that comes before the new size is reported", async () => {
  await failFirst();
  await approve(1);
  expect(approved()).toEqual([]);
});

it("an error that goes away holds back the card that moves up", async () => {
  await failFirst();
  await resized();
  await wait(1000);
  let recorded: (v: null) => void = () => {};
  invoke.mockImplementationOnce(() => new Promise((resolve) => (recorded = resolve)));
  await approve(0);
  await resized();
  await approve(1);
  expect(approved()).toEqual(["g1"]);
  await act(async () => recorded(null)); // an answer outlives its card, and so this test
});

it("text that wraps differently holds back the buttons it moves inside the first card", async () => {
  layout.narrow = true;
  await resized();
  await approve(0);
  expect(approved()).toEqual([]);
});

it("a list that moves sideways with the window holds back a click", async () => {
  layout.left = -150;
  await resized(".home-page");
  layout.left = 0;
  await wait(1000);
  await resized(".home-page");
  await approve(0);
  expect(approved()).toEqual([]);
});

it("a new size that moves nothing holds back nothing", async () => {
  layout.scrollHeight = 1400;
  await resized();
  await approve(1);
  expect(approved()).toEqual(["g2"]);
});

it("the reader's own scrolling holds back nothing, reported or not", async () => {
  layout.scrollTop = 40;
  await scrolled();
  await approve(1);
  layout.scrollTop = 80;
  await approve(0);
  expect(approved()).toEqual(["g2", "g1"]);
});

it("a new size after the reader has scrolled holds back nothing that stayed", async () => {
  layout.scrollTop = 40;
  await scrolled();
  layout.scrollHeight = 1400;
  await resized();
  await approve(1);
  expect(approved()).toEqual(["g2"]);
});

it("a page that gets shorter and scrolls by itself holds back a click", async () => {
  layout.scrollTop = 100;
  await scrolled();
  Object.assign(layout, { scrollTop: 60, scrollHeight: 360 });
  await scrolled();
  await approve(0);
  expect(approved()).toEqual([]);
});

it("the browser's own scrolling holds back a click, though the page is as long as before", async () => {
  // Between the cards 60 more, below them 60 less: the second card keeps its place.
  Object.assign(layout, { gap: 60, scrollTop: 60 });
  await scrolled();
  await approve(0);
  expect(approved()).toEqual([]);
  await approve(1);
  expect(approved()).toEqual(["g2"]);
});

it("the reader may scroll while something out of view changes its size", async () => {
  for (let i = 1; i <= 5; i++) {
    Object.assign(layout, { below: 400 + i * 30, scrollHeight: 1000 + i * 30, scrollTop: i * 10 });
    await scrolled();
  }
  await approve(0);
  expect(approved()).toEqual(["g1"]);
});

it("scrolling long before a card moves does not hold back a card that stayed", async () => {
  layout.scrollTop = 40;
  await scrolled();
  await wait(1000);
  layout.gap = 60;
  await resized();
  await approve(1);
  expect(approved()).toEqual([]);
  await approve(0);
  expect(approved()).toEqual(["g1"]);
});

it("many small moves are a move", async () => {
  for (let i = 1; i <= 4; i++) {
    layout.nudge = i * 0.4;
    await resized();
  }
  await approve(0);
  expect(approved()).toEqual([]);
});

it("many small scrolls are not a move", async () => {
  for (let i = 1; i <= 10; i++) {
    layout.scrollTop = i * 0.4;
    await scrolled();
  }
  await approve(0);
  expect(approved()).toEqual(["g1"]);
});

it("stops watching when the last card is gone, and starts again with the next one", async () => {
  expect(observers.size).toBe(1);
  await act(async () => refresh([]));
  expect(observers.size).toBe(0);
  await act(async () => refresh(["g3", "g4"]));
  await wait(1000);
  layout.gap = 60;
  await resized();
  layout.gap = 0;
  await approve(1);
  expect(approved()).toEqual([]);
});
