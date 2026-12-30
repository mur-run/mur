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
  if (cmd === "agent_hitl_answers") {
    // What was known when it was asked; the reply takes a while.
    const known = answered;
    return new Promise((resolve) => setTimeout(() => resolve(known), 100));
  }
  return Promise.resolve([]);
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
/** The log shows 0 to 100. Where cards are, by their text; the others are below that. */
let tops: Record<string, number> = {};
Element.prototype.getBoundingClientRect = function () {
  if (this.classList.contains("chat__log")) return { top: 0, bottom: 100 } as DOMRect;
  const top = tops[this.querySelector(".hitl-args")?.textContent ?? ""] ?? 200;
  return { top, bottom: top + 30 } as DOMRect;
};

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
/** `detail` as browsers send it: 1 for a click, 2 for the second of a double click, 0 for a key. */
const press = (el: Element | null | undefined, detail = 1) =>
  act(async () => void el!.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, detail })));
const allow = (card: number, detail?: number) => press(cards()[card].querySelector(".hitl-card__btn--allow"), detail);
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

const defaultInvoke = invoke.getMockImplementation()!;
beforeEach(async () => {
  vi.useFakeTimers();
  invoke.mockImplementation(defaultInvoke);
  answered = [];
  tops = {};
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
  await wait(1500);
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
  await wait(1500);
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
  await wait(10_000);
  invoke.mockClear();
  await wait(10_000);
  expect(invoke).not.toHaveBeenCalled();
});

it("says how a call really ended when its answer came in just before the time ran out", async () => {
  await ask({ h1: "first" }, { timeout_ms: 2000 });
  await wait(1500); // asked at 1 s, and next at 2.1 s: too late for this card
  answered = [{ hitl_id: "h1", allow: true }];
  await wait(500);
  expect(cards()[0].textContent).toBe(en["hitl.timedOut"]);
  await wait(500);
  expect(cards()[0].textContent).toBe(en["hitl.allowedElsewhere"]);
});

it("goes to the first call that still waits, not to the top of a batch answered in part", async () => {
  await ask({ h1: "first" });
  await ask({ h2: "second", h3: "third" });
  answered = [{ hitl_id: "h2", allow: true }];
  await wait(1500);
  await allow(0);
  expect(lastMove()).toEqual({ to: "third", block: "start" });
});

it("does not move the log to a call that can be read where it is", async () => {
  tops = { first: 10, second: 50 };
  await ask({ h1: "first", h2: "second" });
  await allow(0);
  expect(allowed()).toEqual(["h1"]);
  expect(moves).toEqual([]);
});

it("keeps a card where it is when the text above it grows, unless the reader scrolled away", async () => {
  const log = host.querySelector(".chat__log")!;
  log.scrollTop = 0;
  tops = { first: 10 };
  await ask({ h1: "first" });
  tops = { first: 60 };
  await say("a long reply");
  expect(log.scrollTop).toBe(50);
  // What whole pixels leave over must not add up.
  tops = { first: 10.4 };
  await act(async () => void log.dispatchEvent(new Event("scroll")));
  tops = { first: 60 };
  await say("and more");
  expect(log.scrollTop).toBe(100);
  tops = { first: 300 };
  await act(async () => void log.dispatchEvent(new Event("scroll")));
  tops = { first: 400 };
  await say("and more");
  expect(log.scrollTop).toBe(100);
});

it("is still held by a new conversation's approval when a turn of the old one ends", async () => {
  await send("go");
  await show("qa", "c2");
  await ask({ h1: "first" });
  await act(async () => breakOff("connection lost"));
  expect(lastMove()).toEqual({ to: "first", block: "start" });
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
  tops = { first: 10, second: 50 };
  await ask({ h1: "first", h2: "second" });
  await settle();
  await allow(0);
  // Smaller, it would put the next Allow under the second click of a double click.
  expect(cards()[0].textContent).toContain("first");
  expect(cards()[0].textContent).toContain(en["hitl.card.allowed"]);
  expect(moves).toEqual([]);
  await allow(1);
  expect(cards().map((c) => c.textContent)).toEqual([en["hitl.card.allowed"], en["hitl.card.allowed"]]);
  expect(allowed()).toEqual(["h1", "h2"]);
});

