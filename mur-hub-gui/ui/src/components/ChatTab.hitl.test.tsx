// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { LanguageProvider } from "../i18n";
import { en } from "../i18n/en";

type Handler = (e: { payload: unknown }) => void;
const handlers = new Map<string, Handler>();
/** What the agent's runtime remembers as answered, wherever that was. */
let answered: { hitl_id: string; allow: boolean }[] = [];
let breakOff: (why: string) => void = () => {};
const invoke = vi.fn((cmd: string, _args?: unknown): Promise<unknown> => {
  if (cmd === "agent_chat_send") return new Promise((_, reject) => (breakOff = reject));
  return Promise.resolve(cmd === "agent_hitl_answers" ? answered : []);
});
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: (name: string, h: Handler) => {
    handlers.set(name, h);
    return Promise.resolve(() => {});
  },
}));
const { ChatTab } = await import("./ChatTab");

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: () => "en", setItem: () => {}, removeItem: () => {}, clear: () => {}, key: () => null, length: 0 },
});

/** Every move of the log: to the end, or to the batch that starts with this text. */
let moves: { to: string; block?: string }[] = [];
let behavior: string | undefined;
Element.prototype.scrollIntoView = function (arg?: boolean | ScrollIntoViewOptions) {
  const how = typeof arg === "object" ? arg : {};
  moves.push({ to: this.querySelector(".hitl-args")?.textContent ?? "end", block: how.block });
  behavior = how.behavior;
};
const lastMove = () => moves[moves.length - 1];

let root: Root;
const host = document.body.appendChild(document.createElement("div"));
const show = (agent = "qa", channel: string | null = null) =>
  act(async () =>
    root.render(
      <LanguageProvider>
        <ChatTab agentName={agent} displayName="QA" channelId={channel} />
      </LanguageProvider>,
    ),
  );
const emit = (event: string, payload: unknown) => act(async () => handlers.get(event)!({ payload }));
const say = (text: string, agent = "qa") => emit("chat-delta", { agent, text, thinking: false, task_id: "" });
const wait = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
/** One batch: hitl id → the text to approve. */
const ask = (calls: Record<string, string>, over: object = {}) => {
  const wire = Object.entries(calls).map(([hitl_id, shown_text]) => ({ hitl_id, tool_name: "bash", tool_input: {}, shown_text }));
  return emit("hitl-approval-needed", { agent: "qa", batch_id: wire[0].hitl_id, prompt: "", timeout_ms: 60_000, ...wire[0], calls: wire, ...over });
};
const cards = () => [...host.querySelectorAll<HTMLElement>(".hitl-card")];
const press = (el: Element | null | undefined) => act(async () => (el as HTMLElement).click());
const allow = (card: number) => press(cards()[card].querySelector(".hitl-card__btn--allow"));
/** Long enough for a card that has just moved to take an answer. */
const settle = () => wait(1000);
const allowed = () => invoke.mock.calls.filter(([c]) => c === "agent_hitl_respond").map(([, a]) => (a as { hitlId: string }).hitlId);
async function send(text: string) {
  const input = host.querySelector("textarea")!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!.call(input, text);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await press(host.querySelector(".chat__send"));
}

beforeEach(async () => {
  vi.useFakeTimers();
  answered = [];
  root = createRoot(host);
  await show();
  moves = [];
  invoke.mockClear();
});
afterEach(async () => {
  await act(async () => root.unmount());
  vi.useRealTimers();
});

it("shows a new approval from its top, and holds the log still while it waits", async () => {
  await ask({ h1: "first" });
  // Scrolling to the end of the log would hide the start of a long command.
  expect(moves).toEqual([{ to: "first", block: "start" }]);

  // Nothing that arrives may move the card that is being read.
  await ask({ h2: "second" });
  await emit("channel-updated", "other");
  await say("more");
  expect(moves).toHaveLength(1);
});

it("goes to the next open approval from its top, never past it to the end", async () => {
  await ask({ h1: "first" });
  await ask({ h2: "second" });
  await settle();
  await allow(0);
  expect(lastMove()).toEqual({ to: "second", block: "start" });
  await say("more");
  expect(moves).toHaveLength(2);
});

