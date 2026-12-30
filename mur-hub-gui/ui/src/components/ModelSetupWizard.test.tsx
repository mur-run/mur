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

async function open() {
  root = createRoot(document.body.appendChild(document.createElement("div")));
  const onClose = vi.fn();
  await act(async () =>
    root.render(
      <LanguageProvider>
        <ModelSetupWizard open onClose={onClose} onCustomize={() => {}} />
      </LanguageProvider>,
    ),
  );
  return onClose;
}

it("starts on no button, so a stray Enter does not skip the setup", async () => {
  expect(modalOpen()).toBe(false);
  await open();
  expect(document.activeElement).toBe(document.querySelector('[role="dialog"]'));
  expect(document.querySelector(".modal__footer button")).not.toBeNull();
  // What keeps the command palette from opening behind the dialog.
  expect(modalOpen()).toBe(true);
});

it("closes through its buttons only, not by Esc or a click outside", async () => {
  const onClose = await open();
  const fire = (target: EventTarget, e: Event) => act(async () => void target.dispatchEvent(e));
  await fire(window, new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  await fire(document.querySelector(".modal__overlay")!, new MouseEvent("mousedown", { bubbles: true, cancelable: true }));
  expect(onClose).not.toHaveBeenCalled();
  await act(async () => document.querySelector<HTMLButtonElement>(".modal__footer button")!.click());
  expect(onClose).toHaveBeenCalledTimes(1);
});
