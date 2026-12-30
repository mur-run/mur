import type { TranslationKey } from "../../i18n/types";
import type { FleetSummary } from "./types";

type T = (key: TranslationKey, vars?: Record<string, string | number>) => string;

/** A fleet row's second line. Active jobs are work in progress, so they are
 *  written here: the amber badge only ever means "waiting for you" (spec §4.5). */
export function fleetSubtitle(f: Pick<FleetSummary, "member_count" | "active_jobs">, t: T): string {
  const members = t("fleet.rowSubtitle", { count: f.member_count });
  if (f.active_jobs <= 0) return members;
  const jobs = f.active_jobs === 1 ? t("fleet.rowJob") : t("fleet.rowJobs", { count: f.active_jobs });
  return `${members} · ${jobs}`;
}
