import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useAgents } from "../../context/AgentContext";
import { translate, useT } from "../../i18n";
import { mergeInbox, type InboxItem } from "./inbox";
import { SSH_REQUEST_EVENT, type PendingView, sshApi } from "../ssh/sshApi";
import { pendingToItem } from "../ssh/sshModel";
import { BROWSER_REQUEST_EVENT, type PendingView as BrowserPending, browserApi } from "../browser/browserApi";
import { pendingToItem as browserPendingToItem } from "../browser/browserModel";

export const POLL_INTERVAL_MS = 30_000;

/** Raw shape of `hitl_pending_list()` `items` (`HitlRequestView`, hitl.rs). */
export interface RawHitl {
  channel_id: string;
  hitl_id: string;
  agent: string;
  /** What approving it runs, whole and escaped. Null when it does not say. */
  action: string | null;
  /** What the workflow calls the step, when that is not the action. */
  note: string | null;
  risk: string;
  ts: string;
}

/** Raw shape of `hitl_pending_list()` (`PendingListView`, hitl.rs). */
export interface RawHitlList {
  items: RawHitl[];
  /** Channels that could not be read: `items` says nothing about them. */
  unreadable_channels: string[];
}

/** Raw shape of `install_inbox_list()` items (`InstallRequestView`, install_inbox.rs). */
export interface RawInstall {
  install_type: string;
  id: string;
  publisher: string;
  request_id: string;
  requested_at: number;
  is_official: boolean;
}

/** Raw shape of `companion_bridge_pending({ agent })` items (`BridgeEvent`, CompanionInbox.tsx). */
export interface RawCompanionEvent {
  id: string;
  situation: string;
  template_id: string;
  locale: string;
  generated_at: string;
  body: string;
  response: { kind: "unset" | "signal"; value?: string };
}

/** Raw shape of `skill_upgrade_status()` items (`BlockedItem`, upgrade_status.rs). */
export interface RawBlockedItem {
  name: string;
  dir: string;
  local_version: string;
  latest_version: string;
}

function parseTs(value: unknown): number | null {
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (typeof value === "string") {
    const asNum = Number(value);
    if (Number.isFinite(asNum) && value.trim() !== "") return asNum;
    const parsed = Date.parse(value);
    if (!Number.isNaN(parsed)) return Math.floor(parsed / 1000);
  }
  return null;
}

/** Pure adapter: `RawHitl` -> `InboxItem`. Returns null on malformed input (fail-open). */
export function hitlToItem(raw: RawHitl, lang: string): InboxItem | null {
  if (!raw || typeof raw !== "object") return null;
  const { channel_id, hitl_id, agent, action, risk, ts } = raw;
  if (
    typeof channel_id !== "string" ||
    !channel_id ||
    typeof hitl_id !== "string" ||
    !hitl_id ||
    typeof agent !== "string" ||
    typeof risk !== "string"
  ) {
    return null;
  }
  const tsValue = parseTs(ts);
  if (tsValue === null) return null;
  return {
    kind: "hitl",
    id: `${channel_id}:${hitl_id}`,
    ts: tsValue,
    title: translate(lang, "home.inbox.hitlTitle", { agent }),
    subtitle: action || translate(lang, "hitl.unsaid"),
    payload: raw,
    agent,
  };
}

/** Pure adapter: `RawInstall` -> `InboxItem`. Returns null on malformed input (fail-open). */
export function installToItem(raw: RawInstall, lang: string): InboxItem | null {
  if (!raw || typeof raw !== "object") return null;
  const { install_type, id, publisher, requested_at } = raw;
  if (
    typeof id !== "string" ||
    !id ||
    typeof install_type !== "string" ||
    typeof publisher !== "string"
  ) {
    return null;
  }
  const tsValue = parseTs(requested_at);
  if (tsValue === null) return null;
  return {
    kind: "install",
    id,
    ts: tsValue,
    title: translate(lang, "home.inbox.installTitle", { type: install_type }),
    subtitle: translate(lang, "home.inbox.installFrom", { publisher }),
    payload: raw,
  };
}

