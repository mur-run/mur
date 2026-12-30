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

// jsdom has no layout: every card is 100 high.
Object.defineProperty(HTMLElement.prototype, "offsetTop", {
  get(this: HTMLElement) {
    return [...this.parentElement!.children].indexOf(this) * 100;
  },
});

let refresh: (ids: string[]) => void = () => {};
const gate = (id: string): InboxItem => ({
  kind: "hitl", id: `wf:${id}`, ts: 0, title: id, subtitle: `run ${id}`, agent: "mur",
  payload: { channel_id: "wf", hitl_id: id, agent: "mur", summary: `run ${id}`, action: `run ${id}`, note: null, risk: "destructive", ts: "" },
});
/** Home drops what was answered from the list, so the next card moves up. */
function Home() {
  const [items, setItems] = useState([gate("g1"), gate("g2")]);
  refresh = (ids) => setItems(ids.map(gate));
  return <NeedsYou items={items} onRefresh={() => setItems((l) => l.slice(1))} onDismiss={() => {}} onPeekAgent={() => {}} />;
}

let root: Root;
beforeEach(async () => {
  vi.useFakeTimers();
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
const approveFirst = (detail = 1) =>
  act(async () => void document.querySelector(".hitl-card__btn--allow")!.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, detail })));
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
