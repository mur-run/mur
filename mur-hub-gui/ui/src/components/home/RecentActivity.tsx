import type { AgentEntry } from "../../types";
import type { ChannelSummary } from "../../work/types";
import {
  channelTitle,
  displayNameMap,
  ordinalLabel,
  relativeTime,
  stateBadge,
  stateLabel,
} from "../../work/format";
import { isActivityChannel } from "./useChannels";
import { useT } from "../../i18n";

const MAX_ROWS = 8;

interface Props {
  /** Roster, for the untitled-channel fallback label (display names). */
  agents: AgentEntry[];
  channels: ChannelSummary[];
  nowMs: number;
  /** Jump to the chat for the clicked channel. */
  onOpen: (channel: ChannelSummary) => void;
}

/**
 * Recent cross-agent activity — the same `channel_list` activity channels
 * WorkView showed in its rail, ordered newest-first. Each row jumps to the
 * chat surface. Hidden when there is nothing.
 */
export function RecentActivity({ agents, channels, nowMs, onOpen }: Props) {
  const { t } = useT();
  const names = displayNameMap(agents);

  const rows = channels
    .filter(isActivityChannel)
    .slice()
    .sort((a, b) => b.updated_at.localeCompare(a.updated_at))
    .slice(0, MAX_ROWS);

  if (rows.length === 0) return null;

  return (
    <section className="home-section home-recent">
      <h2 className="home-section__title">{t("home.recentActivity")}</h2>
      <ul className="home-recent-list">
        {rows.map((ch) => (
          <li key={ch.id}>
            <button className="home-recent-row" onClick={() => onOpen(ch)}>
              <span className="home-recent-row__num">{ordinalLabel(ch.ordinal)}</span>
              <span className="home-recent-row__title">
                {channelTitle(ch, names)}
              </span>
              <span className="home-recent-row__sub">
                {ch.goal.trim() || ch.preview || ch.agents.join(", ")}
              </span>
              <span className={`work-badge work-badge--${stateBadge(ch.state)}`}>
                {stateLabel(ch.state, t)}
              </span>
              <span className="home-recent-row__meta">
                {relativeTime(ch.updated_at, nowMs)}
              </span>
            </button>
          </li>
        ))}
      </ul>
    </section>
  );
}
