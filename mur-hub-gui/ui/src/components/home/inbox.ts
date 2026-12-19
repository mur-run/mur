export type InboxKind = "hitl" | "install" | "companion" | "upgrade_blocked" | "ssh_request" | "browser_request";

export interface InboxItem {
  kind: InboxKind;
  id: string; // unique within kind
  ts: number; // unix seconds, sort key
  title: string;
  subtitle: string;
  payload: unknown; // kind-specific, cast card
  /** Owning agent, set by the hitl and companion adapters; absent for global items. */
  agent?: string;
}

/**
 * Merge inbox items from multiple sources into a single list, sorted
 * descending by ts. Sort is stable for equal ts. Items are deduplicated by
 * `kind+id`, keeping the newest (highest ts) occurrence.
 */
export function mergeInbox(sources: InboxItem[][]): InboxItem[] {
  const newestByKey = new Map<string, InboxItem>();

  for (const source of sources) {
    for (const item of source) {
      const key = `${item.kind}:${item.id}`;
      const existing = newestByKey.get(key);
      if (!existing || item.ts > existing.ts) {
        newestByKey.set(key, item);
      }
    }
  }

  return Array.from(newestByKey.values())
    .map((item, index) => ({ item, index }))
    .sort((a, b) => b.item.ts - a.item.ts || a.index - b.index)
    .map(({ item }) => item);
}

/** Count all items in the inbox. */
export function inboxBadge(items: InboxItem[]): number {
  return items.length;
}

/**
 * Filter out session-dismissed items (keyed by `kind:id`, matching the key
 * NeedsYou cards use). This is the single source of truth for "what's
 * actually actionable" — apply it BEFORE both `inboxBadge()` and rendering
 * so the sidebar/Dock badge and the visible card list never drift apart.
 */
export function visibleInboxItems(
  items: InboxItem[],
  dismissed: ReadonlySet<string>,
): InboxItem[] {
  return items.filter((it) => !dismissed.has(`${it.kind}:${it.id}`));
}

/** How many non-HITL items Home shows before "View all" (Hub inbox spec §5). */
export const HOME_INBOX_LIMIT = 5;

export interface HomeSplit {
  /** Every HITL gate; never counted against the limit. */
  hitl: InboxItem[];
  /** The first `limit` non-HITL items, in input order. */
  rest: InboxItem[];
  /** How many non-HITL items did not fit in `rest`. */
  overflow: number;
}

/**
 * Split the visible inbox for Home: all HITL gates on top (a gate blocks
 * work, so a cap must never hide one), then at most `limit` other items.
 */
export function splitHome(
  items: InboxItem[],
  limit: number = HOME_INBOX_LIMIT,
): HomeSplit {
  const hitl = items.filter((it) => it.kind === "hitl");
  const others = items.filter((it) => it.kind !== "hitl");
  return {
    hitl,
    rest: others.slice(0, limit),
    overflow: Math.max(0, others.length - limit),
  };
}

/** Dock badge: HITL gates only (spec §7.1). The sidebar keeps `inboxBadge`. */
export function hitlBadge(items: InboxItem[]): number {
  return items.filter((it) => it.kind === "hitl").length;
}
