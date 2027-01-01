import { describe, expect, it } from "vitest";
import type { ReviewerOverview, ReviewerReleaseView } from "./reviewerApi";
import { blockedWhy, stopped, undoKind } from "./reviewerModel";

const base: ReviewerOverview = {
  configured: "shadow",
  inherited: false,
  in_force: "shadow",
  model: "m",
  shadow_blocked: null,
  on_blocked: "no eval record",
  trip: null,
  log_error: null,
  releases: [],
  unreadable_releases: 0,
};

describe("blockedWhy", () => {
  it("gives mur-core's reason per mode and never blocks off", () => {
    const o = { ...base, shadow_blocked: "no model" };
    expect(blockedWhy(o, "off")).toBeNull();
    expect(blockedWhy(o, "shadow")).toBe("no model");
    expect(blockedWhy(o, "on")).toBe("no eval record");
    expect(blockedWhy({ ...base, on_blocked: null }, "on")).toBeNull();
  });
});

describe("stopped", () => {
  it("names an unreadable log before a trip", () => {
    const trip = { at: "2026-12-25T00:00:00Z", trigger: "user_undo" };
    expect(stopped(base)).toBeNull();
    expect(stopped({ ...base, trip })).toBe("reviewer.tripped");
    const replaced = { ...trip, trigger: "log_replaced" };
    expect(stopped({ ...base, trip: replaced })).toBe("reviewer.logReplaced");
    expect(stopped({ ...base, trip, log_error: "gone" })).toBe("reviewer.logError");
  });
});

describe("undoKind", () => {
  it("offers a button only for a release that can be undone alone", () => {
    const r: ReviewerReleaseView = {
      hitl_id: "h1",
      at: null,
      label: null,
      reason: null,
      model: "m",
      undo: "mur agent hitl qa undo h1",
      turn_undo_only: false,
      not_restorable: [],
    };
    expect(undoKind(r)).toBe("release");
    expect(undoKind({ ...r, undo: "mur agent turn undo qa t1", turn_undo_only: true })).toBe("turn");
    expect(undoKind({ ...r, undo: null, undo_note: "track is gone" })).toBe("none");
  });
});
