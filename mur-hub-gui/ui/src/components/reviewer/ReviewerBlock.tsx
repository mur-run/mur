//! Permissions tab, approval reviewer (reviewer spec §7): mode switch, breaker
//! state, and what it released with an undo.

import { useCallback, useEffect, useState } from "react";
import { useT } from "../../i18n";
import type { TranslationKey } from "../../i18n/types";
import { type ReviewerMode, type ReviewerOverview, reviewerApi } from "./reviewerApi";
import { REVIEWER_MODES, blockedWhy, stopped, undoKind } from "./reviewerModel";

export function ReviewerBlock({ agent }: { agent: string }) {
  const { t } = useT();
  const [ov, setOv] = useState<ReviewerOverview | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [saved, setSaved] = useState(false);
  const [confirm, setConfirm] = useState<string | null>(null);

  const run = useCallback((call: Promise<ReviewerOverview>) => {
    setBusy(true);
    setSaved(false);
    return call
      .then((o) => {
        setOv(o);
        setError(null);
        return true;
      })
      .catch((e) => {
        setError(String(e));
        return false;
      })
      .finally(() => setBusy(false));
  }, []);

  useEffect(() => {
    void run(reviewerApi.overview(agent));
  }, [agent, run]);

  async function undo(id: string) {
    if (confirm !== id) {
      setConfirm(id);
      return;
    }
    setConfirm(null);
    setBusy(true);
    setSaved(false);
    try {
      setOv(await reviewerApi.undo(agent, id));
      setError(null);
    } catch (e) {
      setError(String(e));
      // A refused undo still trips the breaker, so read the state again. The
      // controls stay off until then: a late answer would hide a newer change.
      await reviewerApi.overview(agent).then(setOv).catch(console.error);
    } finally {
      setBusy(false);
    }
  }

  const gap = ov && stopped(ov);
  const onBlocked = ov && blockedWhy(ov, "on");

  return (
    <div>
      <p className="field-muted perm__muted">{t("reviewer.note")}</p>
      {error && <p className="save-error">{error}</p>}
      {ov && (
        <>
          <select
            className="perm__select"
            aria-label={t("reviewer.title")}
            value={ov.configured}
            disabled={busy}
            onChange={(e) => {
              void run(reviewerApi.setMode(agent, e.target.value as ReviewerMode)).then(setSaved);
            }}
          >
            {REVIEWER_MODES.map((m) => (
              <option key={m} value={m} disabled={m !== ov.configured && blockedWhy(ov, m) !== null}>
                {t(`reviewer.mode.${m}` as TranslationKey)}
              </option>
            ))}
          </select>
          {saved && <p className="perm__hint field-muted">{t("reviewer.saved")}</p>}
          {ov.model && <p className="field-muted perm__muted">{t("reviewer.model", { model: ov.model })}</p>}
          {onBlocked && <p className="field-muted perm__muted">{t("reviewer.onBlocked", { why: onBlocked })}</p>}
          {gap && (
            <p className="perm__note perm__note--attention">
              {t(gap, { at: ov.trip ? new Date(ov.trip.at).toLocaleString() : "", why: ov.log_error ?? "" })}
            </p>
          )}

          <p className="field-muted perm__muted">{t("reviewer.releases")}</p>
          {ov.unreadable_releases > 0 && (
            <p className="perm__note perm__note--attention">
              {t("reviewer.unreadable", { n: String(ov.unreadable_releases) })}
            </p>
          )}
          {ov.log_error !== null ? null : ov.releases.length === 0 ? (
            ov.unreadable_releases === 0 && <p className="field-muted perm__muted">{t("reviewer.none")}</p>
          ) : (
            <ul className="perm__list">
              {ov.releases.map((r) => (
                <li key={r.hitl_id}>
                  <div className="perm__row">
                    <code>{r.label ?? r.hitl_id}</code>
                    {r.at && <span className="perm__detail">{new Date(r.at).toLocaleString()}</span>}
                    {undoKind(r) === "release" && (
                      <button
                        type="button"
                        className="btn btn--sm btn--secondary"
                        disabled={busy}
                        onClick={() => void undo(r.hitl_id)}
                      >
                        {confirm === r.hitl_id
                          ? t("reviewer.undoConfirm", { model: r.model ?? t("reviewer.thatModel") })
                          : t("reviewer.undo")}
                      </button>
                    )}
                  </div>
                  {r.reason && <p className="perm__detail">{r.reason}</p>}
                  {undoKind(r) === "turn" && (
                    <p className="perm__detail">
                      {t("reviewer.turnUndo")} <code>{r.undo}</code>
                    </p>
                  )}
                  {r.undo_note && <p className="perm__detail">{t("reviewer.noUndo", { why: r.undo_note })}</p>}
                  {r.not_restorable.map((f) => (
                    <p key={f} className="perm__detail">{t("reviewer.notRestorable", { file: f })}</p>
                  ))}
                </li>
              ))}
            </ul>
          )}
        </>
      )}
    </div>
  );
}
