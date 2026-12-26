// TypeScript types matching mur-gui-core Rust structs.

export type AgentStatus = "running" | "idle" | "stale";

export interface AgentEntry {
  name: string;
  display_name: string;
  category: "research" | "automation" | "monitor" | "notify" | "commerce" | "custom";
  status: AgentStatus;
  model_id: string;
  /** Active pet style preset id (e.g. "chiikawa"); drives the card avatar. */
  style_preset: string;
  /** Coarse role label (e.g. "Engineer") for grouping/filtering; null if unset. */
  role: string | null;
}

// RuntimeState matches mur-gui-core::sidecar::RuntimeState (#[serde(tag = "state")])
export type RuntimeState =
  | { state: "running"; pid: number }
  | { state: "stopped" }
  | { state: "restarting"; attempt: number; backoff_secs: number }
  | { state: "failed" };

export interface AgentRuntimeStatus {
  name: string;
  state: RuntimeState;
  /** Startup-override flags the live runtime booted with (CLI spelling);
   *  absent when it runs with normal permissions. */
  relaxed?: string[];
}

/** Mirrors the Rust `OverrideOutcome` serde shape (`tag = "kind"`). */
export type OverrideOutcome =
  | { kind: "applied"; late: boolean; detail: string | null }
  | { kind: "rejected"; reason: string; late: boolean; detail: string | null }
  | { kind: "failed"; detail: string }
  | { kind: "abandoned"; reason: string };

export interface OverrideReply {
  outcome: OverrideOutcome;
  message: string;
}

export interface NormalReply {
  ok: boolean;
  message: string;
}

// ── Appearance types ──────────────────────────────────────────────────────

export type BehaviorPreset = "quiet" | "normal" | "lively";

/** Built-in preset summary for the style picker. */
export interface PresetSummary {
  id: string;
  display_name: string;
  family: string;
  description: string;
}

export const BUILTIN_PRESETS: PresetSummary[] = [
  { id: "chiikawa",      display_name: "ちいかわ",       family: "chibi",    description: "Nagano-style soft pastel chibi" },
  { id: "sanrio-pastel", display_name: "Sanrio Pastel",  family: "chibi",    description: "Sanrio kawaii pastel style" },
  { id: "sumikko",       display_name: "Sumikko Gurashi", family: "chibi",   description: "Shy corner creatures" },
  { id: "shimeji-retro", display_name: "Shimeji Retro",  family: "pixel",    description: "Pixel / retro 8-bit sprite" },
  { id: "vtuber-soft",   display_name: "VTuber Soft",    family: "chibi",    description: "Soft anime VTuber style" },
  { id: "family-photo",  display_name: "Family Photo",   family: "polaroid", description: "Cartoon-ify your photo" },
];

// ── Detail panel types (Plan 3) ──────────────────────────────────────────────

export interface SkillView {
  path: string;
  /** Whether the backing file still parses + validates as a skill manifest. */
  loadable: boolean;
  /**
   * Why: "missing" = the file was never installed (dangling profile.yaml ref),
   * "malformed" = the file exists but no longer parses (#717), "corrupt" = the
   * ref itself is not a usable path (several refs concatenated into one entry),
   * so the skills it names may be installed and installing is not the fix.
   */
  status: "ok" | "missing" | "malformed" | "corrupt";
}

export interface InstalledAddonView {
  id: string;
  source: string;
  enabled: boolean;
  skills: string[];
  mcp: string[];
  commands: string[];
}

export interface InstalledSkillView {
  name: string;
  version: string;
  description: string;
  category: string;
  enabled: boolean;
  addon_id?: string | null;
}

/** Returned by the `agent_skill_install` command. */
export interface SkillInstallResult {
  detail: AgentDetail;
  /** Canonical id the skill was registered as, e.g. `skills/foo.yaml`. */
  installed_id: string;
}

export interface McpServerView {
  name: string;
  command: string;
  args: string[];
  enabled: boolean;
  addon_id?: string | null;
}

export type RenderStatusView =
  | { status: "pending" }
  | { status: "rendering"; done: number; total: number }
  | { status: "ready" }
  | { status: "failed"; reason: string };

/** Mirror of mur-core `perm_view::PermissionsView` (spec 2026-09-07 §1.1). */
export type Enforcement = "not_running" | "seal_unknown" | "advisory" | "enforcing";
export type GrantStatus =
  | { status: "unverified" }
  | { status: "effective" }
  | { status: "dropped"; reason: string };
export type McpScope = "unbounded" | "own_hosts" | "all_audited" | "off";
export type ToolPolicy = "allow" | "ask" | "deny";
export interface PathGrantView { raw: string; expanded: string; status: GrantStatus }
export interface PathsView { read: PathGrantView[]; write: PathGrantView[]; deny: PathGrantView[]; no_delete?: PathGrantView[] }
export interface OutboundView {
  mode: "unrestricted" | "restricted" | "proxyonly" | "off";
  allow_hosts: string[];
  /** Built-in web ports (80/443/8080/8443) — always open under `restricted`. */
  base_ports: number[];
  /** Extra ports the user granted; honored under `restricted` only. */
  allow_ports: number[];
  model_host_always_allowed: boolean;
}
export interface McpNetView {
  name: string;
  mode: "inherit" | "restricted" | "broad_audited" | "off";
  scope: McpScope;
  allow_hosts: string[];
  deny_hosts: string[];
}
export interface ProcessesView {
  spawn_mode: "allowlist" | "any" | "none" | "strict";
  allowed: string[];
  allowed_dirs: string[];
}
export interface ToolRuleView { pattern: string; policy: ToolPolicy; risk: string | null }
export interface LimitsView {
  cpu_seconds: number | null;
  memory_mb: number;
  file_descriptors: number;
  processes: number;
}
export interface PermissionsView {
  enforcement: Enforcement;
  sandbox_mode: string | null;
  grants_drifted: boolean;
  /** Absent when no startup override is applied. */
  relaxed_by_override?: { nonce: string; flags: string[] };
  runtime_outbound: OutboundView;
  mcp_servers: McpNetView[];
  filesystem: PathsView;
  processes: ProcessesView;
  tools: ToolRuleView[];
  llm: "allowed" | "off";
  limits: LimitsView;
  fail_closed_on_sandbox_error: boolean;
  /** Layer-3 intent check; `null` = off. The model may only raise a tier. */
  intent_check: { model_ref: string; timeout_ms?: number | null } | null;
}

