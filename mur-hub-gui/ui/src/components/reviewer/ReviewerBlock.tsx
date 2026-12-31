//! Permissions tab, approval reviewer (reviewer spec §7): mode switch, breaker
//! state, and what it released with an undo.

import { useCallback, useEffect, useRef, useState } from "react";
import { useT } from "../../i18n";
import type { TranslationKey } from "../../i18n/types";
import { type ReviewerMode, type ReviewerOverview, reviewerApi } from "./reviewerApi";
import { REVIEWER_MODES, blockedWhy, stopped, undoKind } from "./reviewerModel";

const POLL_INTERVAL_MS = 30_000;

export function ReviewerBlock({ agent }: { agent: string }) {
  const { t } = useT();
  const [ov, setOv] = useState<ReviewerOverview | null>(null);
  const [error, setError] = useState<string | null>(null);
  // Apart from `error`: the next good read clears it, and must not clear why
  // something the user did was refused.
  const [readError, setReadError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [saved, setSaved] = useState(false);
  const [confirm, setConfirm] = useState<string | null>(null);
  // Undone here, by the model each undo stopped. Only a finished undo counts:
  // the log records that one was asked for, not that it worked.
  const [undone, setUndone] = useState<Record<string, string | null>>({});
  // Raised by every read and everything the user does. A read counts only if
  // nothing was raised since it began, so it cannot put an older state back.
  const latest = useRef(0);

  const refresh = useCallback(() => {
    const mine = ++latest.current;
    return reviewerApi
      .overview(agent)
      .then((o) => {
        if (latest.current !== mine) return;
        setReadError(null);
        setOv(o);
      })
      .catch((e) => {
        if (latest.current === mine) setReadError(String(e));
      });
  }, [agent]);

  const run = useCallback((call: Promise<ReviewerOverview>) => {
    latest.current += 1;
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
      .finally(() => {
        latest.current += 1;
        setBusy(false);
      });
  }, []);

  // A turn ending takes a row's own undo away, and the mode can be changed
  // from the CLI, so what is shown is read again while it is open.
  useEffect(() => {
    void refresh();
    const onFocus = () => void refresh();
    const timer = setInterval(() => {
      if (!document.hidden) void refresh();
    }, POLL_INTERVAL_MS);
    window.addEventListener("focus", onFocus);
    return () => {
      clearInterval(timer);
      window.removeEventListener("focus", onFocus);
    };
  }, [refresh]);

  async function undo(id: string, model: string | null) {
    if (confirm !== id) {
      setConfirm(id);
      return;
    }
    setConfirm(null);
    latest.current += 1;
    setBusy(true);
    setSaved(false);
    try {
      setOv(await reviewerApi.undo(agent, id));
      setUndone((u) => ({ ...u, [id]: model }));
      setError(null);
    } catch (e) {
      setError(String(e));
      // A refused undo still trips the breaker, so read the state again. The
      // controls stay off until then: a late answer would hide a newer change.
      await reviewerApi.overview(agent).then(setOv).catch(console.error);
    } finally {
      latest.current += 1;
      setBusy(false);
    }
  }

  const gap = ov && stopped(ov);
  const onBlocked = ov && blockedWhy(ov, "on");

  return (
    <div>
      <p className="field-muted perm__muted">{t("reviewer.note")}</p>
      {error && <p className="save-error">{error}</p>}
      {readError && readError !== error && <p className="save-error">{readError}</p>}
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
          {ov.in_force !== ov.configured && (
            <p className="perm__note perm__note--attention">
              {t("reviewer.notRunning", {
                configured: t(`reviewer.mode.${ov.configured}` as TranslationKey),
                running: t(`reviewer.mode.${ov.in_force}` as TranslationKey),
              })}
            </p>
          )}
          {ov.inherited && <p className="field-muted perm__muted">{t("reviewer.inherited")}</p>}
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
                    {undoKind(r) === "release" && !(r.hitl_id in undone) && (
                      <button
                        type="button"
                        className="btn btn--sm btn--secondary"
                        disabled={busy}
                        onClick={() => void undo(r.hitl_id, r.model)}
                      >
                        {confirm === r.hitl_id
                          ? t("reviewer.undoConfirm", { model: r.model ?? t("reviewer.thatModel") })
                          : t("reviewer.undo")}
                      </button>
                    )}
                  </div>
                  {r.hitl_id in undone && (
                    <p className="perm__detail" role="status">
                      {t("reviewer.undone", { model: undone[r.hitl_id] ?? t("reviewer.thatModel") })}
                    </p>
                  )}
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
