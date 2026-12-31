// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { LanguageProvider } from "../../../i18n";
import type { FleetDetail } from "../../fleet/types";

const REFUSED = "will not auto-run — done_when is empty";
let nextNote = REFUSED;

const invoke = vi.fn((cmd: string) =>
  Promise.resolve(
    cmd === "panel_schedule_status"
      ? { schedules: [{ kind: "fleet", owner: "docs", next_fires: [], next_note: nextNote }], warnings: [] }
      : null,
  ),
);
vi.mock("@tauri-apps/api/core", () => ({ invoke: (cmd: string) => invoke(cmd) }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ confirm: vi.fn() }));

const { FleetSettings } = await import("./FleetSettings");

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
// jsdom here has no usable localStorage; LanguageProvider reads it on mount.
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: { getItem: () => null, setItem: () => {}, removeItem: () => {}, clear: () => {}, key: () => null, length: 0 },
});

const detail = (doneWhen: string): FleetDetail => ({
  name: "docs",
  display_name: "Docs",
  goal: "",
  router: "mur",
  members: [],
  channel_id: "fleet-docs",
  stopped: false,
  pause: "none",
  pausable: false,
  loop_cfg: { trigger: "interval:30m", deadline: "", done_when: doneWhen, last_run: null },
  parallel_summary: null,
  limits: {
    scope: "fleet",
    name: "docs",
    rows: [],
    stale: [],
    billable: false,
    needs_restart: false,
    attended_note: "",
    bounded: "bounded",
    error: null,
  },
  last_stop: null,
});

let host: HTMLElement;
let root: Root;

const show = (doneWhen: string) =>
  act(async () => {
    root.render(
      <LanguageProvider>
        <FleetSettings detail={detail(doneWhen)} onRefresh={() => {}} onDelete={() => {}} />
      </LanguageProvider>,
    );
  });

beforeEach(() => {
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
});

it("asks again when only the finish rule changed, so a fixed fleet stops reading as refused", async () => {
  await show("");
  expect(host.textContent).toContain(REFUSED);

  nextNote = "not yet run";
  await show("queue-empty");
  expect(host.textContent).toContain("not yet run");
  expect(host.textContent).not.toContain(REFUSED);
});
