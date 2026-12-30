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

it("opens as a modal on its first field and closes on Esc", async () => {
  const host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
  const onClose = vi.fn();
  await act(async () => root.render(<LanguageProvider><FleetCreateModal onCreated={() => {}} onClose={onClose} /></LanguageProvider>));
  const dialog = document.querySelector<HTMLElement>('[role="dialog"][aria-modal="true"]')!;
  expect(document.activeElement).toBe(dialog.querySelector("input"));
  // The submit button sits in the footer, outside the form element.
  expect(dialog.querySelector<HTMLButtonElement>('button[type="submit"]')!.form).toBe(dialog.querySelector("form"));
  await act(async () => window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" })));
  expect(onClose).toHaveBeenCalledTimes(1);
});
