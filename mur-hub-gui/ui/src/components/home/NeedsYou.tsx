import { useState } from "react";
import { useT } from "../../i18n";
import type { InboxItem } from "./inbox";
import type {
  RawHitl,
  RawInstall,
  RawCompanionEvent,
  RawBlockedItem,
} from "./useInbox";
import { InboxIcon } from "./InboxIcon";
import { isHighRisk, riskLabel } from "./risk";
import { useMoveGuard } from "./useMoveGuard";
import { useGateAnswer } from "./useGateAnswer";
import { SshInboxCard } from "../ssh/SshInboxCard";
import { BrowserInboxCard } from "../browser/BrowserInboxCard";
import type { PendingView as BrowserPendingView } from "../browser/browserApi";
import type { PendingView } from "../ssh/sshApi";

interface Props {
  /** Already filtered by the caller's dismissed-set (single source of truth). */
  items: InboxItem[];
  /** Some approvals could not be read: say so, or their absence reads as "none". */
  incomplete: boolean;
  /** Re-pull the inbox after an action resolves an item. */
  onRefresh: () => void;
  /** Dismiss an item for this session; owned by the caller so the badge stays in sync. */
  onDismiss: (item: InboxItem) => void;
  /** Peek the owning agent's conversation (spec 3(b) §4). */
  onPeekAgent: (name: string) => void;
}

/**
 * Unified inbox — one card per pending item, dispatched by kind. Hidden
 * entirely when there is nothing to act on and nothing it failed to read.
 * `items` arrives pre-filtered by the caller's dismissed-set so this list and
 * the sidebar/Dock badge never drift apart.
 */
export function NeedsYou({ items, incomplete, onRefresh, onDismiss, onPeekAgent }: Props) {
  const { t } = useT();
  // An answered card leaves the list, a new one comes in, or a card changes its
  // size: the others move. A card that stayed where it is keeps working.
  const { listRef, onClickCapture } = useMoveGuard(items);

  if (items.length === 0 && !incomplete) return null;

  return (
    <section className="home-section home-needs-you" onClickCapture={onClickCapture}>
      <h2 className="home-section__title">{t("home.needsYou")}</h2>
      {items.length > 0 && <div className="home-cards" ref={listRef}>
        {items.map((it) => {
          switch (it.kind) {
            case "hitl":
              return (
                <HitlInboxCard
                  key={`hitl:${it.id}`}
                  item={it}
                  raw={it.payload as RawHitl}
                  onResolved={() => {
                    // Gone at once: the re-pull reads every channel, and one
                    // already in flight may still list this gate.
                    onDismiss(it);
                    onRefresh();
                  }}
                  onPeekAgent={onPeekAgent}
                />
              );
            case "install":
              return (
                <InstallInboxCard
                  key={`install:${it.id}`}
                  item={it}
                  raw={it.payload as RawInstall}
                />
              );
            case "companion":
              return (
                <CompanionInboxCard
                  key={`companion:${it.id}`}
                  item={it}
                  raw={it.payload as RawCompanionEvent}
                  onPeekAgent={onPeekAgent}
                />
              );
            case "upgrade_blocked":
              return (
                <UpgradeBlockedCard
                  key={`upgrade:${it.id}`}
                  item={it}
                  raw={it.payload as RawBlockedItem}
                  onKeep={() => onDismiss(it)}
                />
              );
            case "ssh_request":
              return (
                <SshInboxCard
                  key={`ssh:${it.id}`}
                  item={it}
                  raw={it.payload as PendingView}
                  onResolved={onRefresh}
                  onPeekAgent={onPeekAgent}
                />
              );
            case "browser_request":
              return (
                <BrowserInboxCard
                  key={`browser:${it.id}`}
                  item={it}
                  raw={it.payload as BrowserPendingView}
                  onResolved={onRefresh}
                  onPeekAgent={onPeekAgent}
                />
              );
            default:
              return null;
          }
        })}
      </div>}
      {/* Below the cards: above, it would move them under the pointer. */}
      {incomplete && <p className="home-card__err" role="status">{t("home.hitl.incomplete")}</p>}
    </section>
  );
}

