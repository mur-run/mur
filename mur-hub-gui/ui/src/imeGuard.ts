/** `keyCode` of a key press the input method took for itself. */
const IME_KEY_CODE = 229;

/** A shortcut such as ⌘K, which an input method leaves alone while text is still
 *  being composed. Only with a character: ⌘Enter sends in the chat too, Esc
 *  closes forms and ⌘↓ moves a list's selection, so those stay with the
 *  composition. Without Alt: AltGr, which types a character, reads as Ctrl+Alt. */
const isShortcut = (e: KeyboardEvent): boolean => (e.metaKey || e.ctrlKey) && !e.altKey && e.key.length === 1;

/** Keep the input method's keys from the whole app: Enter picks a candidate, Esc
 *  drops it, and neither may also send a message or close a form. WebKit runs the
 *  input method first, so the key that ends a composition arrives with
 *  `isComposing` already false; only its keyCode still marks it.
 *
 *  Call before anything else listens: `window` listeners run in the order they
 *  were added. The key is not cancelled, only not passed on. */
export function installImeGuard(): void {
  window.addEventListener(
    "keydown",
    (e) => {
      if (e.keyCode === IME_KEY_CODE || (e.isComposing && !isShortcut(e))) e.stopImmediatePropagation();
    },
    true,
  );
}
