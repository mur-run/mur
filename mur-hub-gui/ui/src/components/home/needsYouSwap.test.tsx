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

const gate = (id: string): InboxItem => ({
  kind: "hitl", id: `wf:${id}`, ts: 0, title: id, subtitle: `run ${id}`, agent: "mur",
  payload: { channel_id: "wf", hitl_id: id, agent: "mur", summary: `run ${id}`, action: `run ${id}`, note: null, risk: "destructive", ts: "" },
});
/** Home drops what was answered from the list, so the next card moves up. */
function Home() {
  const [items, setItems] = useState([gate("g1"), gate("g2")]);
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
  document.body.innerHTML = "";
  vi.useRealTimers();
});

it("a double click approves one card, not the one that takes its place", async () => {
  const approveFirst = () => act(async () => document.querySelector<HTMLButtonElement>(".hitl-card__btn--allow")!.click());
  const approved = () => invoke.mock.calls.filter(([c]) => c === "channel_hitl_respond").map(([, a]) => (a as { hitlId: string }).hitlId);
  await act(async () => vi.advanceTimersByTime(1000));
  await approveFirst();
  await approveFirst();
  expect(approved()).toEqual(["g1"]);
  await act(async () => vi.advanceTimersByTime(1000));
  await approveFirst();
  expect(approved()).toEqual(["g1", "g2"]);
});
