// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { LanguageProvider } from "../i18n";
import { modalOpen } from "./useModalFocus";

vi.mock("@tauri-apps/api/core", () => ({ invoke: () => Promise.resolve({ summary: "Ollama", has_plan: true }) }));
const { ModelSetupWizard } = await import("./ModelSetupWizard");

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: () => "en", setItem: () => {}, removeItem: () => {}, clear: () => {}, key: () => null, length: 0 },
});

let root: Root;
afterEach(async () => {
  await act(async () => root.unmount());
  document.body.innerHTML = "";
});

it("starts on no button, so a stray Enter does not skip the setup", async () => {
  const host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
  expect(modalOpen()).toBe(false);
  await act(async () =>
    root.render(
      <LanguageProvider>
        <ModelSetupWizard open onClose={() => {}} onCustomize={() => {}} />
      </LanguageProvider>,
    ),
  );
  expect(document.activeElement).toBe(document.querySelector('[role="dialog"]'));
  expect(document.querySelector(".modal__footer button")).not.toBeNull();
  // What keeps the command palette from opening behind the dialog.
  expect(modalOpen()).toBe(true);
});
