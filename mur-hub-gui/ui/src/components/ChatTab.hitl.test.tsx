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
const log = () => host.querySelector(".chat__log")!;
/** The log shows 100 pixels at a time. How far down in it cards are, by their text; the others are at 200. */
let tops: Record<string, number> = {};
Element.prototype.getBoundingClientRect = function () {
  if (this === log()) return { top: 0, bottom: 100 } as DOMRect;
  const top = (tops[this.querySelector(".hitl-args")?.textContent ?? ""] ?? 200) - log().scrollTop;
  return { top, bottom: top + 30 } as DOMRect;
};
/** Tells the log that its size changed, as browsers do after they laid it out. */
let reportSize: () => void = () => {};
globalThis.ResizeObserver = class {
  constructor(private report: ResizeObserverCallback) {}
  observe(el: Element) { if (el === log()) reportSize = () => this.report([], this); }
  unobserve() {}
  disconnect() {}
};
/** As when everything in it fits. */
const keepLogFromScrolling = () => Object.defineProperty(log(), "scrollTop", { get: () => 0, set: () => {} });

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
const thought = { agent: "qa", text: "hm", thinking: true, task_id: "" };
const think = (text: string) => emit("chat-delta", { ...thought, text });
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
const type = (text: string) =>
  act(async () => {
    const input = host.querySelector("textarea")!;
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!.call(input, text);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
async function send(text: string) {
  await type(text);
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
  vi.restoreAllMocks();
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
  const scrolled = () => act(async () => void log().dispatchEvent(new Event("scroll")));
  tops = { first: 10 };
  await ask({ h1: "first" });
  tops = { first: 60 };
  await say("a long reply");
  expect(log().scrollTop).toBe(50);
  // What whole pixels leave over must not add up.
  tops = { first: 60.4 };
  await scrolled();
  tops = { first: 110 };
  await say("and more");
  expect(log().scrollTop).toBe(100);
  log().scrollTop = 0;
  await scrolled();
  tops = { first: 210 };
  await say("and more");
  expect(log().scrollTop).toBe(0);
});

it("stays at the card it went to when more text comes before the browser reports the scrolling", async () => {
  tops = { first: 80 }; // only its start can be seen
  vi.spyOn(Element.prototype, "scrollIntoView").mockImplementation(() => void (log().scrollTop = 80));
  await ask({ h1: "first" });
  await say("more");
  expect(log().scrollTop).toBe(80);
});

it("keeps a card where it is when the thinking above it grows, but does not follow the thinking", async () => {
  await think("hm");
  expect(moves).toEqual([]); // whoever reads further up is left alone
  tops = { first: 10 };
  await ask({ h1: "first" });
  tops = { first: 40 };
  await think("so");
  expect(log().scrollTop).toBe(30);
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

it.each([
  ["a reply", say],
  ["thinking", think],
])("takes no click on a card right after %s pushed it down in a log that cannot scroll", async (_, grow) => {
  keepLogFromScrolling();
  tops = { first: 10 };
  await ask({ h1: "first" });
  await settle();
  tops = { first: 40 };
  await grow("more");
  await allow(0);
  expect(allowed()).toEqual([]);
  await settle();
  // Text that pushes nothing holds nothing back.
  await grow("and more");
  await allow(0);
  expect(allowed()).toEqual(["h1"]);
});

it("takes no click on a card that a reply pushed down while the reader was past the one above", async () => {
  tops = { first: 10, second: 90 };
  await ask({ h1: "first", h2: "second" });
  log().scrollTop = 60; // the first card, which holds the log, is out of sight now
  await act(async () => void log().dispatchEvent(new Event("scroll")));
  await settle();
  tops = { first: 40, second: 120 };
  await say("more");
  expect(log().scrollTop).toBe(60);
  await allow(1);
  expect(allowed()).toEqual([]);
  await settle();
  await allow(1);
  expect(allowed()).toEqual(["h2"]);
});

it("takes a click on a card left over from an earlier turn while the next reply pushes it down", async () => {
  tops = { first: 10 };
  await ask({ h1: "first" });
  await send("do it differently");
  await settle();
  tops = { first: 30 };
  await say("a reply that runs for a long time");
  await allow(0);
  expect(allowed()).toEqual(["h1"]);
});

/** The log is at its end and gets 20 pixels taller, so the browser scrolls it back by as much. */
async function growLog(...reports: (() => void)[]) {
  tops = { first: 80 };
  await ask({ h1: "first" });
  log().scrollTop = 60;
  await act(async () => scrolled());
  await settle();
  Object.defineProperty(log(), "clientHeight", { configurable: true, value: 120 });
  let top = 40;
  // Its end is as far down as it goes.
  Object.defineProperty(log(), "scrollTop", { configurable: true, get: () => top, set: (to: number) => (top = Math.min(to, 40)) });
  for (const report of reports) await act(async () => report());
}
const scrolled = () => void log().dispatchEvent(new Event("scroll"));

it.each([
  ["size, then the scrolling", [() => reportSize(), scrolled]],
  ["scrolling, then the size", [scrolled, () => reportSize()]],
])("takes no click on a card right after the log got taller and moved it (reported: %s)", async (_, reports) => {
  await growLog(...reports);
  await allow(0);
  expect(allowed()).toEqual([]);
  await allow(0, 0); // a key is for the button that has the focus
  expect(allowed()).toEqual(["h1"]);
});

it("takes a click again once the log has kept its size for a while", async () => {
  await growLog(() => reportSize(), scrolled);
  await settle();
  await allow(0);
  expect(allowed()).toEqual(["h1"]);
});

it("takes a click at once after the reader scrolled, or when a new size moved nothing", async () => {
  tops = { first: 80 };
  await ask({ h1: "first" });
  await settle();
  log().scrollTop = 60;
  await act(async () => scrolled());
  Object.defineProperty(log(), "clientHeight", { configurable: true, value: 90 });
  await act(async () => reportSize());
  await allow(0);
  expect(allowed()).toEqual(["h1"]);
});

it("takes no click on a card right after a new size moved it in a log that cannot scroll", async () => {
  keepLogFromScrolling();
  tops = { first: 10 };
  await ask({ h1: "first" });
  await settle();
  tops = { first: 40 }; // nothing scrolls, so only the size is reported
  await act(async () => reportSize());
  await allow(0);
  expect(allowed()).toEqual([]);
  await settle();
  await allow(0);
  expect(allowed()).toEqual(["h1"]);
});

it.each([
  ["reported by the browser", () => act(async () => reportSize())],
  ["found when the chat is drawn", () => say("more")],
])("takes no click on a card left over from an earlier turn right after a new size moved it (%s)", async (_, notice) => {
  tops = { first: 10 };
  await ask({ h1: "first" });
  await send("do it differently");
  await settle();
  Object.defineProperty(log(), "clientHeight", { configurable: true, value: 120 });
  tops = { first: 40 };
  await notice();
  expect(log().scrollTop).toBe(0); // it does not hold the log
  await allow(0);
  expect(allowed()).toEqual([]);
  await settle();
  await allow(0);
  expect(allowed()).toEqual(["h1"]);
});

it("keeps the waiting card in place when a new width wraps the text above it", async () => {
  tops = { first: 10 };
  await ask({ h1: "first" });
  tops = { first: 60 };
  await act(async () => reportSize());
  expect(log().scrollTop).toBe(50);
});

it.each([
  ["scrolling, then the size", [scrolled, () => reportSize()]],
  ["size, then the scrolling", [() => reportSize(), scrolled]],
  ["a draw of the chat, before both", [() => handlers.get("chat-delta")!({ payload: thought }), scrolled, () => reportSize()]],
])("does not take back what the reader scrolls while the log changes its size (noticed by: %s)", async (_, notices) => {
  tops = { first: 80 };
  await ask({ h1: "first" });
  log().scrollTop = 60;
  await act(async () => scrolled());
  await settle();
  Object.defineProperty(log(), "clientHeight", { configurable: true, value: 90 });
  log().scrollTop = 45;
  for (const notice of notices) await act(async () => notice());
  expect(log().scrollTop).toBe(45);
  // Who moved the card cannot be told apart then, so it takes no click for a while.
  await allow(0);
  expect(allowed()).toEqual([]);
  await settle();
  await allow(0);
  expect(allowed()).toEqual(["h1"]);
});

it("does not take back what the reader scrolls when less than a pixel was left over before", async () => {
  tops = { first: 80 };
  await ask({ h1: "first" });
  let top = 60;
  Object.defineProperty(log(), "scrollTop", { get: () => top, set: (to: number) => (top = Math.round(to)) });
  await act(async () => scrolled());
  tops = { first: 80.4 };
  await say("more");
  expect(top).toBe(60);
  Object.defineProperty(log(), "clientHeight", { configurable: true, value: 90 });
  top = 45;
  await act(async () => reportSize());
  expect(top).toBe(45);
});

it("keeps the waiting card in place, and takes a click at once, when a line is added to the input field", async () => {
  tops = { first: 80 };
  await ask({ h1: "first" });
  log().scrollTop = 60;
  await act(async () => scrolled());
  await settle();
  // Measuring the field makes the log taller for a moment, and WebKit scrolls it.
  const field = host.querySelector("textarea")!;
  Object.defineProperty(field, "scrollHeight", {
    get: () => {
      if (field.style.height === "auto") log().scrollTop = 10;
      return 90;
    },
  });
  Object.defineProperty(log(), "clientHeight", { configurable: true, value: 82 });
  await type("one more\n");
  await act(async () => reportSize());
  expect(log().scrollTop).toBe(60);
  await allow(0);
  expect(allowed()).toEqual(["h1"]);
});

it.each([
  ["down, and the browser makes up for a part of it", 130, 70],
  ["up, and the log is now so short that it scrolls by itself", 40, 35],
])("keeps the waiting card in place when a new width moves it %s", async (_, cardTop, scrollTop) => {
  tops = { first: 80 };
  await ask({ h1: "first" });
  log().scrollTop = 60;
  await act(async () => scrolled());
  tops = { first: cardTop };
  Object.defineProperty(log(), "clientWidth", { configurable: true, value: 400 });
  log().scrollTop = scrollTop;
  await act(async () => reportSize());
  expect(log().scrollTop).toBe(cardTop - 20);
});

it("does not scroll back when scrolling is reported before a new width that moved the card", async () => {
  tops = { first: 80 };
  await ask({ h1: "first" });
  log().scrollTop = 60;
  await act(async () => scrolled());
  await settle();
  tops = { first: 90 };
  Object.defineProperty(log(), "clientWidth", { configurable: true, value: 400 });
  log().scrollTop = 45;
  await act(async () => scrolled());
  await act(async () => reportSize());
  expect(log().scrollTop).toBe(45);
  await allow(0);
  expect(allowed()).toEqual([]);
});

it("holds the waiting card against a scroll to the end that is still under way when more text comes", async () => {
  tops = { first: 30 };
  await ask({ h1: "first" });
  log().scrollTop = 15; // not reported yet, and the log keeps its size
  await say("more");
  expect(log().scrollTop).toBe(0);
});

it("takes a click 800 ms after the last of several moves, not after the first", async () => {
  keepLogFromScrolling();
  tops = { first: 10 };
  await ask({ h1: "first" });
  await settle();
  for (const top of [20, 30, 40]) {
    tops = { first: top };
    await act(async () => reportSize());
    await wait(100);
  }
  await wait(690);
  await allow(0);
  expect(allowed()).toEqual([]);
  await wait(20);
  await allow(0);
  expect(allowed()).toEqual(["h1"]);
});

/** Answers the first of two cards with "don't ask again this session", which then
 *  fails: the card gets a line for the error, which pushes the second one down.
 *  `also` happens at the same moment. */
async function growFirstCard(also: () => void = () => {}) {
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
  tops = { first: 10, second: 70 };
  await act(async () => {
    fail("not saved");
    also();
  });
  expect(cards()[0].textContent).toContain("not saved");
}

it.each([
  ["", () => {}],
  [", drawn together with the agent's thinking", () => handlers.get("chat-delta")!({ payload: thought })],
])("takes no click on a card that was pushed down by a line on the card above%s", async (_, also) => {
  keepLogFromScrolling();
  await growFirstCard(also);
  await allow(1);
  expect(allowed()).toEqual(["h1"]);
  await settle();
  await allow(1);
  expect(allowed()).toEqual(["h1", "h2"]);
});

it("keeps the waiting card in place when the card above grows, and takes a click at once", async () => {
  await growFirstCard();
  expect(log().scrollTop).toBe(20);
  await allow(1);
  expect(allowed()).toEqual(["h1", "h2"]);
});

it("takes no click on a card that was pushed down when the agent's permissions came in late", async () => {
  let arrive: (detail: unknown) => void = () => {};
  invoke.mockImplementation((cmd, args) =>
    cmd === "get_agent_detail" ? new Promise((resolve) => (arrive = resolve)) : defaultInvoke(cmd, args),
  );
  await show("other");
  const read = { hitl_id: "h1", tool_name: "read_file", tool_input: { path: "/x/a.txt" }, shown_text: "read /x/a.txt" };
  const run = { hitl_id: "h2", tool_name: "bash", tool_input: {}, shown_text: "second" };
  tops = { "read /x/a.txt": 10, second: 50 };
  await ask({ h1: "" }, { agent: "other", calls: [read, run] });
  await settle();
  // The first card now offers a grant for the path, in a line of its own.
  tops = { "read /x/a.txt": 10, second: 70 };
  await act(async () => arrive({ permissions: { filesystem: { read: [], write: [] } } }));
  expect(cards()[0].querySelector(".hitl-card__grant")).not.toBeNull();
  await allow(1);
  expect(allowed()).toEqual([]);
  await settle();
  await allow(1);
  expect(allowed()).toEqual(["h2"]);
});

it("takes no click on the next card right after the reason form opened above it", async () => {
  tops = { first: 10, second: 50 };
  await ask({ h1: "first", h2: "second" });
  tops = { first: 10, second: 90 };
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
