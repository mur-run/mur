// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { LanguageProvider } from "../i18n";

type Handler = (e: { payload: unknown }) => void;
const handlers = new Map<string, Handler>();
vi.mock("@tauri-apps/api/core", () => ({ invoke: () => Promise.resolve([]) }));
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

it("scrolls to an approval card when it arrives", async () => {
  const scroll = vi.fn();
  Element.prototype.scrollIntoView = scroll;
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
  scroll.mockClear();
  await act(async () =>
    handlers.get("hitl-approval-needed")!({
      payload: { agent: "qa", hitl_id: "h1", tool_name: "bash", tool_input: {}, prompt: "", timeout_ms: 60_000, shown_text: "ls" },
    }),
  );
  expect(host.querySelector(".hitl-card")).not.toBeNull();
  expect(scroll).toHaveBeenCalled();
  await act(async () => root.unmount());
});
