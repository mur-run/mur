/** `keyCode` of a key press the input method took for itself. */
const IME_KEY_CODE = 229;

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
      if (e.isComposing || e.keyCode === IME_KEY_CODE) e.stopImmediatePropagation();
    },
    true,
  );
}
