//! Mirror of `ReviewerOverview` in mur-core. Shapes only: whether a mode may
//! run and which undo applies were decided there.

import { invoke } from "@tauri-apps/api/core";

export type ReviewerMode = "off" | "shadow" | "on";

export interface ReviewerReleaseView {
  hitl_id: string;
  at: string | null;
  label: string | null;
  reason: string | null;
  /** The model that released it, and the one an undo stops. */
  model: string | null;
  /** The command that undoes it; `null` = none does, and `undo_note` says why. */
  undo: string | null;
  undo_note?: string;
  /** The turn was promoted: only the whole turn can be undone, from the CLI. */
  turn_undo_only: boolean;
  not_restorable: string[];
}

export interface ReviewerOverview {
  configured: ReviewerMode;
  /** From the global config; setting a mode copies it into the agent's profile. */
  inherited: boolean;
  in_force: ReviewerMode;
  model: string | null;
  shadow_blocked: string | null;
  on_blocked: string | null;
  trip: { at: string; trigger: string } | null;
  /** The decision log cannot be read: the reviewer is stopped, `releases` unknown. */
  log_error: string | null;
  releases: ReviewerReleaseView[];
  /** Releases this version cannot read: `releases` is then incomplete. */
  unreadable_releases: number;
}

export const reviewerApi = {
  overview: (name: string) => invoke<ReviewerOverview>("agent_reviewer_overview", { name }),
  setMode: (name: string, mode: ReviewerMode) => invoke<ReviewerOverview>("agent_reviewer_set_mode", { name, mode }),
  undo: (name: string, hitlId: string) => invoke<ReviewerOverview>("agent_reviewer_undo", { name, hitlId }),
};
