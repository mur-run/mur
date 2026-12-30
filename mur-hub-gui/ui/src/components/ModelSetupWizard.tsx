/** First-run model setup: one screen, three exits (apply / customize / skip).
 *  Shown only when model_setup_status says nothing usable is configured. */
import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useT } from "../i18n";
import { Dialog } from "./Dialog";
import { ModelLibrary } from "./ModelLibrary";

export function ModelSetupWizard({
  open,
  onClose,
  onCustomize,
}: {
  open: boolean;
  onClose: () => void;
  onCustomize: () => void;
}) {
  const { t } = useT();
  const [summary, setSummary] = useState<string | null>(null);
  const [hasPlan, setHasPlan] = useState(false);
  const [phase, setPhase] = useState<"detect" | "ready" | "applying" | "done">("detect");
  const [libraryOpen, setLibraryOpen] = useState(false);

  const preview = useCallback(() => {
    setPhase("detect");
    invoke<{ summary: string; has_plan: boolean }>("model_setup_preview")
      .then((p) => {
        setSummary(p.summary);
        setHasPlan(p.has_plan);
        setPhase("ready");
      })
      .catch(() => {
        setSummary(null);
        setHasPlan(false);
        setPhase("ready");
      });
  }, []);
  useEffect(() => {
    if (open) preview();
  }, [open, preview]);
  useEffect(() => {
    if (!libraryOpen && open) preview();
  }, [libraryOpen]); // re-probe after connecting

  if (!open) return null;
  const footer =
    phase === "done" ? (
      <button type="button" className="btn btn--primary" onClick={onClose}>{t("common.close")}</button>
    ) : (
      <>
        <button type="button" className="btn btn--secondary" onClick={onClose}>{t("wizard.models.skip")}</button>
        <button
          type="button"
          className="btn btn--secondary"
          onClick={() => {
            onClose();
            onCustomize();
          }}
        >
          {t("wizard.models.customize")}
        </button>
        {hasPlan ? (
          <button
            type="button"
            className="btn btn--primary"
            disabled={phase !== "ready"}
            onClick={() => {
              setPhase("applying");
              invoke<{ summary: string }>("model_setup_apply_recommended")
                .then((p) => {
                  setSummary(p.summary);
                  setPhase("done");
                })
                .catch(() => setPhase("ready"));
            }}
          >
            {t("wizard.models.apply")}
          </button>
        ) : (
          <button type="button" className="btn btn--primary" onClick={() => setLibraryOpen(true)}>
            {t("wizard.models.connect")}
          </button>
        )}
      </>
    );
  // The library is a modal of its own: show one at a time, or the focus trap of
  // this one keeps the keyboard out of it.
  if (libraryOpen) return <ModelLibrary open onClose={() => setLibraryOpen(false)} />;
  return (
    // First launch only: leaving takes a button, never a stray click or Esc.
    <Dialog title={t("wizard.models.title")} onClose={onClose} dismissible={false} footer={footer}>
      {phase === "detect" && <p className="dialog-text">{t("wizard.models.detecting")}</p>}
      {phase !== "detect" && (
        <p className="dialog-text">
          {phase === "done" && <>{t("wizard.models.done")} </>}
          {summary}
        </p>
      )}
      <p className="settings-hint">{t("wizard.models.hint")}</p>
    </Dialog>
  );
}
