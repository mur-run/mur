// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { LanguageProvider } from "../i18n";
import type { HitlRequest } from "../types";
import { HitlCard } from "./HitlCard";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
// jsdom here has no usable localStorage; LanguageProvider reads it on mount.
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: () => null, setItem: () => {}, removeItem: () => {}, clear: () => {}, key: () => null, length: 0 },
});

let host: HTMLElement;
let root: Root;

beforeEach(() => {
  invoke.mockReset();
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});
afterEach(() => {
  act(() => root.unmount());
  host.remove();
});

function show(over: Partial<HitlRequest>) {
  const request: HitlRequest = {
    agent: "a",
    hitl_id: "h1",
    tool_name: "bash",
    tool_input: {},
    prompt: "",
    timeout_ms: 60_000,
    shown_hash: "hash",
    ...over,
  };
  act(() =>
    root.render(
      <LanguageProvider>
        <HitlCard request={request} perms={null} isRunning />
      </LanguageProvider>,
    ),
  );
}

it("shows the escaped text, never the raw call", () => {
  show({
    tool_input: { command: "ls \u202egnp" },
    prompt: "raw\u200b",
    shown_text: "tool_name: bash\ntool_input.command: ls \\u{202e}gnp\n",
  });
  expect(host.querySelector(".hitl-args")!.textContent).toContain("ls \\u{202e}gnp");
  expect(host.textContent).not.toMatch(/[\u202e\u200b]/);
});

it("offers no lasting rule for a tool name that had to be escaped", () => {
  show({ shown_text: "tool_name: bash\n" });
  expect(host.querySelectorAll(".hitl-card__btn--always")).toHaveLength(1);
  show({ tool_name: "ba\u200bsh", shown_text: "tool_name: ba\\u{200b}sh\n" });
  expect(host.querySelectorAll(".hitl-card__btn--always")).toHaveLength(0);
});

it("stays open with the reason when the agent refuses the answer", async () => {
  invoke.mockRejectedValue("not the call shown");
  show({ shown_text: "tool_name: bash\n" });
  await act(async () => host.querySelector<HTMLButtonElement>(".hitl-card__btn--allow")!.click());
  expect(host.querySelector(".hitl-card__error")!.textContent).toContain("not the call shown");
  expect(host.querySelector(".hitl-card__btn--allow")).not.toBeNull();
});

it("cannot be allowed when there is no text to approve", () => {
  show({ tool_input: { command: "ls" } });
  expect(host.querySelector<HTMLButtonElement>(".hitl-card__btn--allow")!.disabled).toBe(true);
});
