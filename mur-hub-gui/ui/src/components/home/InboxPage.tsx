import { NeedsYou } from "./NeedsYou";
import { splitHome, type InboxItem } from "./inbox";
import { useT } from "../../i18n";

interface Props {
  /** Every visible inbox item (already filtered by the caller's dismissed-set). */
  items: InboxItem[];
  onRefresh: () => void;
  onDismiss: (item: InboxItem) => void;
  onPeekAgent: (name: string) => void;
  onManageSchedules: () => void;
}

/**
 * The full inbox (Hub inbox spec §4): HITL gates first, then everything
 * else newest-first, then a link to schedule management. Reuses `NeedsYou`'s
 * per-kind card switch rather than copying it.
 */
export function InboxPage({ items, onRefresh, onDismiss, onPeekAgent, onManageSchedules }: Props) {
  const { t } = useT();
  // `splitHome` with an unbounded limit is the HITL-first ordering; the
  // other items keep their newest-first input order.
  const { hitl, rest } = splitHome(items, Number.POSITIVE_INFINITY);

  return (
    <div className="home-page">
      <h1 className="home-section__title">{t("inbox.title")}</h1>
      {items.length === 0 && <p className="home-empty__sub">{t("inbox.empty")}</p>}
      <NeedsYou
        items={hitl}
        title={t("home.needsApproval")}
        onRefresh={onRefresh}
        onDismiss={onDismiss}
        onPeekAgent={onPeekAgent}
      />
      <NeedsYou items={rest} onRefresh={onRefresh} onDismiss={onDismiss} onPeekAgent={onPeekAgent} />
      <button type="button" className="home-card__peek" onClick={onManageSchedules}>
        {t("home.manageSchedules")}
      </button>
    </div>
  );
}