export interface AgentDetail {
  persona_category: string;
  persona_description: string;
  persona_tone: string;
  persona_risk: string;
  persona_verbosity: string;
  style_preset: string;
  render_status: RenderStatusView;
  behavior_preset: string;
  skills: SkillView[];
  installed_skills: InstalledSkillView[];
  mcp_servers: McpServerView[];
  capabilities: string[];
  permissions: PermissionsView;
  model_ref: string | null;
  model_provider: string;
  model_name: string;
  /** Current effort, already narrowed to what this agent's model accepts. */
  effort: string | null;
  /** What the profile actually holds. When it differs from `effort`, the
   *  stored level has no step on this model — say so rather than showing the
   *  narrowed card as if it were the setting. */
  effort_stored: string | null;
  /** Levels THIS model takes. Never hardcode a list — the set is a property
   *  of the model (deepseek-v4 has no `medium`, pre-4.7 Claude no `xhigh`). */
  effort_levels: string[];
  role: string | null;
  display_name: string;
  agent_name: string;
  addons: InstalledAddonView[];
}

export type { ModelOption } from "./components/modelPicker";

export interface DetailPatch {
  role?: string;
  persona_category?: string;
  persona_description?: string;
  persona_tone?: string;
  persona_risk?: string;
  persona_verbosity?: string;
  style_preset?: string;
  source_image_path?: string;
  behavior_preset?: string;
  model_ref?: string;
  /** Level name, or "" to clear back to the provider default. */
  effort?: string;
}

export type DetailTab =
  | "persona"
  | "style"
  | "behavior"
  | "skills"
  | "mcp"
  | "permissions"
  | "inbox"
  | "mobile"
  | "memory"
  | "plugins"
  | "schedule";

export const ALL_DETAIL_TABS: DetailTab[] = [
  "persona",
  "style",
  "behavior",
  "skills",
  "mcp",
  "permissions",
  "inbox",
  "mobile",
  "memory",
  "plugins",
  "schedule",
];

export interface NotifConfig {
  enabled: boolean;
  daily_cap: number;
  quiet_hours_enabled: boolean;
  quiet_start: string;
  quiet_end: string;
}

export interface NotifPatch {
  enabled?: boolean;
  daily_cap?: number;
  quiet_hours_enabled?: boolean;
  quiet_start?: string;
  quiet_end?: string;
}

export const TAB_LABELS: Record<DetailTab, string> = {
  persona: "Persona",
  style: "Style",
  behavior: "Behavior",
  skills: "Skills",
  mcp: "MCP",
  permissions: "Permissions",
  inbox: "Inbox",
  mobile: "Mobile",
  memory: "Memory",
  plugins: "Plugins",
  schedule: "Schedule",
};

export interface MemoryView {
  relationship: string;
  formality: string;
  first_memory: string;
  sys_prompt: string;
  companion_initialised: boolean;
}

export interface MemoryPatch {
  relationship?: string;
  formality?: string;
  first_memory?: string;
  sys_prompt?: string;
}

export interface HitlRequest {
  agent: string;
  hitl_id: string;
  tool_name: string;
  tool_input: Record<string, unknown>;
  prompt: string;
  timeout_ms: number;
  /** P3: canonical hash of (tool, input, agent); what a remembered decision is keyed on. */
  action_hash?: string;
  /** Hash of the call as the Hub received it; sent back unchanged with the
   *  answer, so the agent can tell which call the person was looking at. */
  shown_hash?: string;
  /** All that `shown_hash` covers, with hidden and text-reversing characters
   *  spelled out. The card shows this, never the raw call. */
  shown_text?: string;
  /** P3: shared by every call of one LLM response. */
  batch_id?: string;
  /** Channel the turn runs in; a session answer is scoped to it. */
  channel_id?: string | null;
  /** What "don't ask again this session" would cover; absent = keep asking. */
  session_grant?: { key: string; label: string; terminal?: boolean };
  /** Input to a terminal, decoded: what is typed, then where it goes. */
  terminal_lines?: string[];
  /** The Hub already allowed this call from a session answer: show, don't ask. */
  auto_allowed?: boolean;
}

/** `hitl-approval-needed` payload: legacy single-call fields plus, from a P3 runtime, `calls`. */
export interface HitlBatchPayload extends HitlRequest {
  calls?: Array<
    Pick<
      HitlRequest,
      "hitl_id" | "tool_name" | "tool_input" | "action_hash" | "shown_hash" | "shown_text" | "session_grant" | "terminal_lines"
    > & {
      step_id?: string;
      prompt?: string;
    }
  >;
}

/** `nudge_status` — state of the "connect a smarter brain" nudge. */
export interface NudgeStatus {
  /** The user pressed "no thanks" at some point — never nag again. */
  dismissed: boolean;
  /** Human-readable name of the concierge's current model, for display. */
  model: string | null;
  /** Only true while the concierge is still on the brain it shipped with. */
  stock_brain: boolean;
}