it("takes no click right after the log moved: it was for what was there before", async () => {
  tops = { first: 10 };
  await ask({ h1: "first" });
  await ask({ h2: "second" });
  await allow(0);
  await allow(1);
  expect(allowed()).toEqual(["h1"]);
  await settle();
  // Clicking on without a pause must not lock anyone out.
  await allow(1, 2);
  expect(allowed()).toEqual(["h1", "h2"]);
});

it("takes a key press right after the log moved: it is for the button that has the focus", async () => {
  tops = { first: 10 };
  await ask({ h1: "first" });
  await ask({ h2: "second" });
  await allow(0);
  await allow(1, 0);
  expect(allowed()).toEqual(["h1", "h2"]);
});

it("takes one answer from a double click, however slow", async () => {
  tops = { first: 10, second: 50 };
  await ask({ h1: "first", h2: "second" });
  await allow(0);
  await wait(3000);
  await allow(1, 2);
  expect(allowed()).toEqual(["h1"]);
});

/** Answers the first of two cards with "don't ask again this session", which then
 *  fails: the card gets a line for the error, and `grow` moves what is below. */
async function growFirstCard(grow: () => void) {
  tops = { first: 10, second: 50 };
  const session_grant = { key: "k", label: "bash" };
  const calls = [["h1", "first"], ["h2", "second"]].map(([hitl_id, shown_text]) => ({
    hitl_id, tool_name: "bash", tool_input: {}, shown_text, session_grant,
  }));
  await ask({ h1: "first" }, { channel_id: "c1", calls });
  await settle();
  let fail: (why: string) => void = () => {};
  invoke.mockImplementation((cmd) =>
    cmd === "hitl_session_allow" ? new Promise((_, reject) => (fail = reject)) : Promise.resolve([]),
  );
  await press(cards()[0].querySelector(".hitl-card__btn--always"));
  await settle();
  grow();
  await act(async () => fail("not saved"));
  expect(cards()[0].textContent).toContain("not saved");
}

it("takes no click on a card that was pushed down by a line on the card above", async () => {
  await growFirstCard(() => (tops = { first: 10, second: 70 })); // the log cannot make up for it
  await allow(1);
  expect(allowed()).toEqual(["h1"]);
  await settle();
  await allow(1);
  expect(allowed()).toEqual(["h1", "h2"]);
});

it("keeps the waiting card in place when the card above grows, and takes a click at once", async () => {
  const log = host.querySelector(".chat__log")!;
  log.scrollTop = 0;
  await growFirstCard(() => {
    tops = { first: 10, get second() { return 70 - log.scrollTop; } };
  });
  expect(log.scrollTop).toBe(20);
  await allow(1);
  expect(allowed()).toEqual(["h1", "h2"]);
});

it("takes no click on the next card right after the reason form opened above it", async () => {
  tops = { first: 10, second: 50 };
  await ask({ h1: "first", h2: "second" });
  await press(cards()[0].querySelector(".hitl-card__btn--deny-reason"));
  await allow(1);
  expect(allowed()).toEqual([]);
  await settle();
  await allow(1);
  expect(allowed()).toEqual(["h2"]);
});

/** Lets the only card run out of time while the agent cannot be asked. */
async function runOutUnreachable() {
  await ask({ h1: "first" }, { timeout_ms: 2000 });
  const real = invoke.getMockImplementation()!;
  invoke.mockImplementation((cmd, args) =>
    cmd === "agent_hitl_answers" ? Promise.reject("unreachable") : real(cmd, args),
  );
  await wait(3500);
  expect(cards()[0].textContent).toBe(en["hitl.timedOut"]);
  return () => invoke.mockImplementation(real);
}

it("asks again how a call ended when the agent could not be reached at first", async () => {
  const recover = await runOutUnreachable();
  answered = [{ hitl_id: "h1", allow: true }];
  recover();
  await wait(1500);
  expect(cards()[0].textContent).toBe(en["hitl.allowedElsewhere"]);
  invoke.mockClear();
  await wait(10_000);
  expect(invoke).not.toHaveBeenCalled();
});

it("gives up on an agent that stays out of reach", async () => {
  const recover = await runOutUnreachable();
  await wait(30_000);
  invoke.mockClear();
  await wait(30_000);
  expect(invoke).not.toHaveBeenCalled();
  recover();
});
