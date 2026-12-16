/** Pure helpers for the Jobs tab (spec §10.2): a stop reason from the fleet
 *  channel outranks the plain job status, so a job that hit a guard says
 *  which one instead of just "failed". */

import type { JobRow } from "../../fleet/types";
import type { TranslationKey } from "../../../i18n/types";

type T = (key: TranslationKey, vars?: Record<string, string | number>) => string;

export function statusLabel(job: JobRow, t: T): string {
  if (job.stop_reason === "converged") return t("limits.finished");
  if (job.stop_reason) return t("limits.stopped", { reason: job.stop_reason });
  return t(`fleet.status.${job.status}` as TranslationKey);
}

/** Which limits knob a stop reason names, for the Adjust button's focus —
 *  `null` for reasons that name no single knob (converged, max-iterations,
 *  stopped, commander-killed, queue-drained, awaiting-approval). */
export function knobFor(reason: string): "deadline" | "stuck" | "cost_usd" | null {
  switch (reason) {
    case "deadline":
      return "deadline";
    case "stuck":
      return "stuck";
    case "budget":
      return "cost_usd";
    default:
      return null;
  }
}

/** Whether a row offers Cancel: the statuses `mur fleet cancel` acts on.
 *  Terminal jobs are refused by the core, so no button. */
export function cancelable(status: JobRow["status"]): boolean {
  return status === "queued" || status === "running";
}

/** The confirm prompt for a cancel: a running job loses work in flight,
 *  a queued one only its place in line. */
export function cancelConfirmKey(
  status: JobRow["status"],
): "fleet.confirmCancelJob" | "fleet.confirmCancelRunningJob" {
  return status === "running" ? "fleet.confirmCancelRunningJob" : "fleet.confirmCancelJob";
}

/** Characters of a job's first line quoted in the cancel prompt. */
export const CANCEL_PREVIEW_CHARS = 60;
/** How long a cancel's outcome stays on screen. */
export const CANCEL_TOAST_MS = 4000;
/** Confirms asked before giving up on a job whose status keeps moving. */
export const CANCEL_MAX_CONFIRMS = 3;

/** What `fleet_cancel_job` returns (`CancelOutcome` in the Hub backend). */
export type CancelOutcome =
  | { kind: "reported"; message: string }
  | { kind: "state_changed"; now: JobRow["status"] };

export interface CancelDeps {
  t: T;
  confirm: (message: string) => Promise<boolean>;
  invoke: (seen: JobRow["status"]) => Promise<CancelOutcome>;
  toast: (message: string) => void;
}

/** The Jobs-tab cancel flow. The operator confirms under the warning for the
 *  status they see, and that status goes to the core with the request: if
 *  the job started running meanwhile, the core refuses and the operator is
 *  asked again under the running warning instead of losing work they never
 *  agreed to lose. Returns whether a cancel was sent and reported. */
export async function runCancel(job: JobRow, deps: CancelDeps): Promise<boolean> {
  const preview = job.text.split("\n")[0].slice(0, CANCEL_PREVIEW_CHARS);
  let seen = job.status;
  for (let attempt = 0; attempt < CANCEL_MAX_CONFIRMS; attempt++) {
    if (!cancelable(seen)) {
      deps.toast(deps.t("fleet.cancelNoLonger", { status: seen }));
      return false;
    }
    const ok = await deps.confirm(deps.t(cancelConfirmKey(seen), { job: preview }));
    if (!ok) return false;
    let outcome: CancelOutcome;
    try {
      outcome = await deps.invoke(seen);
    } catch (err) {
      deps.toast(String(err));
      return false;
    }
    if (outcome.kind === "reported") {
      deps.toast(outcome.message);
      return true;
    }
    seen = outcome.now;
  }
  deps.toast(deps.t("fleet.cancelNoLonger", { status: seen }));
  return false;
}
