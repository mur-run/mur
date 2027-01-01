// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { LanguageProvider } from "../../i18n";
import { visibleInboxItems } from "./inbox";

const gate = {
  channel_id: "wf", hitl_id: "g1", agent: "mur", risk: "destructive", ts: "2026-01-01T00:00:00Z",
  summary: "echo", action: "echo", note: null,
};
let pending: object[] = [];
let list: () => Promise<unknown> = () => Promise.resolve(pending);
let answer: () => Promise<unknown> = () => Promise.resolve(null);
const invoke = vi.fn((cmd: string, _args?: unknown): Promise<unknown> => {
  if (cmd === "hitl_pending_list") return list();
  if (cmd === "channel_hitl_respond") return answer();
  return Promise.resolve([]);
});
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
// No event ever arrives: a gate parked by another process emits none.
vi.mock("@tauri-apps/api/event", () => ({ listen: () => Promise.resolve(() => {}) }));
vi.mock("../../context/AgentContext", () => ({ useAgents: () => ({ agents: [] }) }));
const { POLL_INTERVAL_MS, useInbox } = await import("./useInbox");
const { NeedsYou } = await import("./NeedsYou");

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: () => "en", setItem: () => {}, removeItem: () => {}, clear: () => {}, key: () => null, length: 0 },
});

/** Wired as DashboardApp wires it. */
function Home() {
  const { items, refresh } = useInbox();
  const [gone, setGone] = useState<ReadonlySet<string>>(new Set());
  return (
    <NeedsYou
      items={visibleInboxItems(items, gone)}
      onRefresh={refresh}
      onDismiss={(it) => setGone((s) => new Set(s).add(`${it.kind}:${it.id}`))}
      onPeekAgent={() => {}}
    />
  );
}
const cards = () => document.querySelectorAll(".hitl-card").length;
const poll = () => act(async () => void (await vi.advanceTimersByTimeAsync(POLL_INTERVAL_MS)));
const deny = () => act(async () => document.querySelector<HTMLElement>(".hitl-card__btn--deny")!.click());

let root: Root;
beforeEach(async () => {
  vi.useFakeTimers();
  pending = [];
  list = () => Promise.resolve(pending);
  answer = () => Promise.resolve(null);
  root = createRoot(document.body.appendChild(document.createElement("div")));
  await act(async () => root.render(<LanguageProvider><Home /></LanguageProvider>));
});
afterEach(async () => {
  await act(async () => root.unmount());
  document.body.innerHTML = "";
  vi.useRealTimers();
});

it("shows an approval parked outside the Hub, and drops it once answered elsewhere", async () => {
  expect(cards()).toBe(0);
  pending = [gate];
  await poll();
  expect(cards()).toBe(1);
  pending = [];
  await poll();
  expect(cards()).toBe(0);
});

it("drops an answered card at once, even while the list still names it", async () => {
  pending = [gate];
  await poll();
  await act(async () => void (await vi.advanceTimersByTimeAsync(1000))); // a new card takes no answer yet
  await deny();
  expect(cards()).toBe(0);
});

it("keeps the card when the answer was not recorded", async () => {
  pending = [gate];
  await poll();
  await act(async () => void (await vi.advanceTimersByTimeAsync(1000)));
  answer = () => Promise.reject("no such request");
  await deny();
  expect(cards()).toBe(1);
  expect(document.body.textContent).toContain("no such request");
});

it("ignores a slow scan that finishes after a newer one", async () => {
  const finish: ((rows: object[]) => void)[] = [];
  list = () => new Promise((resolve) => finish.push(resolve));
  await poll();
  await poll();
  await act(async () => finish[1]([gate]));
  expect(cards()).toBe(1);
  await act(async () => finish[0]([])); // read before the gate was parked
  expect(cards()).toBe(1);
});

it("keeps the cards when a scan fails", async () => {
  pending = [gate];
  await poll();
  list = () => Promise.reject("unreadable");
  await poll();
  expect(cards()).toBe(1);
});
