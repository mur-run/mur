import type { ReviewerMode, ReviewerOverview, ReviewerReleaseView } from "./reviewerApi";

export const REVIEWER_MODES = ["off", "shadow", "on"] as const;

/** Why `mode` cannot be chosen now, in mur-core's words; `null` = it can. */
export function blockedWhy(o: ReviewerOverview, mode: ReviewerMode): string | null {
  if (mode === "off") return null;
  return mode === "on" ? o.on_blocked : o.shadow_blocked;
}

/** What stops the reviewer whatever its mode says. */
export function stopped(o: ReviewerOverview): "reviewer.logError" | "reviewer.logReplaced" | "reviewer.tripped" | null {
  if (o.log_error !== null) return "reviewer.logError";
  if (!o.trip) return null;
  // Applies to every model, unlike the other triggers.
  return o.trip.trigger === "log_replaced" ? "reviewer.logReplaced" : "reviewer.tripped";
}

/** Which undo a row offers: its own button, the whole turn's command, or none. */
export function undoKind(r: ReviewerReleaseView): "release" | "turn" | "none" {
  if (r.undo === null) return "none";
  return r.turn_undo_only ? "turn" : "release";
}
