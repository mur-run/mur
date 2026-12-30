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
  ["while composing, from an engine that keeps the key's own code", { isComposing: true, keyCode: 13 }],
  ["on the key that ended it, as WebKit sends it", { isComposing: false, keyCode: 229 }],
  ["with a modifier, when it took the key", { isComposing: true, keyCode: 229, metaKey: true, ctrlKey: true }],
])("hides the input method's keys from the app %s", (_, init) => {
  for (const key of ["Enter", "Escape", "ArrowDown", "k"]) {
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

it.each([["metaKey", { metaKey: true }], ["ctrlKey", { ctrlKey: true }]])(
  "lets a shortcut through while composing, when the input method left it alone (%s)",
  (_, modifier) => {
    // Korean keeps the last syllable open, so this is every shortcut after typing.
    press("k", { isComposing: true, keyCode: 75, ...modifier });
    expect(onReact).toHaveBeenCalledTimes(1);
    expect(onWindow).toHaveBeenCalledTimes(1);
    // These would send the message, close a form or move a list's selection with
    // the text half written. AltGr, which types a character, reads as Ctrl+Alt.
    press("Enter", { isComposing: true, keyCode: 13, ...modifier });
    press("Escape", { isComposing: true, keyCode: 27, ...modifier });
    press("ArrowDown", { isComposing: true, keyCode: 40, ...modifier });
    press("Tab", { isComposing: true, keyCode: 9, ...modifier });
    press("f", { isComposing: true, keyCode: 70, altKey: true, ...modifier });
    expect(onReact).toHaveBeenCalledTimes(1);
    expect(onWindow).toHaveBeenCalledTimes(1);
  },
);
