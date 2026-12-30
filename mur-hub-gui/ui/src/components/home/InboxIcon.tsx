import type { ReactNode } from "react";

export type InboxIconKind = "approval" | "ssh" | "browser" | "install" | "upgrade";

/** 24-unit stroke paths, the shell's glyph style. Emoji draw in full colour on
 *  WKWebView whatever the theme, so inbox cards use these instead. */
const PATHS: Record<InboxIconKind, ReactNode> = {
  approval: <path d="M12 3 5 6v5c0 4.4 2.9 8.3 7 10 4.1-1.7 7-5.6 7-10V6l-7-3ZM12 8v4.5M12 16h.01" />,
  ssh: (
    <>
      <circle cx="8" cy="16" r="4" />
      <path d="M11 13 20 4M16 8l3 3" />
    </>
  ),
  browser: <path d="M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18ZM3 12h18M12 3c2.5 2.6 3.8 5.7 3.8 9s-1.3 6.4-3.8 9c-2.5-2.6-3.8-5.7-3.8-9S9.5 5.6 12 3Z" />,
  install: <path d="m3 8 9-5 9 5v8l-9 5-9-5V8ZM3 8l9 5 9-5M12 13v8" />,
  upgrade: <path d="M12 4 2.5 20h19L12 4ZM12 10v4.5M12 17.3h.01" />,
};

export function InboxIcon({ kind }: { kind: InboxIconKind }) {
  return (
    <span className="hitl-card__icon" aria-hidden="true">
      <svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
        {PATHS[kind]}
      </svg>
    </span>
  );
}