it("follows the reply once nothing waits, and shows the next approval from its top", async () => {
  await ask({ h1: "first" });
  await settle();
  await allow(0);
  expect(lastMove().to).toBe("end");
  await ask({ h2: "second" });
  expect(lastMove()).toEqual({ to: "second", block: "start" });
});

it.each([
  [true, en["hitl.allowedElsewhere"]],
  [false, en["hitl.deniedElsewhere"]],
])("closes a card that was answered somewhere else (allow: %s) and follows the reply", async (yes, label) => {
  await ask({ h1: "first" });
  await settle();
  expect(host.textContent).not.toContain(label);
  answered = [{ hitl_id: "an older one", allow: true }, { hitl_id: "h1", allow: yes }];
  await wait(1000);
  expect(cards()[0].textContent).toBe(label);
  await say("more");
  expect(lastMove().to).toBe("end");
});

it("does not take this window's own answer for another's while it is on its way", async () => {
  await ask({ h1: "first" });
  await settle();
  let land: (v: unknown) => void = () => {};
  invoke.mockImplementationOnce(() => new Promise((r) => (land = r)));
  await allow(0);
  answered = [{ hitl_id: "h1", allow: true }];
  await wait(1000);
  expect(host.textContent).not.toContain(en["hitl.allowedElsewhere"]);
  await act(async () => land(null));
  expect(cards()[0].textContent).toBe(en["hitl.card.allowed"]);
});

it("neither stops at nor asks about a call that was allowed for the session", async () => {
  await ask({ h1: "first" }, { auto_allowed: true });
  expect(lastMove()).toEqual({ to: "end", block: undefined });
  await wait(5000);
  expect(invoke).not.toHaveBeenCalledWith("agent_hitl_answers", expect.anything());
});

it("follows without an animation when the system asks for less motion", async () => {
  await say("more");
  expect(behavior).toBe("smooth");
  vi.stubGlobal("matchMedia", (query: string) => ({ matches: query.includes("reduce") }));
  await say("and more");
  expect(behavior).toBe("auto");
  vi.unstubAllGlobals();
});

it("stops asking about a card once it is settled", async () => {
  await ask({ h1: "first" });
  await settle();
  await allow(0);
  invoke.mockClear();
  await wait(10_000);
  expect(invoke).not.toHaveBeenCalled();
});

it("follows the log again once the turn is over, though its approval may still wait", async () => {
  await send("go");
  await ask({ h1: "first" });
  await act(async () => breakOff("connection lost"));
  expect(host.textContent).toContain("connection lost");
  expect(lastMove().to).toBe("end");
  expect(cards()[0].querySelector(".hitl-card__btn--allow")).not.toBeNull();
});

it("is not held by an older approval after a new message", async () => {
  await ask({ h1: "first" });
  await send("do it differently");
  expect(lastMove().to).toBe("end");
  await ask({ h2: "second" });
  expect(lastMove()).toEqual({ to: "second", block: "start" });
});

it.each([
  ["agent", () => show("other")],
  ["channel", () => show("qa", "c2")],
])("follows the new conversation when the %s changes with an approval open", async (_, change) => {
  await ask({ h1: "first" });
  await change();
  expect(cards()).toHaveLength(0);
  expect(lastMove().to).toBe("end");
});

it("keeps an answered card where it is while another one waits", async () => {
  await ask({ h1: "first", h2: "second" });
  await settle();
  await allow(0);
  // Smaller, it would put the next Allow under the second click of a double click.
  expect(cards()[0].textContent).toContain("first");
  expect(cards()[0].textContent).toContain(en["hitl.card.allowed"]);
  expect(moves).toHaveLength(1);
  await allow(1);
  expect(cards().map((c) => c.textContent)).toEqual([en["hitl.card.allowed"], en["hitl.card.allowed"]]);
  expect(allowed()).toEqual(["h1", "h2"]);
});

it("takes no answer right after the log moved: the click was for what was there before", async () => {
  await ask({ h1: "first" });
  await allow(0);
  expect(allowed()).toEqual([]);
  await ask({ h2: "second" });
  await settle();
  await allow(0);
  await allow(1);
  expect(allowed()).toEqual(["h1"]);
  await settle();
  await allow(1);
  expect(allowed()).toEqual(["h1", "h2"]);
});