/** Pure adapter: `RawCompanionEvent` -> `InboxItem`. Returns null on malformed input (fail-open). */
export function companionToItem(raw: RawCompanionEvent, lang: string, agent: string): InboxItem | null {
  if (!raw || typeof raw !== "object") return null;
  const { id, situation, body, generated_at } = raw;
  if (typeof id !== "string" || !id || typeof body !== "string") return null;
  const tsValue = parseTs(generated_at);
  if (tsValue === null) return null;
  return {
    kind: "companion",
    id,
    ts: tsValue,
    title:
      situation && typeof situation === "string"
        ? situation
        : translate(lang, "home.inbox.companionTitle"),
    subtitle: body,
    payload: raw,
    agent,
  };
}

/** Pure adapter: `RawBlockedItem` -> `InboxItem`. Returns null on malformed input (fail-open). */
export function blockedToItem(raw: RawBlockedItem, lang: string): InboxItem | null {
  if (!raw || typeof raw !== "object") return null;
  const { name, local_version, latest_version } = raw;
  if (
    typeof name !== "string" ||
    !name ||
    typeof local_version !== "string" ||
    typeof latest_version !== "string"
  ) {
    return null;
  }
  return {
    kind: "upgrade_blocked",
    id: name,
    ts: 0,
    title: translate(lang, "home.inbox.upgradeTitle", { name }),
    subtitle: translate(lang, "home.inbox.upgradeSubtitle", {
      local: local_version,
      latest: latest_version,
    }),
    payload: raw,
  };
}

function filterNulls<T>(items: (T | null)[]): T[] {
  return items.filter((item): item is T => item !== null);
}

/**
 * Aggregates the five inbox sources (HITL approvals, install requests,
 * companion bridge messages, blocked skill upgrades, SSH requests) into one sorted,
 * deduplicated `InboxItem[]`. Per-source failures are swallowed so one
 * broken source doesn't blank the others. `hitlIncomplete`: the last look for
 * approvals failed, or could not read every channel, so some may be missing.
 */
