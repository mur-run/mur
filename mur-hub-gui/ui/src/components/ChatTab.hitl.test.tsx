// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { LanguageProvider } from "../i18n";

type Handler = (e: { payload: unknown }) => void;
const handlers = new Map<string, Handler>();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (cmd: string) => Promise.resolve(cmd === "agent_chat_send" ? { reply: "ok", task_id: "t", streamed: true } : []),
}));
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

afterEach(() => {
  document.body.innerHTML = "";
});

it("shows a new approval from its top, and holds the log still while it waits", async () => {
  const scrolled: { to: string; block?: string }[] = [];
  Element.prototype.scrollIntoView = function (arg?: boolean | ScrollIntoViewOptions) {
    const shown = this.querySelector(".hitl-args")?.textContent ?? "end";
    scrolled.push({ to: shown, block: typeof arg === "object" ? arg.block : undefined });
  };
  const host = document.createElement("div");
  document.body.append(host);
  const root = createRoot(host);
  await act(async () =>
    root.render(
      <LanguageProvider>
        <ChatTab agentName="qa" displayName="QA" />
      </LanguageProvider>,
    ),
  );
  const ask = (id: string, text: string) =>
    act(async () =>
      handlers.get("hitl-approval-needed")!({
        payload: { agent: "qa", hitl_id: id, tool_name: "bash", tool_input: {}, prompt: "", timeout_ms: 60_000, shown_text: text },
      }),
    );
  scrolled.length = 0;
  await ask("h1", "first");
  // Scrolling to the end of the log would hide the start of a long command.
  expect(scrolled).toEqual([{ to: "first", block: "start" }]);

  // Nothing that arrives may move the card that is being read.
  await ask("h2", "second");
  await act(async () => handlers.get("channel-updated")!({ payload: "other" }));
  await act(async () => handlers.get("chat-delta")!({ payload: { agent: "qa", text: "more", thinking: false, task_id: "" } }));
  expect(scrolled).toHaveLength(1);

  // A new message leaves both behind: the next approval must be shown.
  const input = host.querySelector("textarea")!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!.call(input, "do it differently");
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => host.querySelector<HTMLButtonElement>(".chat__send")!.click());
  expect(scrolled[scrolled.length - 1].to).toBe("end");
  await ask("h3", "third");
  expect(scrolled[scrolled.length - 1]).toEqual({ to: "third", block: "start" });
  await act(async () => root.unmount());
});
