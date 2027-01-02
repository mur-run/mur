// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { LanguageProvider } from "../../i18n";
import { hitlEn } from "../../i18n/hitl";
import type { RawHitl } from "./useInbox";

const gate: RawHitl = {
  channel_id: "wf-1",
  hitl_id: "h1",
  agent: "mur",
  action: "rm -rf ~/data",
  note: "Run the tests",
  risk: "destructive",
  ts: "2026-12-30T00:00:00Z",
};
let gates = [gate];
const invoke = vi.fn((cmd: string, _args?: unknown): Promise<unknown> => {
  if (cmd === "panel_sessions") return Promise.resolve([{ pid: 1, agent: "mur", cwd: "/" }]);
  if (cmd === "panel_activities") return Promise.resolve({ channels: [], hitl: gates });
  if (cmd === "panel_recommend_input") return Promise.resolve({ input_driven: false, items: [] });
  return Promise.resolve(null);
});
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: () => Promise.resolve(() => {}) }));

const { NeedsYou } = await import("./NeedsYou");
const { hitlToItem } = await import("./useInbox");
const { PanelWindow } = await import("../panel/PanelWindow");

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: () => "en", setItem: () => {}, removeItem: () => {}, clear: () => {}, key: () => null, length: 0 },
});

let root: Root;
const host = document.body.appendChild(document.createElement("div"));
const show = (node: ReactNode) => {
  root = createRoot(host);
  return act(async () => root.render(<LanguageProvider>{node}</LanguageProvider>));
};
const home = (raw: RawHitl) =>
  show(<NeedsYou items={[hitlToItem(raw, "en")!]} incomplete={false} onRefresh={() => {}} onDismiss={() => {}} onPeekAgent={() => {}} />);
const button = (text: string) => [...host.querySelectorAll("button")].find((b) => b.textContent === text)!;

afterEach(async () => {
  await act(async () => root.unmount());
  vi.useRealTimers();
  invoke.mockClear();
  gates = [gate];
});

it("Home shows what Approve runs, apart from what the workflow calls it", async () => {
  await home(gate);
  expect(host.querySelector(".hitl-args")!.textContent).toBe("rm -rf ~/data");
  expect(host.querySelector(".hitl-card__prompt")!.textContent).toContain("Run the tests");
  expect(button("Approve").disabled).toBe(false);
});

it("Home offers only Deny when the request does not say what it runs", async () => {
  vi.useFakeTimers();
  await home({ ...gate, action: null });
  expect(button("Approve").disabled).toBe(true);
  expect(host.textContent).toContain("can only be denied");
  vi.advanceTimersByTime(1000); // a card that has just appeared takes no answer
  await act(async () => button("Deny").click());
  expect(invoke).toHaveBeenCalledWith("channel_hitl_respond", expect.objectContaining({ hitlId: "h1", allow: false }));
});

it("the MUR Panel shows it too, and types a deny when it is all that is left", async () => {
  gates = [gate, { ...gate, hitl_id: "h2", action: null, note: null }];
  await show(<PanelWindow />);
  await act(async () => button("Activities").click());
  const rows = [...host.querySelectorAll<HTMLElement>(".panel-list-clickable")];
  expect(rows[0].textContent).toContain("rm -rf ~/data");
  expect(rows[0].textContent).toContain("Run the tests");
  expect(rows[1].textContent).toContain(hitlEn["hitl.unsaid"]);
  await act(async () => rows.forEach((r) => r.click()));
  const typed = invoke.mock.calls.filter(([c]) => c === "panel_insert").map(([, a]) => (a as { text: string }).text);
  expect(typed).toEqual(["mur channel approve wf-1 h1", "mur channel approve wf-1 h2 --deny"]);
});
