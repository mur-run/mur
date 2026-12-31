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
  inherited: false,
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
    expect(host.textContent).not.toContain("Files restored");
    expect(select().disabled).toBe(true);
    expect(button().disabled).toBe(true);

    await act(async () => reload({ ...base, trip: { at: "2026-12-25T00:00:00Z", trigger: "user_undo" } }));
    expect(select().disabled).toBe(false);
    expect(host.querySelector(".perm__note--attention")).not.toBeNull();
    expect(host.textContent).toContain("turn has ended");
  });

  const choose = (mode: string) =>
    act(async () => {
      select().value = mode;
      select().dispatchEvent(new Event("change", { bubbles: true }));
    });
  const focus = () => act(async () => window.dispatchEvent(new Event("focus")));

  it("sends the chosen mode and shows what was stored", async () => {
    await show(base);
    invoke.mockResolvedValueOnce({ ...base, configured: "off", in_force: "off" });
    await choose("off");
    expect(invoke).toHaveBeenLastCalledWith("agent_reviewer_set_mode", { name: "qa", mode: "off" });
    expect(select().value).toBe("off");
    expect(host.textContent).toContain(en["reviewer.saved"]);
  });

  it("keeps the old mode and says why when a change is refused", async () => {
    await show(base);
    invoke.mockRejectedValueOnce("no eval record");
    await choose("on");
    expect(select().value).toBe("shadow");
    expect(host.textContent).toContain("no eval record");
    expect(host.textContent).not.toContain(en["reviewer.saved"]);
  });

  it("says a finished undo worked and takes its button away", async () => {
    await show(base);
    invoke.mockResolvedValueOnce(base);
    await click();
    await click();
    expect(invoke).toHaveBeenLastCalledWith("agent_reviewer_undo", { name: "qa", hitlId: "h1" });
    expect(host.textContent).toContain(en["reviewer.undone"].replace("{model}", "old-model"));
    expect(host.querySelector("button")).toBeNull();
  });

  it("drops a row's undo when its turn ends while the tab is open", async () => {
    await show(base);
    await click();
    invoke.mockResolvedValueOnce({
      ...base,
      releases: [{ ...release, undo: "mur agent turn undo qa t1", turn_undo_only: true }],
    });
    await focus();
    expect(host.querySelector("button")).toBeNull();
    expect(host.textContent).toContain("mur agent turn undo qa t1");
  });

  it("shows a failed read until the next good one", async () => {
    await show(base);
    invoke.mockRejectedValueOnce("cannot read profile");
    await focus();
    expect(host.textContent).toContain("cannot read profile");
    invoke.mockResolvedValueOnce(base);
    await focus();
    expect(host.textContent).not.toContain("cannot read profile");
  });

  it("does not let an older read put the previous mode back", async () => {
    await show(base);
    let late!: (o: ReviewerOverview) => void;
    invoke.mockReturnValueOnce(new Promise((done) => (late = done)));
    await focus();
    invoke.mockResolvedValueOnce({ ...base, configured: "off", in_force: "off" });
    await choose("off");
    await act(async () => late(base));
    expect(select().value).toBe("off");
  });

  it("keeps the newer of two reads that finish out of order", async () => {
    await show(base);
    let late!: (o: ReviewerOverview) => void;
    invoke.mockReturnValueOnce(new Promise((done) => (late = done)));
    await focus();
    invoke.mockResolvedValueOnce({ ...base, configured: "off", in_force: "off" });
    await focus();
    await act(async () => late(base));
    expect(select().value).toBe("off");
  });
});