export function useInbox(): { items: InboxItem[]; hitlIncomplete: boolean; refresh: () => void } {
  const { agents } = useAgents();
  const { lang } = useT();
  const [hitlRows, setHitlRows] = useState<RawHitl[]>([]);
  const [hitlIncomplete, setHitlIncomplete] = useState(false);
  const hitlItems = useMemo(() => filterNulls(hitlRows.map((r) => hitlToItem(r, lang))), [hitlRows, lang]);
  const [installItems, setInstallItems] = useState<InboxItem[]>([]);
  const [companionItems, setCompanionItems] = useState<InboxItem[]>([]);
  const [blockedItems, setBlockedItems] = useState<InboxItem[]>([]);
  const [sshItems, setSshItems] = useState<InboxItem[]>([]);
  const [browserItems, setBrowserItems] = useState<InboxItem[]>([]);
  const agentNamesRef = useRef<string[]>([]);
  agentNamesRef.current = agents.map((a) => a.name);

  const hitlScan = useRef({ started: 0, shown: 0, failed: 0 });
  const refreshHitl = useCallback(() => {
    // Scans overlap and can finish out of order. One that started before the
    // scan on screen is older news: it would hide a new gate or bring back an
    // answered one.
    const scan = ++hitlScan.current.started;
    invoke<RawHitlList>("hitl_pending_list")
      .then(({ items, unreadable_channels }) => {
        if (scan < hitlScan.current.shown) return;
        hitlScan.current.shown = scan;
        // A card of a channel that could not be read stays: nobody answered it.
        const unread = new Set(unreadable_channels);
        setHitlRows((shown) => [...items, ...shown.filter((r) => unread.has(r?.channel_id))]);
        if (scan > hitlScan.current.failed) setHitlIncomplete(unread.size > 0);
      })
      .catch(() => {
        if (scan < hitlScan.current.shown) return;
        hitlScan.current.failed = Math.max(scan, hitlScan.current.failed);
        setHitlIncomplete(true);
      });
  }, []);

  const refreshInstall = useCallback(() => {
    invoke<RawInstall[]>("install_inbox_list")
      .then((raw) => setInstallItems(filterNulls(raw.map((r) => installToItem(r, lang)))))
      .catch(() => {});
  }, [lang]);

  const refreshCompanion = useCallback(() => {
    // Capture the names once: the per-agent results are attributed by index.
    const names = agentNamesRef.current;
    Promise.all(
      names.map((agent) =>
        invoke<RawCompanionEvent[]>("companion_bridge_pending", { agent }).catch(() => []),
      ),
    )
      .then((perAgent) =>
        setCompanionItems(
          filterNulls(perAgent.flatMap((rows, i) => rows.map((r) => companionToItem(r, lang, names[i])))),
        ),
      )
      .catch(() => {});
  }, [lang]);

  const refreshBlocked = useCallback(() => {
    invoke<RawBlockedItem[]>("skill_upgrade_status")
      .then((raw) => setBlockedItems(filterNulls(raw.map((r) => blockedToItem(r, lang)))))
      .catch(() => {});
  }, [lang]);

  const refreshSsh = useCallback(() => {
    sshApi
      .pendingAll()
      .then((raw: PendingView[]) => setSshItems(filterNulls(raw.map((r) => pendingToItem(r, lang)))))
      .catch(() => {});
  }, [lang]);

  const refreshBrowser = useCallback(() => {
    // Per agent, like companion: results are attributed by the names captured now.
    const names = agentNamesRef.current;
    Promise.all(names.map((n) => browserApi.pending(n).catch((): BrowserPending[] => [])))
      .then((per) =>
        setBrowserItems(filterNulls(per.flat().map((r) => browserPendingToItem(r, lang)))),
      )
      .catch(() => {});
  }, [lang]);

  const refresh = useCallback(() => {
    refreshHitl();
    refreshInstall();
    refreshCompanion();
    refreshBlocked();
    refreshSsh();
    refreshBrowser();
  }, [refreshHitl, refreshInstall, refreshCompanion, refreshBlocked, refreshSsh, refreshBrowser]);

  useEffect(() => {
    // No initial refresh() here — the [lang] effect below covers mount too.
    const unlistenHitl = listen("hitl-approval-needed", () => refreshHitl());
    const unlistenSsh = listen(SSH_REQUEST_EVENT, () => refreshSsh());
    const unlistenBrowser = listen(BROWSER_REQUEST_EVENT, () => refreshBrowser());
    const interval = setInterval(() => {
      // A gate parked by another process (a CLI workflow run) emits no Hub event.
      refreshHitl();
      refreshInstall();
      refreshBlocked();
      refreshSsh();
      refreshBrowser();
    }, POLL_INTERVAL_MS);

    return () => {
      unlistenHitl.then((fn) => fn()).catch(() => {});
      unlistenSsh.then((fn) => fn()).catch(() => {});
      unlistenBrowser.then((fn) => fn()).catch(() => {});
      clearInterval(interval);
    };
    // Re-subscribe on a language switch: the listener and the interval close
    // over the refresh callbacks, which bake `lang` into the card strings. With
    // `[]` the poll would keep restoring the pre-switch language.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [lang]);

  useEffect(() => {
    refresh();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [lang]);

  const agentIdentityKey = agents
    .map((a) => a.name)
    .sort()
    .join(",");

  useEffect(() => {
    refreshCompanion();
    refreshBrowser();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [agentIdentityKey]);

  const items = mergeInbox([hitlItems, installItems, companionItems, blockedItems, sshItems, browserItems]);

  return { items, hitlIncomplete, refresh };
}
