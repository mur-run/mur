// @vitest-environment jsdom
import { beforeAll, beforeEach, expect, it, vi } from "vitest";
import { act, useEffect } from "react";

const onReact = vi.fn();
const onWindow = vi.fn();
// Stands for any page: a field with its own handler, and a capture listener on
// `window` like PeekPanel's. Started through main.tsx, so this also fails when
// the guard is not installed there, or is installed too late.
vi.mock("./App", () => ({
  default: function Page() {
    useEffect(() => {
      window.addEventListener("keydown", onWindow, true);
      return () => window.removeEventListener("keydown", onWindow, true);
    }, []);
    return <input onKeyDown={onReact} />;
  },
}));

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: () => null, setItem: () => {}, removeItem: () => {}, clear: () => {}, key: () => null, length: 0 },
});

beforeAll(async () => {
  document.body.innerHTML = '<div id="root"></div>';
  await act(async () => void (await import("./main")));
});
beforeEach(() => {
  onReact.mockClear();
  onWindow.mockClear();
});

const press = (key: string, init: KeyboardEventInit) =>
  document.querySelector("input")!.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...init }));

it.each([
  ["while composing", { isComposing: true, keyCode: 229 }],
  ["on the key that ended it, as WebKit sends it", { isComposing: false, keyCode: 229 }],
])("hides the input method's keys from the app %s", (_, init) => {
  for (const key of ["Enter", "Escape", "ArrowDown"]) {
    // Not cancelled: the input method and the field still need the key.
    expect(press(key, init)).toBe(true);
  }
  expect(onReact).not.toHaveBeenCalled();
  expect(onWindow).not.toHaveBeenCalled();
});

it("lets the same keys through when nothing is being composed", () => {
  press("Enter", { keyCode: 13 });
  press("Escape", { keyCode: 27 });
  expect(onReact).toHaveBeenCalledTimes(2);
  expect(onWindow).toHaveBeenCalledTimes(2);
});
