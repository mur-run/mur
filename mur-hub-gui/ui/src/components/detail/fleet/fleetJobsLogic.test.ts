import { describe, it, expect, vi } from "vitest";
import {
  statusLabel,
  knobFor,
  cancelable,
  cancelConfirmKey,
  runCancel,
  CANCEL_MAX_CONFIRMS,
  CANCEL_PREVIEW_CHARS,
  type CancelDeps,
  type CancelOutcome,
} from "./fleetJobsLogic";
import type { JobRow } from "../../fleet/types";

const t = (k: string) => k;

const job = (p: Partial<JobRow>): JobRow => ({
  id: "j1",
  text: "do the thing",
  status: "failed",
  created_at: "2026-09-12T00:00:00Z",
  ...p,
});

describe("statusLabel", () => {
  it("shows the stop reason when the guard stopped the loop", () => {
    expect(statusLabel(job({ stop_reason: "deadline" }), t as never)).toBe("limits.stopped");
  });

  it("shows finished for a converged stop, never the reason wording", () => {
    expect(statusLabel(job({ stop_reason: "converged" }), t as never)).toBe("limits.finished");
  });

  it("falls back to the plain job status when there is no stop reason", () => {
    expect(statusLabel(job({ status: "done" }), t as never)).toBe("fleet.status.done");
  });
});

describe("knobFor", () => {
  it("maps a stop reason to the limits knob it names", () => {
    expect(knobFor("deadline")).toBe("deadline");
    expect(knobFor("stuck")).toBe("stuck");
    expect(knobFor("budget")).toBe("cost_usd");
    expect(knobFor("converged")).toBeNull();
    expect(knobFor("max-iterations")).toBeNull();
  });
});

describe("cancelable", () => {
  it("offers cancel on queued and running jobs only", () => {
    expect(cancelable("queued")).toBe(true);
    expect(cancelable("running")).toBe(true);
    for (const s of ["done", "failed", "canceled"] as const) {
      expect(cancelable(s)).toBe(false);
    }
  });
});

describe("cancelConfirmKey", () => {
  it("warns about in-flight work only for a running job", () => {
    expect(cancelConfirmKey("running")).toBe("fleet.confirmCancelRunningJob");
    expect(cancelConfirmKey("queued")).toBe("fleet.confirmCancelJob");
  });
});

describe("runCancel", () => {
  const row = (status: JobRow["status"], text = "fix the build"): JobRow => ({
    id: "j1",
    text,
    status,
    created_at: "2026-12-15T00:00:00Z",
  });
  const t = ((key: string, vars?: Record<string, string | number>) =>
    `${key}|${JSON.stringify(vars ?? {})}`) as CancelDeps["t"];
  function deps(confirms: boolean[], outcomes: Array<CancelOutcome | Error>) {
    const confirm = vi.fn(async (_msg: string) => confirms.shift() ?? false);
    const invoke = vi.fn(async (_seen: JobRow["status"]): Promise<CancelOutcome> => {
      const next = outcomes.shift();
      if (next instanceof Error) throw next;
      if (!next) throw new Error("no outcome");
      return next;
    });
    const toast = vi.fn((_msg: string) => {});
    return { t, confirm, invoke, toast };
  }

  it("sends the status the operator confirmed and toasts the report", async () => {
    const d = deps([true], [{ kind: "reported", message: "canceled job j1" }]);
    expect(await runCancel(row("queued"), d)).toBe(true);
    expect(d.invoke).toHaveBeenCalledWith("queued");
    expect(d.confirm.mock.calls[0][0]).toContain("fleet.confirmCancelJob");
    expect(d.toast).toHaveBeenCalledWith("canceled job j1");
  });

  it("sends nothing when the operator declines", async () => {
    const d = deps([false], []);
    expect(await runCancel(row("running"), d)).toBe(false);
    expect(d.invoke).not.toHaveBeenCalled();
    expect(d.toast).not.toHaveBeenCalled();
  });

  it("re-asks under the running warning when the job started meanwhile", async () => {
    const d = deps(
      [true, true],
      [
        { kind: "state_changed", now: "running" },
        { kind: "reported", message: "canceled" },
      ],
    );
    expect(await runCancel(row("queued"), d)).toBe(true);
    expect(d.confirm.mock.calls[1][0]).toContain("fleet.confirmCancelRunningJob");
    expect(d.invoke.mock.calls.map((c) => c[0])).toEqual(["queued", "running"]);
  });

  it("stops when the re-ask is declined", async () => {
    const d = deps([true, false], [{ kind: "state_changed", now: "running" }]);
    expect(await runCancel(row("queued"), d)).toBe(false);
    expect(d.invoke).toHaveBeenCalledTimes(1);
  });

  it("does not ask again for a job that finished meanwhile", async () => {
    const d = deps([true], [{ kind: "state_changed", now: "done" }]);
    expect(await runCancel(row("queued"), d)).toBe(false);
    expect(d.confirm).toHaveBeenCalledTimes(1);
    expect(d.toast.mock.calls[0][0]).toContain("fleet.cancelNoLonger");
  });

  it("gives up after the confirm cap", async () => {
    const changed: CancelOutcome = { kind: "state_changed", now: "running" };
    const d = deps(
      Array(CANCEL_MAX_CONFIRMS).fill(true),
      Array(CANCEL_MAX_CONFIRMS).fill(changed),
    );
    expect(await runCancel(row("queued"), d)).toBe(false);
    expect(d.confirm).toHaveBeenCalledTimes(CANCEL_MAX_CONFIRMS);
    expect(d.toast.mock.calls[0][0]).toContain("fleet.cancelKeptChanging");
  });

  it("toasts a backend error", async () => {
    const d = deps([true], [new Error("fleet dev is stopped")]);
    expect(await runCancel(row("running"), d)).toBe(false);
    expect(d.toast.mock.calls[0][0]).toContain("fleet dev is stopped");
  });

  it("toasts a confirm-dialog error and sends nothing", async () => {
    const d = deps([], []);
    d.confirm.mockRejectedValueOnce(new Error("dialog unavailable"));
    expect(await runCancel(row("queued"), d)).toBe(false);
    expect(d.invoke).not.toHaveBeenCalled();
    expect(d.toast.mock.calls[0][0]).toContain("dialog unavailable");
  });

  it("quotes only the first line, capped", async () => {
    const long = "x".repeat(CANCEL_PREVIEW_CHARS + 20) + "\nsecond line";
    const d = deps([false], []);
    await runCancel(row("queued", long), d);
    const msg = d.confirm.mock.calls[0][0];
    expect(msg).toContain("x".repeat(CANCEL_PREVIEW_CHARS));
    expect(msg).not.toContain("x".repeat(CANCEL_PREVIEW_CHARS + 1));
    expect(msg).not.toContain("second line");
  });
});
