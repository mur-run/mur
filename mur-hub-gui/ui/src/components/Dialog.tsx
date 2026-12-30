import { useEffect, useId, useRef, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { useT } from "../i18n";
import { useModalFocus } from "./useModalFocus";

export interface DialogProps {
  title: string;
  onClose: () => void;
  /** False while an operation must be seen through: Esc, × and the scrim do nothing. */
  dismissible?: boolean;
  footer?: ReactNode;
  children: ReactNode;
}

/** The `.modal` frame with the modal behaviour in one place: portal to <body>,
 *  focus trap, Esc, and a labelled title. */
export function Dialog({ title, onClose, dismissible = true, footer, children }: DialogProps) {
  const { t } = useT();
  const ref = useRef<HTMLDivElement>(null);
  const titleId = useId();
  useModalFocus(ref);

  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      // Esc also cancels an input method's candidate; that must not close the
      // form. WebKit can send the key once the composition has already ended:
      // `isComposing` is false then, and only keyCode 229 marks it.
      if (e.key !== "Escape" || e.isComposing || e.keyCode === 229) return;
      if (dismissible) onClose();
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [dismissible, onClose]);

  return createPortal(
    <div
      className="modal__overlay"
      // Not on click: a text selection dragged out of a field ends on the scrim
      // and would close the dialog.
      onMouseDown={(e) => {
        if (!dismissible || e.button !== 0 || e.target !== e.currentTarget) return;
        e.preventDefault(); // else this press takes the focus the opener just got back
        onClose();
      }}
    >
      <div
        ref={ref}
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        tabIndex={-1}
        // Without a way out by Esc, a stray Enter must not find one either: start
        // on the dialog itself, not on its first button.
        data-autofocus={dismissible ? undefined : true}
        className="modal modal--wide"
      >
        <div className="modal__header">
          <h2 id={titleId} className="modal__title">{title}</h2>
          {dismissible && (
            <button type="button" className="modal__close" onClick={onClose} aria-label={t("detail.close")}>×</button>
          )}
        </div>
        <div className="modal__body">{children}</div>
        {footer && <div className="modal__footer">{footer}</div>}
      </div>
    </div>,
    document.body,
  );
}
