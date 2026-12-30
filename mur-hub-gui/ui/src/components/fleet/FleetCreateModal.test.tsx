// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { LanguageProvider } from "../../i18n";

vi.mock("@tauri-apps/api/core", () => ({ invoke: () => Promise.resolve([]) }));
const { FleetCreateModal } = await import("./FleetCreateModal");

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
  const host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
  const onClose = vi.fn();
  await act(async () => root.render(<LanguageProvider><FleetCreateModal onCreated={() => {}} onClose={onClose} /></LanguageProvider>));
  return onClose;
}

it("opens as a modal on its first field and closes on Esc", async () => {
  const onClose = await open();
  const dialog = document.querySelector<HTMLElement>('[role="dialog"][aria-modal="true"]')!;
  expect(document.activeElement).toBe(dialog.querySelector("input"));
  // The submit button sits in the footer, outside the form element.
  expect(dialog.querySelector<HTMLButtonElement>('button[type="submit"]')!.form).toBe(dialog.querySelector("form"));
  await act(async () => window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" })));
  expect(onClose).toHaveBeenCalledTimes(1);
});

it("keeps the form when Esc only cancels an input method's candidate", async () => {
  const onClose = await open();
  const input = document.querySelector("input")!;
  const esc = (init: KeyboardEventInit) =>
    act(async () => void input.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, ...init })));
  await esc({ isComposing: true });
  await esc({ keyCode: 229 }); // WebKit, once the composition has ended
  expect(onClose).not.toHaveBeenCalled();
});

it("closes on a press on the scrim, not on a drag that ends there", async () => {
  const onClose = await open();
  const scrim = document.querySelector<HTMLElement>(".modal__overlay")!;
  const mouse = (el: Element, type: string) =>
    act(async () => void el.dispatchEvent(new MouseEvent(type, { bubbles: true, cancelable: true })));
  // Selecting text in a field and letting go outside it: the browser sends the
  // click to the nearest common ancestor, which is the scrim.
  await mouse(document.querySelector("input")!, "mousedown");
  await mouse(scrim, "mouseup");
  await mouse(scrim, "click");
  expect(onClose).not.toHaveBeenCalled();
  await mouse(scrim, "mousedown");
  expect(onClose).toHaveBeenCalledTimes(1);
});
