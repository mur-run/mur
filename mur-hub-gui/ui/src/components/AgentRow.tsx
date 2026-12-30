import { invoke } from "@tauri-apps/api/core";
import type { AgentEntry, RuntimeState } from "../types";
import { avatarPreset, familyOf } from "../utils";
import { useT } from "../i18n";
import { PetFace } from "./PetFace";
import { StatusDot, statusOf } from "./shell/Status";

interface AgentRowProps {
  agent: AgentEntry;
  /** The supervisor's state, the same source as the Agents list, so the menu
   *  bar and the Hub never disagree about who is running. */
  runtime: RuntimeState | undefined;
}

export function AgentRow({ agent, runtime }: AgentRowProps) {
  const { t } = useT();
  const preset = avatarPreset(agent);
  const kind = statusOf(runtime);
  const subtitle = agent.role?.trim() || agent.model_id;
  return (
    <button
      type="button"
      className="agent-row"
      onClick={() => invoke("open_dashboard", { agentName: agent.name }).catch(console.error)}
    >
      <span className="agent-row__avatar">
        <PetFace presetId={preset} family={familyOf(preset)} expression="idle" size={28} animate={false} />
      </span>
      <span className="agent-row__info">
        <span className="agent-row__name">{agent.display_name}</span>
        <span className="agent-row__category" title={subtitle}>{subtitle}</span>
      </span>
      <StatusDot kind={kind} title={t(`status.${kind}`)} />
    </button>
  );
}
