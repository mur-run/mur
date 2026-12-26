// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { LanguageProvider } from "../i18n";
import { en } from "../i18n/en";

const invoke = vi.fn<(cmd: string) => Promise<unknown>>();
vi.mock("@tauri-apps/api/core", () => ({ invoke: (cmd: string) => invoke(cmd) }));

const { HitlCard } = await import("./HitlCard");

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
// jsdom here has no usable localStorage; LanguageProvider reads it on mount.
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: () => "en", setItem: () => {}, removeItem: () => {}, clear: () => {}, key: () => null, length: 0 },
});

const TIMEOUT_MS = 3000;
const request = {
  agent: "qa",
  hitl_id: "h1",
  tool_name: "bash",
  tool_input: { command: "ls" },
  prompt: "",
  timeout_ms: TIMEOUT_MS,
};
const rpcError = (code: number, message: string) =>
  `agent 'qa' returned error: ${JSON.stringify({ code, message })}`;

let host: HTMLElement;
let root: Root;

beforeEach(async () => {
  vi.useFakeTimers();
  invoke.mockReset();
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
  await act(async () =>
    root.render(
      <LanguageProvider>
        <HitlCard request={request} perms={null} isRunning={true} />
      </LanguageProvider>,
    ),
  );
});

afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
  vi.useRealTimers();
});

const click = (selector: string) =>
  act(async () => host.querySelector<HTMLButtonElement>(selector)!.click());
const runOut = () => act(async () => vi.advanceTimersByTime(TIMEOUT_MS * 2));

describe("HitlCard", () => {
  it.each([
    [rpcError(-32014, "approval already answered: approved"), en["hitl.allowedElsewhere"]],
    [rpcError(-32014, "approval already answered: denied"), en["hitl.deniedElsewhere"]],
    [rpcError(-32012, "approval expired: this approval window already closed"), en["hitl.closed"]],
  ])("closes with how the call really ended: %s", async (err, label) => {
    invoke.mockRejectedValue(err);
    await click(".hitl-card__btn--allow");
    expect(host.textContent).toBe(label);
    // The countdown must not overwrite it.
    await runOut();
    expect(host.textContent).toBe(label);
  });

  it("stays open with the reason when the call may still be waiting", async () => {
    invoke.mockRejectedValue(rpcError(-32013, "approval refused: no proof"));
    await click(".hitl-card__btn--allow");
    expect(host.textContent).toContain("no proof");
    expect(host.querySelector(".hitl-card__btn--allow")).not.toBeNull();
  });

  it("writes no rule when another window answered first", async () => {
    invoke.mockRejectedValue(rpcError(-32014, "approval already answered: approved"));
    await click(".hitl-card__btn--always");
    expect(invoke.mock.calls.map(([cmd]) => cmd)).toEqual(["agent_hitl_respond"]);
  });

  it("does not claim a denial when the countdown ends", async () => {
    await runOut();
    expect(host.textContent).toBe(en["hitl.timedOut"]);
  });
});