// ── HITL card ───────────────────────────────────────────────────────────────
// The Home inbox rolls up CHANNEL/workflow HITL gates (`hitl_pending_list`),
// so it responds via `channel_hitl_respond` (same as `mur channel approve`),
// NOT the per-agent `agent_hitl_respond` that the in-chat HitlCard uses. It
// reuses the `.hitl-card` styling for a consistent look.
function HitlInboxCard({
  item,
  raw,
  onResolved,
  onPeekAgent,
}: {
  item: InboxItem;
  raw: RawHitl;
  onResolved: () => void;
  onPeekAgent: (name: string) => void;
}) {
  const { t } = useT();
  const agent = item.agent;
  const { busy, err, respond } = useGateAnswer(raw, onResolved);

  return (
    <div className="home-card hitl-card">
      <div className="hitl-card__header">
        <InboxIcon kind="approval" />
        <span className="hitl-card__title">{item.title}</span>
        {raw.risk && <span className={`home-card__tag${isHighRisk(raw.risk) ? " home-card__tag--danger" : ""}`}>{riskLabel(raw.risk, t)}</span>}
        {agent && (
          <button type="button" className="home-card__peek" onClick={() => onPeekAgent(agent)}>
            {t("peek.viewConversation")}
          </button>
        )}
      </div>
      {raw.note && <div className="hitl-card__prompt">{t("hitl.stepNote", { note: raw.note })}</div>}
      {raw.action ? <pre className="hitl-args">{raw.action}</pre> : <p className="home-card__body">{item.subtitle}</p>}
      <div className="hitl-card__actions">
        <button
          className="btn btn--primary hitl-card__btn--allow"
          onClick={() => respond(true)}
          disabled={busy || !raw.action}
        >
          {t("home.hitl.approve")}
        </button>
        <button
          className="btn btn--danger hitl-card__btn--deny"
          onClick={() => respond(false)}
          disabled={busy}
        >
          {t("home.hitl.deny")}
        </button>
      </div>
      {err && <p className="home-card__err">{err}</p>}
    </div>
  );
}

// ── Install card ────────────────────────────────────────────────────────────
// The consent DIALOG (InstallInboxModal) is always mounted at the app root and
// auto-opens whenever an install request is pending, so this summary card just
// surfaces it in the inbox. The button re-triggers the watcher refresh so the
// modal is guaranteed present.
function InstallInboxCard({ item, raw }: { item: InboxItem; raw: RawInstall }) {
  return (
    <div className="home-card home-card--install">
      <div className="home-card__head">
        <InboxIcon kind="install" />
        <span className="home-card__title">{item.title}</span>
        {raw.is_official && (
          <span className="home-card__tag home-card__tag--official">MUR</span>
        )}
      </div>
      <p className="home-card__body">{item.subtitle}</p>
    </div>
  );
}

// ── Companion card ──────────────────────────────────────────────────────────
// Reuses the CompanionInbox message styling (`.inbox-msg`).
function CompanionInboxCard({
  item,
  raw,
  onPeekAgent,
}: {
  item: InboxItem;
  raw: RawCompanionEvent;
  onPeekAgent: (name: string) => void;
}) {
  const { t } = useT();
  const agent = item.agent;
  return (
    <div className="home-card">
      <div className="home-card__head">
        <span className="home-card__title home-card__title--situation">{item.title}</span>
        {agent && (
          <button type="button" className="home-card__peek" onClick={() => onPeekAgent(agent)}>
            {t("peek.viewConversation")}
          </button>
        )}
        <span className="inbox-time">
          {new Date(raw.generated_at).toLocaleTimeString([], {
            hour: "2-digit",
            minute: "2-digit",
          })}
        </span>
      </div>
      <p className="home-card__body">{item.subtitle}</p>
    </div>
  );
}

// ── Blocked-upgrade card ────────────────────────────────────────────────────
// keep = dismiss for this session (local). overwrite = there is no single-skill
// apply command, so we surface the exact CLI to run rather than inventing
// backend. No local↔registry diff command exists, so no diff button.
function UpgradeBlockedCard({
  item,
  raw,
  onKeep,
}: {
  item: InboxItem;
  raw: RawBlockedItem;
  onKeep: () => void;
}) {
  const { t } = useT();
  const [confirming, setConfirming] = useState(false);

  return (
    <div className="home-card home-card--upgrade">
      <div className="home-card__head">
        <InboxIcon kind="upgrade" />
        <span className="home-card__title">{item.title}</span>
      </div>
      <p className="home-card__body">{item.subtitle}</p>
      {confirming ? (
        <div className="home-card__confirm">
          <p className="home-card__title-sm">{t("home.upgrade.overwriteTitle")}</p>
          <p className="home-card__body">{t("home.upgrade.overwriteHint")}</p>
          <div className="home-card__actions">
            <button
              className="btn btn--sm btn--secondary"
              onClick={() => setConfirming(false)}
            >
              {t("home.upgrade.dismiss")}
            </button>
          </div>
        </div>
      ) : (
        <div className="home-card__actions">
          <button className="btn btn--sm btn--secondary" onClick={onKeep}>
            {t("home.upgrade.keep")}
          </button>
          <button
            className="btn btn--sm btn--primary"
            onClick={() => setConfirming(true)}
            title={raw.dir}
          >
            {t("home.upgrade.overwrite")}
          </button>
        </div>
      )}
    </div>
  );
}
