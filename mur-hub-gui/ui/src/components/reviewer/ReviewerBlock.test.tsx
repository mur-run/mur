// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { LanguageProvider } from "../../i18n";
import { en } from "../../i18n/en";
import type { ReviewerOverview, ReviewerReleaseView } from "./reviewerApi";

const invoke = vi.fn<(cmd: string, args?: unknown) => Promise<unknown>>();
vi.mock("@tauri-apps/api/core", () => ({ invoke: (cmd: string, args?: unknown) => invoke(cmd, args) }));

const { ReviewerBlock } = await import("./ReviewerBlock");

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
// jsdom here has no usable localStorage; LanguageProvider reads it on mount.
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: () => "en", setItem: () => {}, removeItem: () => {}, clear: () => {}, key: () => null, length: 0 },
});

const release: ReviewerReleaseView = {
  hitl_id: "h1",
  at: null,
  label: "bash: rm -rf build",
  reason: null,
  model: "old-model",
  undo: "mur agent hitl qa undo h1",
  turn_undo_only: false,
  not_restorable: [],
};
const base: ReviewerOverview = {
  configured: "shadow",
  in_force: "shadow",
  model: "new-model",
  shadow_blocked: null,
  on_blocked: null,
  trip: null,
  log_error: null,
  releases: [release],
  unreadable_releases: 0,
};

let host: HTMLElement;
let root: Root;

const show = async (o: ReviewerOverview) => {
  invoke.mockResolvedValueOnce(o);
  await act(async () =>
    root.render(
      <LanguageProvider>
        <ReviewerBlock agent="qa" />
      </LanguageProvider>,
    ),
  );
};
const button = () => host.querySelector("button")!;
const select = () => host.querySelector("select")!;
const click = () => act(async () => button().click());

beforeEach(() => {
  invoke.mockReset();
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
});

afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
});

describe("ReviewerBlock", () => {
  it("does not call the list empty when a release could not be read", async () => {
    await show({ ...base, releases: [], unreadable_releases: 2 });
    expect(host.textContent).toContain(en["reviewer.unreadable"].replace("{n}", "2"));
    expect(host.textContent).not.toContain(en["reviewer.none"]);
  });

  it("says nothing so far only when every release was read", async () => {
    await show({ ...base, releases: [] });
    expect(host.textContent).toContain(en["reviewer.none"]);
  });

  it("names the model the undo stops, not the configured one", async () => {
    await show(base);
    await click();
    expect(button().textContent).toBe(en["reviewer.undoConfirm"].replace("{model}", "old-model"));
    expect(invoke).toHaveBeenCalledTimes(1);
  });

  it("keeps the controls off until the state is read again after a refused undo", async () => {
    await show(base);
    let reload!: (o: ReviewerOverview) => void;
    invoke.mockRejectedValueOnce("turn has ended");
    invoke.mockReturnValueOnce(new Promise((done) => (reload = done)));
    await click();
    await click();
    expect(host.textContent).toContain("turn has ended");
    expect(select().disabled).toBe(true);
    expect(button().disabled).toBe(true);

    await act(async () => reload({ ...base, trip: { at: "2026-12-25T00:00:00Z", trigger: "user_undo" } }));
    expect(select().disabled).toBe(false);
    expect(host.querySelector(".perm__note--attention")).not.toBeNull();
    expect(host.textContent).toContain("turn has ended");
  });
});
