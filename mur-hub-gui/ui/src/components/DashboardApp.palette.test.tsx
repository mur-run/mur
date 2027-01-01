// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { LanguageProvider } from "../i18n";

const invoke = vi.fn((cmd: string): Promise<unknown> => {
  if (cmd === "check_first_launch") return Promise.resolve({ is_first_launch: true, in_applications: true });
  if (cmd === "model_setup_status") return Promise.resolve({ needs_setup: true });
  if (cmd === "model_setup_preview") return Promise.resolve({ summary: "Ollama", has_plan: true });
  if (cmd === "hitl_pending_list") return Promise.resolve({ items: [], unreadable_channels: [] });
  if (cmd === "nudge_status") return Promise.resolve({ dismissed: true, model: null, stock_brain: false });
  if (cmd === "cli_version_skew") return Promise.resolve(null);
  return Promise.resolve([]);
});
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: () => Promise.resolve(() => {}) }));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => ({ setBadgeCount: () => Promise.resolve() }) }));
vi.mock("@tauri-apps/plugin-updater", () => ({ check: () => Promise.resolve(null) }));
const { AgentProvider } = await import("../context/AgentContext");
const { ConversationProvider } = await import("../conversation/ConversationContext");
const { DashboardApp } = await import("./DashboardApp");

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: () => "en", setItem: () => {}, removeItem: () => {}, clear: () => {}, key: () => null, length: 0 },
});

let root: Root;
beforeEach(async () => {
  root = createRoot(document.body.appendChild(document.createElement("div")));
  await act(async () =>
    root.render(
      <LanguageProvider>
        <AgentProvider>
          <ConversationProvider>
            <DashboardApp />
          </ConversationProvider>
        </AgentProvider>
      </LanguageProvider>,
    ),
  );
});
afterEach(async () => {
  await act(async () => root.unmount());
  document.body.innerHTML = "";
});

const paletteAfterCmdK = async () => {
  await act(async () => void window.dispatchEvent(new KeyboardEvent("keydown", { key: "k", metaKey: true, bubbles: true })));
  return document.querySelector(".palette__input");
};

it("does not open the command palette behind a dialog, and does once it is closed", async () => {
  expect(document.querySelector('[role="dialog"][aria-modal="true"]')).not.toBeNull();
  expect(await paletteAfterCmdK()).toBeNull();
  await act(async () => document.querySelector<HTMLButtonElement>(".modal__footer button")!.click());
  expect(await paletteAfterCmdK()).not.toBeNull();
});
