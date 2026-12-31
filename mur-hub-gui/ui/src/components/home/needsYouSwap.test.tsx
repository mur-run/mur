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
// narrow window, and an error adds 50. The buttons come after the text.
const layout = { narrow: false, left: 0, scrollTop: 0, scrollHeight: 1000 };
const cardHeight = (card: Element) => 100 + (layout.narrow ? 60 : 0) + (card.querySelector(".home-card__err") ? 50 : 0);
HTMLElement.prototype.getBoundingClientRect = function (this: HTMLElement) {
  const cards = [...document.querySelectorAll(".home-card")];
  const above = cards.slice(0, cards.findIndex((c) => c.contains(this))).reduce((h, c) => h + cardHeight(c), 0);
  return new DOMRect(layout.left, above + (layout.narrow ? 110 : 50) - layout.scrollTop, 80, 28);
};
for (const key of ["scrollTop", "scrollHeight"] as const) {
  Object.defineProperty(HTMLElement.prototype, key, { configurable: true, get: () => layout[key] });
}
const observers = new Set<() => void>();
globalThis.ResizeObserver = class {
  private report: () => void;
  constructor(cb: ResizeObserverCallback) { this.report = () => cb([], this); }
  observe() { observers.add(this.report); }
  unobserve() {}
  disconnect() { observers.delete(this.report); }
};
/** The browser reports a new size. */
const resized = () => act(async () => observers.forEach((report) => report()));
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
      <NeedsYou items={items} onRefresh={() => setItems((l) => l.filter((i) => !approved().includes((i.payload as { hitl_id: string }).hitl_id)))} onDismiss={() => {}} onPeekAgent={() => {}} />
    </div>
  );
}

let root: Root;
beforeEach(async () => {
  vi.useFakeTimers();
  Object.assign(layout, { narrow: false, left: 0, scrollTop: 0, scrollHeight: 1000 });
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
  invoke.mockImplementationOnce(() => new Promise(() => {}));
  await approve(0);
  await resized();
  await approve(1);
  expect(approved()).toEqual(["g1"]);
});

it("text that wraps differently holds back the buttons it moves inside the first card", async () => {
  layout.narrow = true;
  await resized();
  await approve(0);
  expect(approved()).toEqual([]);
});

it("a list that moves sideways holds back a click", async () => {
  layout.left = -150;
  await resized();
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
  Object.assign(layout, { scrollTop: 60, scrollHeight: 960 });
  await scrolled();
  await approve(0);
  expect(approved()).toEqual([]);
});

it("stops watching when the last card is gone", async () => {
  expect(observers.size).toBe(1);
  await act(async () => refresh([]));
  expect(observers.size).toBe(0);
});
