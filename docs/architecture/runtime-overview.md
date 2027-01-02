# Runtime Overview — Detailed Reference

This document holds detail moved out of `CLAUDE.md` to keep the per-session context lean. CLAUDE.md retains the operational pointers; everything below is reference material.

> Last consolidated: 2026-05-08.

---

## Other CLI Modules

- **`verify.rs`** — Documentation verification engine: parses claims (file paths, CLI commands, code refs) from Markdown and checks them against the project. Known commands are auto-derived from the clap command tree at runtime.
- **`server.rs`** — Axum-based local API server (Phase 0 feature)
- **`community.rs`** — Community pattern browser
- **`dashboard.rs`** — Terminal overview
- **`interactive.rs`** — `dialoguer`-powered interactive pattern creation
- **`cmd/migrate_patterns.rs`** — one-shot data migrations (`mur migrate --patterns`)
- **`auth.rs`** — Trust levels for community patterns

## Ambient capture & harvest (2026-06-11)

Hooks write every prompt / post-tool / stop event to
`~/.mur/session/recordings/<session_id>.jsonl` (config `session.capture:
ambient|manual|off`; secrets scrubbed at write; `session.retention_days` GC via
`mur session gc`, spawned from the session-start hook). `mur in` marks the
current session as important. `mur session gc` also runs the zero-token
heuristic harvest gate (`harvest.*` config) and writes workflow proposals to
`~/.mur/inbox/workflow-proposals/`; `mur out` reviews them — accept creates a
draft workflow with skeleton steps, runnable via `mur run <name>`. The
session-start hook prints a one-line pending-proposals hint (spec §3.8 tier 1).

- Spec: `docs/superpowers/specs/2026-06-11-mur-ambient-capture-and-harvest-design.md`
- Modules: `mur-core/src/session/ambient.rs`, `mur-core/src/harvest/`

## Channels (unified work object, 2026-06-15)

`~/.mur/channels/<id>/` holds one Channel each:
- `events.jsonl` — append-only event stream (source of truth).
- `channel.yaml` — manifest cache (goal/state/participants), recomputable from the log.

`~/.mur/index/channels/channels.db` is a rebuildable SQLite read-model (channel list / "my
work" inbox). Rebuild with `mur internals reindex`. Import legacy CLI transcripts
with `mur internals migrate-channels`.

**channel/delegate (v3d-2 peer-writes-own):** Sandboxed members get write access to both the channel store (`~/.mur/channels`) and the channel read-model subdir (`~/.mur/index/channels` — only that subdir: `capabilities.json` and the lance stores under `~/.mur/index` stay unwritable); independently, a failed manifest/SQLite refresh after a successful append is a warning, not an error — `events.jsonl` is the record and the index is rebuildable.

Spec: `docs/superpowers/specs/2026-06-15-unified-channel-design.md`.

## Channel consult (`Ask` / `AskReply`)

One agent asks another a question and gets an answer that can draw only on
files *both* could read. Spec:
`docs/superpowers/specs/2026-09-26-channel-consult-design.md`.

**Status:** on. Readers shipped in v2.99.0; the `ask` tool
(`mur-agent-runtime/src/tools/ask/mod.rs`) is registered for every agent whose
profile does not deny it, on the platforms where `channel/consult` answers
(macOS today; see Platforms below).

**Event kinds** (`mur-common/src/channel.rs`): `EventKind::Ask` carries
`AskPayload { to, question, expires_at_ms, nonce }`; `EventKind::AskReply`
carries `AskReplyPayload { nonce, text }`. Both are signed by their author's
own key (actor `Agent{self}`). Readers that treat any agent-authored event as
progress, a reply or a final answer filter both kinds out: fleet stuck
detection and done-marker, fleet reply printing, the deep-research final
answer. `mur agent cli` follow and the Hub chat tab render them as consult
lines.

**Asker side — `ask` tool.** Checks `communication.sends_to` and that the
answerer's `agent.sock` exists *before* writing anything, then appends a
self-signed `Ask` (random nonce, deadline `consult.ask_expiry_secs` from
config, default 600 s, `0` means the default) to the asker's own ask channel —
one per agent, id kept in `<agent_home>/ask-channel`, like the schedule
channel. It then dials `channel/consult(channel_id, nonce)` on the answerer via
`protocol::peer_dial` (the runtime cannot use `mur-core`'s dialer) and returns
the answer. The dial carries no scope.

**Answerer side — `channel/consult`**
(`mur-agent-runtime/src/protocol/methods/channel_consult/`, needs A2A proto 5;
an older peer gets a "restart the agent" hint instead of `-32601`). The dialer is neither trusted nor identified: the `Ask`
authenticates itself. Checks, in order, each a named refusal:
1. the runner is the built-in agentic loop (a CLI backend is refused before
   anything is read or recorded);
2. the platform (below);
3. exactly one `Ask` carries the nonce;
4. its actor is an agent with a valid name;
5. its signature verifies against that agent's key — always, regardless of
   `MUR_CHANNEL_REQUIRE_SIG`;
6. `to` is this agent and `expires_at_ms` has not passed;
7. `(asker, nonce)` has not been answered (`<agent_home>/consult-ledger.json`,
   pruned past expiry; a claim is released if the turn never runs);
8. the asker's read scope, derived from the asker's own `profile.yaml`.

The consult turn offers and dispatches only `read_file`, and a path is readable
only if both agents could read it in their own turns: the asker's *effective*
policy (implicit grants and self-protected denies included, its own launch
chain) is checked a second time inside the shared read decision, so it covers
the project-instructions loader too. The scope is a turn-local
(`mur-agent-runtime/src/task_runner/consult_scope.rs`) and never leaks into a
concurrent ordinary turn. The answer is appended as a self-signed `AskReply`.

**Trust model and caveats.**
- The scope bounds what the answer can *draw on*, not who reads it: the
  `AskReply` is as public as the channel, so a replayed `Ask` reveals nothing
  not already posted.
- **Memory is not scoped.** `recall` and injected memories reach the consult
  turn as in any turn, so an answer can reflect what the answerer remembers
  regardless of file scope. User-facing docs must say so.
- **Platforms:** only macOS answers, because only there is an agent's own
  `profile.yaml` kernel-protected from the agent's `bash`. Linux refuses until
  the Landlock cage can deny inside an allow; FreeBSD and Windows refuse as
  unchecked (`docs/platforms/freebsd-audit.md`).

**Mixed versions.** The store derives the next `seq` from a minimal `{seq}`
parse of every line, whatever its kind (`mur-channel/src/store/append.rs`), so
a binary that cannot parse `Ask` still never reuses its `seq`. A binary older
than that change can: its next append silently collides with the `Ask`'s `seq`
and is dropped by the index and every `seq > since` cursor. Hence readers in
one release, writers in the next.

## Pattern pipeline removal (workflow-engine v2 P1a+P1b, 2026-06-11)

The legacy Pattern pipeline is removed; skills + workflows are the knowledge
objects, harvest proposals are the candidate feed:

- `mur migrate --patterns` — one-shot: exports `~/.mur/patterns/*.yaml` to
  `~/.mur/exported-patterns/*.md`, then deletes `patterns/` and
  `fingerprints.jsonl`. Run once after upgrading.
- Removed: `capture/emergence.rs` (fingerprint mining), pattern injection
  (`format_unified_injection_with_store`, `record_injection`), Pattern-typed
  scorer wrappers (`ScoredPattern`, `score_and_rank_hybrid*`). The dead
  `mur evolve` / `mur emerge` / `mur learn` background spawns are gone
  (those subcommands never existed).
- Repointed: nudges + `mur skill suggest` source candidates from the harvest
  inbox (`nudge::HarvestProposalSource`); `mur context` / `do_context` /
  `context_api::retrieve` score skills via `score_and_rank_generic`;
  `mur sync` writes Stable skills into tool configs; `mur out --action
  analyze` and the stop-menu Analyze call `extract_workflow_llm` directly and
  save a draft workflow.
- Transitional: `Pattern` keeps its `Retrievable` impl;
  `context_api::ingest`/`submit_feedback` still write Patterns until the Notes
  migration. Cloud pattern payloads from older servers are ignored on pull.
- Spec: `docs/superpowers/specs/2026-05-28-mur-workflow-engine-design-v2.md`
- Plan: `docs/superpowers/plans/2026-06-11-workflow-engine-w3a-pattern-removal.md`

## Workflow engine P3 — DAG executor (2026-06-11)

Unified DAG executor for `category: Workflow` skills (`mur-core/src/executor/dag.rs`). Loads a
`Procedure` with `ProcedureStep` (id, depends_on, command, on_failure, retry, needs_approval),
topo-sorts via Kahn's algorithm, groups steps by rank, and executes each rank concurrently via
`tokio::spawn`. Every step writes a run-ledger record (`SkillEvent::Execution` via `record_run`).

- **Command-mode** (`command: Some`): runs via `sh -c` with exit-code gating, `{{var}}` substitution,
  `{{input}}` piping, configurable timeout, and `FailureAction::{Abort, Skip, Retry}` handling.
- **Intent-mode** (`command: None`): prints the resolved instruction/tool to stderr, marks
  `skipped_intent` in the ledger (never silently dropped — v2 decision #2).
- **`needs_approval`**: TTY → dialoguer prompt; non-TTY → auto-skip (`--yes` flag bypasses).
- `mur workflow run <name>` gains a skill fallback: after the legacy `WorkflowYamlStore` search, it
  scans `~/.mur/skills/` for a matching `category: Workflow` skill and executes it via the DAG executor.


Schema/library layer for the v2 executor (P3 follows):

- `ProcedureStep` gains executable-DAG fields: `id`, `depends_on`, `command`,
  `on_failure`, `retry`, `timeout_secs`, `needs_approval` (all serde-default;
  step order derives from the dependency topology, decision #1).
- ONE `Variable` type in `skill::manifest` (typed `VarType`, string `default`
  with `default_value` alias, `choices`); `workflow::Variable` re-exports it
  (decision #3). `FailureAction`/`RetryConfig` moved to `skill::manifest`
  (decision #6 prerequisite).
- Run-ledger = enriched `SkillEvent::Execution` in the existing per-skill
  `events.jsonl` (`duration_ms`, `exit_code`, `env_class`, `confidence`,
  `trigger`); `record_run()` is the write path; `env_class.rs` classifies
  workflow-vs-environment failures so a flaky network never marks a workflow
  Broken. Fleet-sync dedup keys are unchanged.
- `mur skill schema [--out path]` emits the manifest JSON Schema (Hub DAG
  editor contract).

## Sources Pipeline (P1.4)

All adapters shipped: Obsidian + Notion + Joplin; `--watch` + `install-schedule`; `format_notes_section` helper ready.

An alternate input to `store/` lives in `mur-core/src/sources/` — `KnowledgeSource` adapters pull documents from external note apps into the same retrieve pipeline as patterns. The vector store is abstracted behind `store::vector::VectorStore` (impls: `LanceDbStore` now; `QdrantStore` P1.3).

- Spec: `docs/superpowers/specs/2026-04-20-mur-sources-integration-design.md`

## CLI Subcommand Detail

### `mur agent <subcommand>` — full surface

Subcommands: `create`, `list`, `status`, `stop`, `remove`, `rename`, `send`, `card`, `cli <name>... [--resume] [--auto]` (interactive streaming TUI chat with a running agent; multiple names open one multiplexer pane per agent; non-TTY stdin/stdout falls back to plain streamed text; the `murmur` symlink is the quick form — `murmur a1 a2` ≡ `mur agent cli a1 a2`), `install-service`, `prompt {show|edit|set}`, `mcp {add|list|remove|rename}`, `skill {add|list|remove|show}`, `perm {show|set-mode|allow-host|deny-host|list-hosts|allow-read|allow-write|deny-path|allow-spawn|deny-spawn|set-limit}`, `secret {set|list|delete}`, `export {--format=pkg|bin|gui}`, `doctor [--format ...]`, `stats`, `logs`. The runtime binary that backs each agent lives in `mur-agent-runtime/`.

### `mur agent doctor [--format pkg|bin|gui|all] [--json]`

Pre-flight prereq check for export targets (no build, just diagnostics). Same logic is reused as the fail-fast step inside `--format gui` export pipeline.

### `mur model {add|list|show|remove|migrate}`

Manage `~/.mur/models.yaml` (provider/model/secret-ref registry). `migrate` walks existing agent profiles and synthesizes registry entries idempotently. Agents opt in via `profile.yaml`'s `model_ref:` field; supervisor resolves `model_ref → registry → SecretRef`, falling back to the legacy inline `model:` block. See `docs/superpowers/specs/2026-04-29-model-registry-and-secret-refs-design.md`.

### `mur agent secret {set|list|delete}`

OS-keychain CRUD for an agent's secrets (account format `{agent}/{KEY}`, service `mur-agent`). `set` uses a hidden prompt via `rpassword` when no inline value is given.

### `mur agent hitl {list|forget}`

Gate B remembers each chat-turn approval answer for `APPROVAL_TTL_SECS` (7 days) as a signed `HitlResponse` in the agent's decision channel, and replays it instead of asking. `list` shows what is being replayed (verdict, a redacted tool/target label, age, expiry); `forget <hash-prefix>` or `forget --all` makes the agent ask again. Both are A2A methods (`hitl/list`, `hitl/forget`, proto 3) served by the running runtime, because a revocation is a signed `Note` appended with the agent key — nothing is deleted from the log (#1770). A revocation cancels covered decisions not newer than it; one recorded later stands. The label is built by `mur_common::hitl::label` from an allowlisted field per tool, redacted before it is truncated. For a shell command above the `write` tier it also carries a risk note — `bash [privileged: sudo; ssh web.example.com]: sed` — with the tier, the rule that set it, and the `ssh` hosts, so host names are stored in the decision log (user names, ports and command text are not). `?` stands for a host that could not be read exactly. The note is display only and does not affect tiers or grants; what it cannot see is listed in `label/ssh_host.rs`. Decisions recorded before #1806 list as hash only.

### Proved-read `bash` and its trust boundary

`mur_common::hitl::dest::classify_bash` proves some `bash` commands read-only so they can run without a prompt. A proof covers only the command text, so it rests on two assumptions the sandbox (not the classifier) enforces: the vault `PATH` and the sealed exec directories are trusted — the agent cannot write to them — so a proved `ls` or `cat` resolves to the real binary. Before a proved command runs, `scrub_proved_env` (`mur-agent-runtime/src/tools/bash_env.rs`) drops imported functions, opaque bindings and every name in `SHELL_STARTUP_ENV` (`BASH_ENV`, `ENV`, `SHELLOPTS`, `BASHOPTS`, `POSIXLY_CORRECT`, `EXECIGNORE`), since each changes bash before the first line or how it resolves a command and the proof sees none of it. Unproved commands keep their environment on purpose: they go to a human, who approves the command together with the environment it runs in (#2949, #2958).

### HITL layer 4: reviewer

The tier gate has four layers: (1) the sandbox/entitlement floor, which denies regardless of anything below; (2) the static tier in `mur_common::hitl::tool_tier`; (3) the intent check (`profile.yaml hitl.intent_check`, `mur_common::hitl::intent`), a model that may raise a `bash` call's tier but never lower one; (4) the reviewer below.

A model that may release a narrow, restorable class of `Destructive` calls (spec `2026-10-20-hitl-reviewer-model-design`; code in `mur-common/src/hitl/reviewer/` and `mur-core/src/cmd/agent/cli/reviewer/`). `shadow` records its verdict and never acts on it. `on` lets it release a call; it is refused until the owner has signed an eval record for the model.

- **Eligible (§4):** an allowlist, not a denylist. The runtime computes `reviewer_eligible` per call and sends it on `tool/approval_needed`; a missing field reads as `false`. A call qualifies only when its static tier equals its final tier and is `Destructive`, every operand parses as a local path, every path resolves inside the open turn track (no symlinks, nothing under `mur_track::turn::SKIP_DIRS`), and the turn has an `OpenTrack`. Network-originating commands, git ref or object-store writes, unresolvable paths, a call a hook, the intent check or a user rule already sent to a human, and any call after an unresolved human deny in the conversation are never eligible.
- **Where it runs (§5.1a):** only in the interactive TUI, which alone sets the reviewer flag (`ReviewerSession::for_tui`), and only for turns the user typed. Never in plain or piped `mur agent cli`, the MCP shim, the fleet-review driver, `settle_headless`, or the runtime, which only computes eligibility. It runs after the auto-approve lanes, which never admit `Destructive` anyway.
- **Shadow verdicts are notes, never responses (§9):** the CLI sends the verdict through the A2A method `hitl/shadow_verdict`; the runtime writes it as an audit-only `HitlShadowVerdict` `Note` under idempotency key `hitl-shadow:<hitl_id>`. It is never a `HitlResponse` and never goes through `tool/hitl_respond`, so no gate settles on it and `live_decisions` never replays it. The human's prompt is the only thing that settles the call.
- **Human-surface allowlist (§7):** gate A, the wait loop and remembered-decision replay count an answer only if its `surface` is in `mur_common::hitl::surface::HUMAN_SURFACES`. `reviewer`, `shadow`, `auto`, `policy` and unknown surfaces never settle a gate and are never replayed; remembered `auto` and `unknown` rows recorded before this change no longer replay either.
- **Config:** `hitl.reviewer: { mode: off | shadow | on, model: <models.yaml id> }` in the agent profile; when the profile leaves it unset, the global `config.yaml` `hitl.reviewer` applies, otherwise off. With no model the reviewer is off. Also `timeout_ms`, `breaker_failures` (default 3) and `checkpoint_cap_bytes` (default 64 MiB, provisional; a call over it goes to the human). `mode_in_force` (`mur_common::hitl::reviewer::config`) is the one function that decides the mode; the TUI calls it at start and before every gate, so a switch to `off` stops an open chat from sending more to the model; the runtime calls it again for every release, so the runtime never trusts a mode the CLI claims.
- **Hub:** the Permissions tab has the mode switch, the releases and each one's undo (`reviewer_overview`, `set_reviewer_mode`, `undo_release`). Setting the mode writes the whole block into the agent's profile, so an inherited global block is copied and later global changes no longer reach that agent.
- **What unlocks `on` (§10.1):** `mur agent hitl <agent> reviewer-eval <model>` runs the offline corpora (`mur-common/corpus/reviewer/`, compiled in) and, when the model releases none of them, writes `~/.mur/reviewer/evals/<id>.json` signed with the owner's identity key. An agent sandbox cannot read that key. A run that releases any case writes a signed failing record over an earlier pass, even if a later model call fails; a run that ends on a failed call before any release changes nothing. The record is void once the id resolves to another provider, model or endpoint, or the prompt, the output token limit or the corpora change. `mur model doctor` reports why a configured `on` is refused.
- **A release (§4.3, §6, §7):** the TUI asks the reviewer before opening the panel and sends an honoured `allow` through `tool/hitl_respond` with `surface: "reviewer"` and a `reviewer_verdict`. That is a claim. Right before the call runs, the runtime (`tools/guarded/release.rs`) checks the breaker, resolves the paths again, copies them to `hitl-checkpoints/<hitl_id>` in the track's private git dir (refused when the project's copy of any of those files is one the turn undo would skip: a symlink, or content the secret redactor fires on), and writes the signed row under `hitl-review:<hitl_id>`. Only then does it send `tool/reviewer_released`, which is what makes the TUI print the undo command. If any step fails, the release is void and the human gets a new request. A release is never remembered. A turn that had one is kept, not promoted, when its undo snapshot cannot be saved (`kept_undo_unavailable`).
- **Undo:** `mur agent hitl <agent> undo <hitl_id>` restores the checkpoint while the turn is running. If something new was written at a deleted path since, it restores nothing and names those paths; `--force` replaces them. A restore that fails part-way puts back what was there. After the turn it names `mur agent turn undo`. `hitl/undo_route.rs` decides which undo applies for both the command and the `releases` list: a turn kept as `kept_undo_unavailable` has none, so they say where its track and the deleted files are instead. Either undo trips the breaker, `mur agent turn undo` only when the reviewer released a call in that turn. For a stopped agent the CLI writes the trip itself, holding `running.sentinel`. If the trip cannot be recorded, the files are still restored and a warning says the reviewer is still on.
- **Circuit breaker (§8):** an undo, a human deny of a call the reviewer called a mismatch, a human deny of a call shadow would have released, or `breaker_failures` model failures in a row switch the reviewer off for that agent and model. The trip is a signed `Note`, so `/new` or a relaunch does not clear it, and no command does. A decision log that replaces an earlier one (damaged, missing, `mur channel repair`, or after `mur agent rekey`) starts with a `log_replaced` trip that applies to every model, because the old log may have held one.
- **Shadow skips (spec `2026-12-05-hitl-shadow-skip-design`, proto 8):** every in-scope gate the reviewer does not judge leaves one audit-only `HitlShadowSkip` `Note`, under the same idempotency key as a verdict, so a gate has at most one shadow record. A call the gate excluded is `not_eligible` with the first failing §4 rule as an `IneligibleReason` (`mur_common::hitl::reviewer::classify_eligibility`); the runtime computes it, sends it as `reviewer_ineligible` on `tool/approval_needed`, and records its own copy, never the CLI's. An eligible call the CLI did not judge is `skipped` with a `SkipReason` (`untrusted_origin`, `no_track_root`, `model_timeout`, `model_error`, `off_schema`, `reply_truncated`, …). An eligible call also carries `track_root`, the canonical turn-track root from `TrackRoots`, and `turn_cwd`, the directory its operands resolve in; the CLI keeps each only if it is absolute, an existing non-symlink directory, already canonical and not `/`, states it in the reviewer prompt, and skips with `no_track_root` when it is missing — never falling back to its own cwd. The CLI reports it through `hitl/shadow_skip`; `hitl/shadow_verdict` refuses a not-eligible entry without consuming it, so a skip can never be turned into a verdict. Headless and fleet gates write nothing, and a skip lost to a dropped connection is not retried.
- **Commands:** `mur agent hitl <agent> releases --shadow [--json]` lists each shadow verdict next to the human's answer and ends with a coverage line such as `judged 1 / 4 · skipped: untrusted_origin 1 · not eligible: unparsed_command 2`; `--json` output is unchanged. `releases --shadow --skipped [--json]` lists the skip records themselves (when, stage, reason, the human's answer). `mur agent hitl <agent> shadow-report baseline [--disposable a,b] [--json]` compares the shadow model with a path-only rule (defaults in `DISPOSABLE_PATH_DEFAULTS`) over the same eligible calls and reports their byte sizes at p50/p90/p99 — the evidence for the checkpoint size cap. `mur agent hitl <agent> releases` lists real releases with the undo that applies and any file the turn undo would leave alone. `mur agent hitl <agent> reviewer-status` shows the mode in force and why, what is sent to the model, and any trip. All of these read files only; the agent need not be running.

### `mur agent companion <subcommand>`

Manage the companion subsystem for an agent (Phase 1.1):

- `companion init <name> [--answers <yaml>] [--re-init]` — run the onboarding wizard or re-initialise voice config
- `companion proactive enable|disable <name>` — opt in or out of proactive sends
- `companion quiet <name> --for <duration>|--until <rfc3339>|--off` — pause proactive sends
- `companion voice <name> eject|rebuild|diff` — manage the composed `voice.md` file on disk
- `companion templates eject [--scope agent|user] [<rel>.<locale>]` — eject embedded voice templates for editing
- `companion content add <name> <situation> [--from-stdin|--file]` — add content-pool entries
- `companion inbox <name> [--unread-only]` — list messages in the inbox
- `companion ack <name> <msg-id> --good|--bad|--dismiss` — rate or dismiss a message
- `companion preview <name> --situation <s> [--no-llm]` — preview a generated message
- `companion why-did-you-message <name> [<msg-id>]` — replay the event chain that triggered a message
- `companion rhythm wipe <name> [--yes]` — reset companion state (preserves voice config)

---

## Deep research (MUR-native web search, Phase 1)

**Simplified three-command UX:**

```
mur deep-research setup        # one-time wizard: model, workers, budget, egress consent
mur deep-research              # status panel
mur deep-research "question"   # preflight (start workers, re-pin gateway) + guarded run
```

`provision` / `run` remain as the flag-based advanced path. Egress is only ever granted in `setup`/`provision --grant-egress` (explicit consent); the smart run never touches grants.

**Run progress.** The fleet loop writes a single best-effort `~/.mur/fleet-state/deep-research/.run_progress.json` (`schema_version: 1`, atomic temp+rename, kept as the last-run record). Every write is best-effort — a progress-file error never fails, slows, or changes the run. Two views render it:

- Run output (log style): one line per completed step (`✓ s2 research dr_worker_2 $0.08 42s`, `✗` for failed) plus a per-iteration summary (`iteration 2 done: 3✓ 0✗ 2 pending · spend $0.31/$2.00 · model claude_haiku`). Existing loop lines are unchanged; these are additions.
- Bare `mur deep-research` panel: the in-flight run (question, iteration, per-phase done/total, running steps with elapsed, spend vs budget) — labeled stale if the file's mtime is older than `STALE_AFTER_SECS` (10 min) — or the last run's `last run: <outcome> · $<spend> · <n> iterations`. No file → panel unchanged.

Phase (`Probe | Research | Verify | Synthesize | Other`) is a display-only keyword heuristic over the router's assignment text; it never gates the run. The murmur TUI Panel is a Phase-2 consumer of the same file. Spec: `docs/superpowers/specs/2026-07-14-deep-research-run-progress-design.md`.

---

## GUI Export (`mur agent export --format gui`)

The third format. Produces a click-to-launch desktop app (`MyAgent.app` / `MyAgent.AppImage` / `MyAgent.exe`) bundling a single agent. Built on Tauri 2 + React 18 + Vite + Tailwind 4. The `mur-agent-gui` crate is **workspace-EXCLUDED** in the root `Cargo.toml` so default `cargo build --workspace` doesn't pull WebKitGTK / Cocoa / WebView2 toolchains.

- **`mur-agent-gui/`** — Tauri 2 main + React frontend. Sidecar manager (`mur-gui-core/src/sidecar.rs`), bootstrap (`mur-agent-gui/src-tauri/src/bootstrap.rs`), theme loader (`mur-agent-gui/src-tauri/src/theme.rs`), Tauri commands (`mur-agent-gui/src-tauri/src/commands.rs`) that wrap `mur_core::agent_admin::*`. 5 built-in themes (light / dark / high-contrast / solarized / cyberpunk) with WCAG AA contrast validation enforced at build time.
- **`mur-core/src/agent_admin/`** — Public library façade over the existing CLI verbs. `perm`, `mcp`, `skill`, `prompt`, `lifecycle`, `observability` modules each expose mutators (delegating to `cmd::agent::cmd_*`) plus typed read views (StatusView / Entitlements / Vec<McpServerEntry> / etc.) for callers that need structured data instead of stdout.
- **`mur-core/src/cmd/agent_export_gui.rs`** — 13-phase pipeline: prereq_check → prepare_payload → prepare_theme → rewrite_tauri_conf → build_sidecar → build_frontend → tauri_build → codesign → notarize → staple → assess → package → move_to_out. RAII guard restores `tauri.conf.json` on any exit path.
- **CLI flags:** `--theme {light|dark|high-contrast|solarized|cyberpunk}`, `--icon /path/to.png`, `--clone-identity` (embed identity, recipient rekeys on launch; default = template mode mints fresh keys), `--skip-notarize` (testing only).
- **Spec:** `docs/superpowers/specs/2026-04-29-mur-agent-gui-export-design.md`
- **Plan:** `docs/superpowers/plans/archive/2026-04-29-mur-agent-gui-export-plan-COMPLETE.md` + `-COMPLETE.md`
- **Cookbook:** `docs/cookbook/multi-platform-export.md`, `docs/cookbook/harness-office-12-gui-export.md`
- **E2E runner:** `scripts/e2e/p1-export-gui.sh` (quick or `FULL_E2E=1` mode)
- **CI matrix template:** `scripts/templates/agent-export-multi-platform.yml`

When iterating on the GUI shell:

```bash
cargo install tauri-cli --version '^2.0' --locked     # one-time
cd mur-agent-gui/ui && npm ci
cd mur-agent-gui/src-tauri && cargo tauri dev          # 6-tab settings window opens
```

`mur agent doctor --format gui` lists every prereq.

---

## murmur Panel (Hub GUI data tabs, P1–P5)

The Hub's per-agent detail panel surfaces read-only operational data alongside the chat/CLI view. P2 (2026-07) shipped five tabs: **Information** (git status/branch + cost/token usage), **Activities** (recent tool calls/events), **Preview**, **Notifications** (pending workflow proposals), and **Schedule** (unified view across agent/workflow/fleet schedulers). Data flows from `mur-core` command output parsed into typed frames (`mur-common/src/panel.rs` — `frames_round_trip`/`unknown_frames_are_none` tests cover forward-compat with unrecognized frame kinds); the Hub calls `mur-core` directly rather than shelling out. Refresh is poll-based (~30s) with fail-soft rendering on missing/partial data.

P3 (2026-07) filled the **Preview** tab: `/panel preview <path|url>` renders a Markdown file (via the shared `Markdown` component), an HTML file (sandboxed `srcDoc`, scripts only), or a localhost dev-server URL (sandboxed iframe, host restricted to `localhost`/`127.0.0.1`/`[::1]`). File previews auto-reload via a single-slot `notify` watcher on the file's parent directory (`mur-hub-gui/src-tauri/src/panel/preview.rs`, emitting `panel-preview-changed`); reads are capped at 2 MiB.

- **`mur internals schedule-status`** — unified schedule query across the agent scheduler, workflow scheduler, and fleet loop triggers; emits JSON (no `--json` flag needed, always structured) consumed by the Schedule tab.

P4 (2026-07) added recommendations and a gated live stream. **`mur internals recommend`** reuses `score_and_rank_generic` to surface cwd-relevant skills/workflows as ready-to-run `mur` commands; the Panel's **Information** tab lists them, and clicking one inserts the command text for the user to review/edit before running (no auto-execution). The Preview tab gained a **Live/Target** sub-toggle: `/panel stream on|off` is a murmur-side, per-session, opt-in (default OFF) slash command that forwards the agent's live output as `PanelFrame::Stream { delta }` frames; when Live is selected the Preview tab renders a capped 20,000-character rolling tail of the streamed text. The stream gate can only be flipped from the terminal the user is sitting at — the Hub has no frame to enable it remotely.

P5 (2026-07) made the panel **follow the terminal window**. A permission-free poll loop (`mur-hub-gui/src-tauri/src/panel/follow.rs`, `panel_follow` command) reads the terminal window's bounds via `CGWindowList` every 600 ms and re-invokes `reposition` when they change — no Accessibility/AXObserver permission needed. A pure `follow_tick` decides reposition/idle/pause; it **pauses when the user drags the panel** (never fights the user) and stays idle when the terminal is minimized/on another Space (no teleport). A 📌 pin toggle in the panel header starts/stops following (default on); re-pin restarts after a manual move. Chosen over AXObserver: zero permissions beat sub-second latency for a companion panel.

- **Specs & plans:** `docs/superpowers/specs/2026-07-06-murmur-panel-p2-data-tabs-design.md` and the `docs/superpowers/plans/2026-07-06-murmur-panel-p{2,3,4,5}-*.md` implementation plans.

P6 (input-driven suggestions): murmur debounces the message input (200 ms) and pushes redacted `PanelFrame::InputChanged` snapshots over the panel socket (proto v2). The Hub keeps the latest snapshot per pid in memory only and pings the Panel webview (pid-only — raw text never enters the webview), which re-queries `panel_recommend_input`: adaptive query→picked history (Firefox urlbar decay parameters, `~/.mur/panel/adaptive.yaml`) > name-prefix matches > the standard retrieval ranking, capped at 5. Clicking a suggestion stays insert-only and records the adaptive pair server-side. Spec: `docs/superpowers/specs/2026-07-06-murmur-panel-input-driven-suggestions-design.md`.

---

## Agent Runtime (murmur P0a)

The per-agent supervisor lives in `mur-agent-runtime/`. Each agent has a directory under `~/.mur/agents/<name>/` (`profile.yaml`, `sys_prompt.md`, `skills/`, `running.lock`, `telemetry/<date>.jsonl`) and a symlink in `MUR_AGENT_BIN_DIR` (default `~/.local/bin`) named `mur_agent_<name>`. The symlink is the runtime binary; argv[0] tells it which profile to load.

`sys_prompt.md` is only the authored half of the system prompt. At turn time the runtime appends the sections in `mur-agent-runtime/src/prompt_rules.rs` (`## Output locations` with the agent's scratch dir, `## Secrets available to the bash tool` when the profile lists secrets), then ranked skills/memories and the fixed `## Turn context` rule. Text that changes from turn to turn (`## Working directory`, the artifact rule, triggered skill bodies) is not in the system prompt: it goes in a `<turn_context>` block just before the user message and is never stored, because the prompt cache matches a byte prefix and a change in the system prompt rewrites the whole history behind it. For the same reason the skill and memory lines (`skills::injector::inject_layer2`) depend only on what is on disk, the config and where the turn runs, never on the conversation: not on what fired in it, and not on how full the context is. The tool definitions come before the system prompt in that prefix, so the runner keeps them in name order (`TaskRunner::set_tools`): their order must not depend on the process or on which MCP server was last reloaded. For the same reason a stored history that goes over its token budget is cut to half of it (`HISTORY_CUT_DIVISOR`), not to the budget: the turns until the next cut then start at the same message. That budget (`task_runner/history_budget.rs`) is a quarter of the entry's `context_window`; an entry that names none gets at most 32,000 tokens when the model is known to be hosted with a large window, and 8,000 when it is local or unknown. A guessed budget is the smallest in the fallback chain, and a turn on a smaller model (`/model`) is trimmed to that model's budget at send time without touching what is stored. `mur agent prompt show <name>` renders the authored file plus the static sections from that same module under a `[runtime-injected]` marker, then the `## Working directory` / project-instructions templates with `{path}` left unresolved (the real path is per-turn); `--authored` prints the file byte-exact, which is the form to round-trip through `prompt set -f`.

- **Plan:** `docs/superpowers/plans/archive/2026-04-22-murmur-p0a-agent-runtime-plan.md` (+ `-part2.md`, `-COMPLETE.md`, `-e2e-coverage.md`)
- **Crate README:** `mur-agent-runtime/README.md`
- **E2E runner:** `scripts/e2e/run-all.sh`

`telemetry/<date>.jsonl` holds one JSON object per line. A turn writes one `telemetry/llm_call` line per model call (`gen_ai.usage.*` including the prompt-cache split, `latency_ms`) and a `TelemetryHook` span per prompt and per tool call. Both carry the turn's id in `mur.task.id`, so a turn's tool spans and model calls join on it. A span fired outside a turn (`Startup`, `Shutdown`) carries the process id (`supervisor-<uuid>`) there instead. `mur.routing` lines are written only by the routing client (a fallback chain, difficulty routing or Smart); `mur agent stats` and the Hub panel count the `telemetry/llm_call` lines.

`entitlements.llm.mode` is `allowed` by default; bridges set it to `off` so the supervisor refuses to construct an LLM client. See `docs/cookbook/c1-a2a-bridge.md`.

### P0a.5 additions (identity + TCP Noise + commander integration)

- **`mur-common` schema** — `AgentProfile.identity` (Ed25519 pubkey + owner), `transport.tcp` (Noise XK bind + pattern, default off), `lifecycle.{execution,schedule}` (daemon vs on-demand + cron), `file_transfer` caps, `deployment` (laptop / vm / docker / k8s / lambda).
- **`mur-agent-runtime` TCP transport** — `mur-agent-runtime/src/transport/tcp.rs` + `mur-agent-runtime/src/transport/noise.rs`: Noise_XK_25519_ChaChaPoly_BLAKE2s handshake over length-prefixed 4-byte BE JSON-RPC frames (16 MiB cap). Supervisor spawns the listener only when `transport.tcp.enabled && entitlements.network.inbound.ports` contains the bind port.
- **Agent Card extensions** — now publishes `pubkey`, `endpoints[]` (ordered `tcp+noise` → `unix-socket` → `stdio`, each with `transport`/`url`/`reachability`), and `deployment`.
- **`mur agent create`** — generates `identity.key` (0600) and `identity.pub` (multibase base58btc, `z…` prefix) under the agent directory and writes the pubkey into `profile.yaml`.
- **mur-commander integration (cross-repo; see `~/Projects/mur-commander` branch `feat/murmur-bridge`):**
  - `engine::a2a::protocol` — adds `message/send`, `message/stream`, `tasks/list` constants + v0.3 capability extension tags (`a2a.v0.3`, `a2a.message.send`, …) on the commander's own Agent Card.
  - `engine::a2a::server` — aliases `message/send`→`tasks/send`, `message/stream`→`tasks/send`, plus a new `tasks/list` handler.
  - `engine::remote::murmur_bridge` — notify-based watcher on `~/.mur/agents/*/running.lock`; upserts/marks-offline `RegisteredAgent` entries tagged `"murmur"`. Daemon boots it alongside the existing service manager.
  - `engine::observability` — `redaction` (full / redacted / metadata-only), `spool` (disk-backed JSONL with rollover), `collector` (tails `telemetry/*.jsonl`, filters telemetry/task-progress notifications, redacts, spools). No hub upstream yet — that lands in P1.
- **Plan:** `docs/superpowers/plans/archive/2026-04-23-murmur-p0a5-implementation-plan.md` (+ `-COMPLETE.md`)
- **E2E runner:** `scripts/e2e/p0a5-full.sh` (wraps `p0a5-identity-handshake.sh` + `p0a5-commander-autoregister.sh`).

### P0a.6 additions (`mur agent rekey` — identity rotation)

Per-agent Ed25519 identity keys can now be rotated via:

- **`mur agent rekey <name> [--reason scheduled|suspect-compromise|owner-change] [--yes]`** — normal rotation. Generates a new keypair, signs a `RotationAttestation` with the OLD private key, atomically rotates `identity.{key,pub}` to `.prev`, writes new keypair, appends to `rotations.jsonl`, updates `profile.yaml` (`key_version++`, `previous_pubkey`, `grace_expires_at = now + 30d`), SIGTERMs the running runtime so the symlink supervisor restarts it.
- **`mur agent rekey <name> --emergency`** — used when the old key is unrecoverable. Writes an UNSIGNED attestation; commander will quarantine the agent with `pending_emergency_approval` until an admin runs `murc agent approve-rekey <uuid>` on the commander host (option-a FS-gated).
- **`mur agent rekey-status <name> [--json]`** — show current/previous keys, grace remaining, rotation history count.

Identity schema (`mur-common::agent::IdentityConfig`) gained `algorithm`, `key_version`, `created_at_key`, `previous_pubkey`, `previous_key_version`, `grace_expires_at`, `rotated_at`, `emergency_rekey_at` — all `#[serde(default)]`. Bootstrap rotation entries are written into `rotations.jsonl` at agent create time.

`mur-common::identity` exports `RotationAttestation` (with sorted-key canonical JSON for signing) and `verify_chain` (M5.1) for end-to-end chain validation.

On every supervisor startup, an expired `grace_expires_at` triggers `shred -u identity.key.prev` + clears `previous_*` from `profile.yaml` (M6.1).

**mur-commander integration** (`feat/agent-rekey-commander`):

- `engine::a2a::discovery::AgentRegistry::apply_rotation` — verifies attestation signature against the OLD pubkey before advancing the registry; handles idempotent replay; quarantines on `OldKeyMismatch`; refuses emergency until approved.
- `approve_emergency_rotation` / `reject_emergency_rotation` — out-of-band gating for emergency rotations.
- `sweep_grace_expiries` — hourly daemon job clears expired `previous_pubkey` entries (M6.2).
- **Split-attestation detection** (M5.2) — when two diverging attestations claim the same `key_version` boundary with different `new_pubkey`, the agent is quarantined with a `split_attestation_vN_to_vN+1` marker.
- **`murc agent approve-rekey <uuid>` / `reject-rekey <uuid>`** (M4.2) — FS-gated CLI on the commander host.

**TcpConnector** (M3.2) — `dial_with_fallback(addr, identity, &[primary, prev])` lets peers retry a Noise handshake against either pubkey during the grace window. Agent Card (M3.1) publishes `previous_pubkey` + `grace_expires_at` while grace is active.

- **Spec:** `docs/superpowers/specs/2026-04-24-murmur-agent-rekey-design.md`
- **Plan:** `docs/superpowers/plans/archive/2026-04-24-murmur-agent-rekey-plan.md` (+ `-COMPLETE.md`)
- **PRs:** `mur-run/mur#30` (mur side: M1, M3, M4.1, M5.1, M6.1, M6.3) + `mur-run/mur-commander#12` (commander side: M2, M4.2/4.3, M5.2, M6.2)

---

### Owner-method proof (#2488, #2498)

Owner methods (`mur_common::owner_call::OWNER_METHODS`: `secret/*`, `model/set`, `effort/set`, `memory/reload`, `tasks/*`, `turn/steer`, `turn/background`, `hitl/*`) are served without proof only over stdio. Every socket caller attaches `owner_proof` = `v2.<issued_at>.<nonce>.<mac>`, where `mac` is HMAC-SHA256 under the home's approval token (in `secrets/`, which a sealed agent can neither read nor write) over the domain `mur-owner-call-v2`, the target agent, the method, the stamp, and the params with `owner_proof` removed (compact JSON, keys sorted at every depth). `owner_call::attach` in `a2a_dial` is the only sender, for both the CLI and the Hub; `Dispatcher::gate_owner` is the only check.

What it guarantees: the token never leaves the home; a proof is valid only for that agent, method and exact params; only for `owner_call::proof::WINDOW_SECS` (60 s) after it was made, with `owner_call::proof::FUTURE_SKEW_SECS` (5 s) of future skew; and only once per runtime (`SeenProofs`, an in-memory nonce set pruned past the window). What it does not: the dialer still finds the socket through the target's own, agent-writable `running.lock`, so an agent can intercept an owner call meant for itself and forward it unchanged, once, inside the window — which is the call the owner made anyway. The seen-set is per process, so a restart inside the window forgets it; a stale proof still cannot be re-aimed at other params. v1 proofs (agent + method only) are refused with `-32011` and an "update the Hub and the `mur` CLI" reason; there is no v1 acceptance window. In the other direction, every owner method is gated at `build::OWNER_PROOF_V2_MIN_PROTO` (proto 7) by `method_min_proto`, so a new dialer facing a still-running older runtime is refused before sending, with a `mur agent restart` hint, instead of a misleading mismatch. A clock stepped forward past the horizon and back can prune seen nonces early; like the restart case, only an unchanged call can be repeated. Peer identity from `running.lock` is #2497.

## Companion subsystem (Phase 1.1)

The companion subsystem lives in `mur-agent-runtime/src/companion/`. It injects a relationship-keyed warm voice into the agent's `sys_prompt` and drives an opt-in proactive outbox. All state is stored under `~/.mur/agents/<name>/companion/` (`state.yaml`, `inbox/`, `content/`, `telemetry/`). The voice template chain is: embedded templates → `~/.mur/companion/templates/` (user-level overrides) → `~/.mur/agents/<name>/companion/voice.md` (ejected disk override).

Submodules:

- **`clock.rs`** — `Clock` trait + `SystemClock` + `MockClock` (deterministic test harness)
- **`voice.rs`** — voice.md composition: in-memory rendering from onboarding answers, disk override chain, eject/rebuild/diff operations
- **`i18n.rs`** — locale heuristic + `ensure_locale` (translate fallback via LLM or no-op)
- **`linter.rs`** — voice quality linter: sentence count, banned phrase detection, emoji check, exclamation density, zh/English ratio
- **`picker.rs`** — bandit-state `WeightedIndex` situation/template picker with cooldown tracking and `record(Signal)`
- **`schedule.rs`** — deterministic interval `should_send_now` + active window enforcement (Spec §4.7)
- **`situations.rs`** — hour-of-day situation weight table (Spec §4.6)
- **`earned_permission.rs`** — proactive gate: enabled / paused / learning / quiet states
- **`notifier.rs`** — `Notifier` trait + `StdoutNotifier` (writes inbox markdown files)
- **`inbox.rs`** — front-matter + body markdown writer (`O_CREAT | O_EXCL`, R16 atomicity)
- **`outbox.rs`** — 12-step tick loop: gate → resume → dismiss → schedule → pick → generate → lint → i18n → deliver → finalize
- **`telemetry.rs`** — frozen `OutboxEvent` ledger schema (13 variants)

- **Spec:** `docs/superpowers/specs/2026-04-29-mur-companion-phase-1-1-design.md`
- **Plan:** `docs/superpowers/plans/archive/2026-04-29-companion-phase-1-1-plan.md`

---

## Skills System

Skills are installable agent capabilities packaged as YAML or Markdown manifests. Each skill lives under `~/.mur/skills/<name>/skill.yaml` (or `skill.md`). The CLI surface is `mur skill {validate,fmt,list,show,remove,search,info,audit,trust,doctor,consolidate,reindex-vec,reindex-stats}`.

Key modules:

- **`mur-common/src/skill/`** — Shared types and validation: `SkillManifest` (schema v2.1), `Skill` wrapper, `Content`, `Procedure`, `Trigger`, `Category`, `TrustLevel`, plus `scan_skill()` security scanning.
- **`mur-core/src/cmd/skill_cmd.rs`** — `mur skill` CLI handlers (validate, fmt, list, show, remove, search, info, audit, trust).
- **`mur-core/src/cmd/skill_doctor.rs`** — `mur skill doctor` checks: deprecated fields, missing abstract, untrusted skills, trigger coverage, MCP requirements coverage, MCP capability availability.
- **`mur-core/src/skill_index/`** — Vector embedding (LanceDB) and BM25 index for `mur skill search`.
- **`mur-core/src/cmd/skill_registry.rs`** — Remote registry fetch + search.
- **`mur-core/src/skill_llm/`** — LLM-augmented skill maintenance (M6c). Provides `maintenance_call()` with content-hash caching (30d TTL), per-day budget tracking ($0.50 default), and role-resolution from the model registry. Three LLM-backed checks: api-drift, coverage-gap, and contradiction adjudication.
- **`mur-core/src/skill_traces/`** — Trace clustering helpers shared by api-drift and coverage-gap doctor checks (M6c).

### Skill LLM Maintenance (M6c)

Three LLM-augmented checks, all opt-in via `--llm`/`--llm-adjudicate`:

| Check | CLI flag | Description |
|-------|----------|-------------|
| api-drift | `mur skill doctor --llm` | Compares skill procedure against recent trace tool usage; warns if the procedure has drifted from observed behavior |
| coverage-gap | `mur skill doctor --llm` | Clusters repeated failures and asks the LLM what skill or step would unblock them |
| contradiction adjudication | `mur skill consolidate --llm-adjudicate` | Takes rule-based contradiction pairs and asks the LLM: contradict, coexist, or duplicate? |

**Configuration** (`~/.mur/config.yaml`):
```yaml
skill_llm:
  per_call_token_cap: 1500    # max output tokens per call
  per_day_usd_cap: 0.50       # daily budget cap
  cache_ttl_days: 30           # content-hash cache TTL
  model_ref: null              # explicit model key override (null = role resolution)
```

**Feature models (`roles:` in `models.yaml`)**: `media` is the model behind co-watching, `scene_explain` and `video_analyze`. `llm/local_media.rs` in the runtime resolves it and is the only client that sends frames; it refuses anything that does not run on this machine (`ModelEntry::runs_on_this_machine` plus a loopback address, and `/api/show` for Ollama, which is recognised by asking the server, with the entry's key, because `provider: openai` can point at it too; one that answers with 404, 405 or 501, or with 200 but no Ollama version, counts as another server; one that has an Ollama version but answers `/api/show` with 404 or without `details` is refused; any other error leaves the question open, so nothing is sent; co-watching ends after three failures without an answer in between, or at once if, while the model loads, its server cannot be reached, its key cannot be read or the time runs out; co-watching repeats the check before each frame; `billing: local` on any other server is the user's word, which cannot be verified). `triage` is the model behind fleet pre-dispatch triage and can be any entry whose provider `conversations::backend::factory` supports; its key is read inside the triage time limit. With `privacy_local_only` on the role, triage uses `LocalMediaModel` instead, with the same local-only check before each task; no other role reads that field. Without a role, both use the Hub's built-in model while the Hub runs it.

**Model role**: Use `mur model role set maintenance <model_key>` to dedicate a cheap model (e.g., Haiku) to maintenance. Falls back to `roles.chat` then the first chat-capable model.

**Graceful degradation**: Every check degrades to its pre-M6c stub when no model is available. LLMs are an upgrade, never a hard dependency. Run `mur skill doctor --llm-status` to see the current state.

### Skill↔MCP Integration (v2.1)

Skills can declare MCP tool requirements via the `mcp_requirements` field, introduced in schema v2.1. This allows a skill manifest to specify which MCP tools it needs and what capability each tool provides, enabling the runtime to verify tool availability before execution (M6b).

**Data model** (`mur-common/src/skill/mcp.rs`):

- `SkillCapability` enum — `ReadFile | ListTools | Search | WriteFile | ExecuteSafe | NetworkHttp` (string-form serde, e.g. `"read_file"`).
- `McpRequirement` struct — `tool_pattern` (glob), `capability` (SkillCapability), `fallback` (optional description for graceful degradation).

Example manifest fragment:

```yaml
mcp_requirements:
  - tool_pattern: "filesystem.read_*"
    capability: read_file
  - tool_pattern: "web.search"
    capability: search
    fallback: "Use built-in web search if MCP web tool unavailable"
```

**Validation** — `validate_requirements()` in `mur-common/src/skill/mcp.rs` checks glob syntax and rejects duplicate tool patterns. The main `validate()` function calls this for every manifest parse, returning `ValidationError::McpRequirements(idx, message)` on failure.

**Doctor checks** (`mur-core/src/cmd/skill_doctor.rs`):

| Check | Severity | What it does |
|-------|----------|--------------|
| `mcp-requirements-coverage` | Warn | Flags procedural skills whose steps reference dotted tool names (e.g. `filesystem.read_file`) but lack a matching `mcp_requirements` entry. |
| `mcp-capability-available` | Warn/Unknown | Glob-matches each requirement's `tool_pattern` against the agent's configured MCP tools. Emits `Unknown` when run outside an agent context (no tool list available). Skills with a `fallback` are skipped. |

**`mur skill show`** — When a skill has `mcp_requirements`, the command prints a formatted "MCP Requirements:" block after the YAML, listing each tool pattern with its capability and optional fallback.

### Per-Agent Scratch Dir

Each agent gets its own scratch directory, `<mur_home>/tmp/<agent>` (`agent_paths::agent_scratch_dir`). The supervisor creates it before sealing, grants it in both layers (the file-tool gate `tools::fs_policy` and the B1 kernel sandbox), exports it to child processes as `TMPDIR`/`TMP`/`TEMP`, and names it in the system prompt. A sibling agent's scratch dir is neither readable nor writable (`mur-agent-runtime/tests/scratch_seal.rs`; `sandbox::macos::scratch_denies`, #3095). The exception is a grant strictly inside it: a path the user named, or a git worktree of a granted checkout. Grants are fixed at the seal, so a worktree created later needs an agent restart.

- **Cleanup:** at start, before `sandbox::apply`, top-level entries older than `scratch.retention_days` (default 7) are pruned; entries whose age cannot be read are kept. `mur agent doctor` warns when a running agent's dir exceeds `scratch.warn_size_mb` (default 2048). `mur agent uninstall --purge` removes the dir.
- **`TMPDIR` sets the default, not isolation.** On macOS the kernel baseline still lets every agent write `/private/tmp` and `/private/var/folders`; on Linux `/tmp` is denied. Tightening the macOS exemptions is a follow-up change.
- **Restricted-network unix sockets are scoped to MUR's own trees (#1873).** In ProxyOnly and port-allowlist modes the macOS profile allows unix-socket `connect` only under `<mur_home>/agents`, the agent's scratch dir, and the `/tmp/mur-<uuid>.sock` short-path fallback (`socket_path::resolve_bind_target`). `/private/var/folders` and `/private/tmp` are no longer allowed wholesale, so a user's `ssh-agent` or another local service listening there is unreachable. A tool that binds a socket outside `$TMPDIR` now gets `EPERM`.
- **BSD `mktemp` ignores `TMPDIR`.** On macOS, bare `mktemp` and `mktemp -t prefix` create under `/var/folders/.../T`, outside the scratch dir (allowed by the baseline, so nothing fails). Use an explicit template: `mktemp "$TMPDIR/name.XXXXXX"`. GNU `mktemp` on Linux honors `TMPDIR`.

### Agent Shared Area

`<mur_home>/shared/<agent>/<run>/` is the one place agents hand files to each other. Every agent may **read** all of `shared/`; each may **write** only its own `shared/<agent>/` subtree. Everything else an agent owns (`agents/<name>`, `tmp/<name>`) stays private.

- **Same helper in both layers.** The file-tool gate (`tools::fs_policy`) and the kernel sandbox (`SandboxPolicy::from_entitlements`) both derive the grant from `agent_paths::shared_root` / `agent_shared_dir`, so the two cannot disagree. An agent without a valid identity (home outside `<mur_home>/agents/<name>`, or a name that is not a valid agent name) gets the read grant only. The agent's own directory is created `0700` at startup, as a side effect of building the sandbox policy.
- **`ask` pre-check** (`tools/ask/precheck.rs`). Before an Ask is posted, up to 32 path candidates in the question are evaluated against the **recipient's** fs policy. A path that exists and that the recipient definitely cannot read is rejected, naming `shared/<asker>/<run>/` as where to publish it; a path that does not exist, cannot be resolved, or whose policy cannot be loaded only warns and still sends — unknown is never reported as denied. Nothing is copied; publishing stays an explicit model action. The check looks at the recipient only, although the answer is read under both sides' policies.
- **Retention.** `mur_core::cmd::shared::sweep` is the single implementation behind `mur shared prune` and the daemon's periodic pass (`mur-daemon/src/shared_sweep.rs`, interval `shared.sweep_interval`, re-read each pass). A `<run>` is deleted whole when the newest mtime anywhere in its tree is older than `shared.retention` (default `7d`). It never removes `shared/` or `shared/<agent>/`, never follows a symlink, and keeps a run whose age is unknown (reported as `undetermined`). Not atomic: a file written between the age check and `remove_dir_all` goes with the run.

### Per-Server MCP Egress

By default an agent's outbound network policy (`entitlements.network.outbound`) applies to the whole agent; MCP server subprocesses inherit the agent's sandbox in full — Landlock/seccomp on Linux, a seatbelt sandbox across `fork`+`exec` on macOS (verified empirically; the check is in `mur-agent-runtime/src/sandbox/child.rs`). What does not exist is granularity: no server can be given a *narrower* cage than the agent itself. A single MCP server can additionally be scoped to a **host allowlist**:

```bash
mur agent mcp set-network <agent> <server> --allow-host example.com --allow-host '*.api.example.com'
mur agent mcp set-network <agent> <server> --off       # deny all outbound for this server
mur agent mcp set-network <agent> <server>             # clear → inherit the agent policy
mur agent mcp set-network <agent> <server> --allow-host db.internal:9000 --allow-port 9000
```

**Why `--allow-host` alone is not enough for a non-web port (#1619).** The egress proxy runs *inside* the agent's sealed runtime, so its own outbound dial faces the same OS port gate as everything else: an allowed host on a port outside `80/443/8080/8443` still fails (the proxy answers `502`). `set-network` therefore accepts `host:port` and requires the port to be granted in the same command with `--allow-port`; without it the command is refused and names the flag. Web ports are implied and stripped (`host:443` → `host`), since the proxy matches portless hosts. `--allow-port` writes the same agent-wide grant as `mur agent perm allow-port` — the macOS SBPL / Linux Landlock port rule does **not** bind a host, so the port opens to *any* host for the whole agent, not just this server. Only add it when nothing else in the agent should reach that port directly; revoke with `mur agent perm deny-port`.

This sets `McpServerEntry.network` (`mode: restricted|off`, `allow_hosts`). When any server is `restricted`, the supervisor starts a loopback **egress proxy** (`mur-agent-runtime/src/sandbox/egress_proxy.rs`); that server's child is spawned with `HTTP_PROXY`/`HTTPS_PROXY` pointing at it (with a per-server token), and the proxy CONNECT-tunnels only to allowlisted hosts (logging every allow/deny for audit). Restart the agent to apply.

The loopback egress proxy starts **before** the B1 kernel sandbox seals, and its listener port is carved into the sandbox profile as a loopback-only rule (`remote tcp "localhost:PORT"` on macOS SBPL; a port-scoped `NetPort ConnectTcp` rule on Linux Landlock, which cannot scope by host) — otherwise sandboxed MCP children could not dial the proxy their `HTTPS_PROXY` points at and every scoped grant would be silently dead.

- **Isolation:** the proxy env is set ONLY on the policied child's process — never the runtime's. The agent's own LLM clients are built with `.no_proxy()` (`llm::llm_client_builder`), so LLM traffic (and a debug cc-proxy, configured via `base_url`) is never captured by the egress proxy. `NO_PROXY` covers loopback on the child.
- **Threat model — ADVISORY.** This constrains a *cooperating* tool that honors `HTTP_PROXY`. A tool that ignores it can still reach the network directly, because the OS sandbox filters by port, not host. Airtight containment requires Linux network-namespace isolation + a macOS pre-fork launcher (the `mur-agent-runtime/src/sandbox/child.rs` macOS limitation) — out of scope. Use this for scoping/accident-prevention/audit of trusted tools, not to contain a malicious server.
- **Opened ports are not host-bound (verified, #2456).** An allowed port lets a sealed child, Chromium included, dial *any* host on it directly, skipping the proxy. macOS: SBPL `remote tcp` accepts only `*` or `localhost` as host, and Chromium inherits the parent seatbelt (`mur-agent-runtime/src/sandbox/child.rs`) — a port-8080 grant reached an external host, port 8081 was blocked. Linux: Landlock net rules are `NetPort` (port only, ABI ≥ 4) — same result on kernel 6.8. So `mur browser answer --open-port` stays a typed CLI flag; the murmur and Hub request cards only print that command and never offer it as a button.
- **Opt-in:** a server with no `network` policy is spawned exactly as before; with no policied server, no proxy starts.

### Remote MCP (Streamable HTTP + OAuth 2.1)

MUR agents support remote (hosted) MCP servers over the **MCP Streamable HTTP** transport in addition to local stdio subprocesses.

**Registering a remote server:**

```bash
# Plain URL (no auth)
mur agent mcp add-remote <agent> <name> <url>

# Static bearer token resolved from an env var
mur agent mcp add-remote <agent> <name> <url> --bearer-env MY_API_KEY

# Static bearer token pulled from the OS keychain
mur agent mcp add-remote <agent> <name> <url> --bearer-keychain "my-service/my-account"

# Install from the MCP Registry (adds a remote-only entry; hints to run `mcp login` if OAuth is required)
mur agent mcp registry-add <agent> <server>
```

**OAuth 2.1 authorization (`mur agent mcp login <agent> <name>`):**

Runs the full RFC-compliant browser flow for servers that require OAuth:

1. **Auth-server discovery** — follows RFC 9728 (protected-resource metadata) to locate the authorization server, then RFC 8414 (OAuth 2.0 authorization-server metadata) to read its endpoints.
2. **Dynamic client registration** — registers an ephemeral client via RFC 7591 (DCR).
3. **Authorization-code + PKCE** — generates a `code_verifier`/`code_challenge` (S256), opens the browser at the authorization URL, and captures the redirect on a loopback `127.0.0.1` callback listener. Includes a CSRF `state` check.
4. **Token storage** — access and refresh tokens are stored in the OS keychain; the agent profile holds only `SecretRef` references (never raw tokens).

**Transport internals (`HttpMcpClient`):**

- POSTs JSON-RPC to the single endpoint URL; parses responses as JSON or SSE (Server-Sent Events).
- Tracks `Mcp-Session-Id` across requests; sends `MCP-Protocol-Version: 2025-06-18`.
- Attaches the bearer or OAuth access token on every request.
- On a `401`, refreshes the OAuth access token once (persisting the new token to the keychain) then retries the original request — callers see a transparent retry.

**Key types:** `McpClient` enum dispatches between `StdioMcpClient` and `HttpMcpClient`; `McpAuth::{Bearer, Oauth}` carries auth config; `OauthAuth` holds the `SecretRef` pair (access + refresh); `McpError::{Transport, Rpc, Protocol, Unauthorized}` propagates errors.

### Cross-Agent Observability (M7a)

Read-only aggregation of peer agent skill stats and per-agent fitness scoring. New CLI surface:

| Command | Description |
|---------|-------------|
| `mur agent peers [--json]` | List peer agents on this host |
| `mur skill stats <name> --all-agents [--json]` | Aggregate skill stats across all peer agents |
| `mur skill consolidate --cross-agent [--dry-run] [--apply]` | Cross-agent Jaccard duplicate scan; writes `_consolidation/cross-agent-<date>.jsonl` |

Agent fitness uses a 7-day half-life decay on `last_used_at` (floor 0.1), configurable via `cross_agent.fitness.half_life_days` and `cross_agent.fitness.floor` in `config.yaml`. `mur agent card <name>` now includes a `Fitness` section.

M7a is **read-only** on peer state — it never mutates another agent's skills. Mutation (gene model + propagation) landed in M7b/M7c. See `docs/superpowers/plans/2026-05-26-mur-skill-ecosystem-m7a.md` for the full plan.

### Cross-Agent Propagation + Credit + Intent (M7c)

Pull-side skill propagation, per-agent credit ledger, and host-level intent canonicalisation. New CLI surface:

| Command | Description |
|---------|-------------|
| `mur agent propagate <name> [--dry-run] [--json]` | Pull high-fitness skills from peers (fitness-gated) |
| `mur agent schedule propagate-init <name>` | Register `skill-propagate` idle trigger |
| `mur skill credit <name> [--agent] [--json]` | Show contribution lineage across peers |
| `mur skill intent canonicalise [--dry-run] [--json]` | Rebuild host-level canonical intent mapping |
| `mur skill intent show [--json]` | Print current canonical intent mapping |

Propagation uses three configurable gates (`min_samples`, `min_fitness`, `min_source_weight`) with a `max_per_sweep` cap. Credit entries (`author`, `mutator`, `recombiner`, `propagator`) are stored in per-agent append-only `credit/ledger.jsonl` files. The intent canonicaliser clusters `ProcedureStep::intent` strings by normalised form and writes the most-frequent spelling per cluster to `~/.mur/intent_canonical.yaml`.

M7c preserves the M7a read-only invariant — propagation never mutates peer agent state. See `docs/superpowers/specs/2026-05-26-mur-skill-ecosystem-m7c-design.md`.

Execution-time enforcement of these requirements (resolving globs, checking tool availability, applying fallbacks) is deferred to M6b.

## Portable program dependencies

Shared artifacts — agents, fleets, skills, and MCP server entries — can declare external program dependencies via a `requires_programs` list. Each entry specifies the program `name`, a `detect` method (one of `file`, `command`, or `version`), a `reason` (why it's needed), and optional `hint` (user guidance for manual installation).

**Declaration sites:** four locations can declare dependencies:
- Agent `profile.yaml` — agent-level requirements
- Fleet `fleet.yaml` — fleet-level requirements
- Skill manifests — workflow-scoped dependencies
- MCP server entry — a server's `command` is auto-detected; declare additional dependencies via `requires_programs`

**Detection and reporting:** `mur agent doctor <name>` and `mur fleet doctor <name>` probe the system and report what's present and missing, cross-platform: file-path detection (e.g., `/usr/bin/lightpanda`), PATH command lookup, and version-string extraction (via `<name> --version`). Missing deps are tagged `[curated]` (available in the MUR registry) or `[manual]` (hint-only).

**Installation:** `mur agent install-deps <name>` and `mur fleet install-deps <name> [--program X] [--yes]` install all missing **curated** dependencies: download from pinned MUR-owned URL → verify SHA-256 → atomic write → chmod +x (consent-gated with a per-item `[y/N]` prompt, or auto-approve every item with `--yes`). Manual-only deps print their hint but never auto-install. Installation gracefully handles network errors and partial state.

**Curated registry:** MUR maintains a registry of trusted programs with pinned checksums and platform-specific URLs. Initial seeding includes:
- `lightpanda` (v1.0.10; v0.3.4 on ARM Linux) — native HTML/JavaScript renderer for tier-2 research fetches
- `obscura` (v0.1.9) — embedded-V8 JavaScript engine alternative

**Trusted-publisher recipes (Phase 2):** A signed bundle (fleet `.fleet` or agent `.muragent`) from a **trusted** publisher (elevated in `~/.mur/trust/publishers.yaml`) may carry author-declared `recipe` blocks on `ProgramDep` entries — per-platform `{ url, sha256, install_to, executable }` or `archive` declarations. Integrity flows from the bundle's **existing Ed25519 signature** (no separate recipe signature). At import (fleet import or `mur agent install <.muragent>`), after signature verification, MUR classifies the publisher via `PublisherKeyring`: **Trusted** → offers per-item consent prompts to install each missing, non-curated recipe (showing publisher fingerprint, URL, and SHA-256), reusing the Phase 1 installer; **Unknown** → skips, prints a `mur agent skill signer-trust <fp>` hint; **Revoked** → refused. Trust is anchored at import only (the moment the signature is present). `install-deps` remains curated-only. Curated keys always supersede author recipes of the same name. Installation is non-blocking — declined or failed installs never fail the import.

**Unknown-source programs** are detect-and-guide only (the trust gradient's safe default).

**Graceful degradation:** Missing dependencies are **non-blocking**. Imports succeed, agents start, and fleets run — but artifacts degrade. Example: a deep-research fleet without a render engine (`lightpanda` or `obscura`) falls back to tier-1 HTTP fetch, losing JavaScript rendering but preserving correctness.

**Phase 1 limitation:** Skills aggregation is deferred (skill→agent binding is dynamic). Dependencies currently aggregate from agent `profile.yaml` + MCP server entries + fleet members' profiles. A future phase will unify skill-level deps into the same reporting and installation flow.

## Repo-ops agent roles: model and spawn-allowlist guidance

Field notes from supervised fleet operation (issue #596):

**Minimum model capability.** Scripted repo operations (verbatim `git`/`gh`
command sequences, PR creation with provided title/body) require a
sonnet-class model or better. Small quantized local models (observed:
Qwen3.5-4B-MLX-4bit) return empty turns on these jobs — no tool calls, no
text — even when every command is supplied verbatim. Assign repo-manager
roles a cloud or ≥14B local model, or route their jobs through a supervisor.

**SSH remotes go through the ssh-agent proxy.** `git push` over an SSH
remote execs `ssh`, which is not in the typical repo-manager spawn allowlist
(`gh`, `git`, `glab`, `tea`, `bb`, `acli`, `curl`). For git, HTTPS is still
the simpler choice:
`gh auth setup-git` makes `git` use gh's HTTPS credential helper and avoids
`ssh` entirely. When the agent does need SSH, grant it one key for one host:

```bash
mur agent ssh allow <agent> --key SHA256:<key-fp> --host github.com
mur agent ssh list <agent> [--json]
mur agent ssh revoke <agent> --key SHA256:<key-fp> --host-key SHA256:<host-fp>
```

- `allow` is the only writer of `entitlements.ssh`. `profile.yaml`, the
  entitlement pin and `<agent home>/ssh/known_hosts` change together or not
  at all, so a hand edit trips the pin and the supervisor refuses to start.
- `--key` takes a fingerprint from `ssh-add -l`, or a key comment that is
  looked up in your ssh-agent and confirmed (the comment is not stored).
- `--host H` scans the host key once, shows it for confirmation, and writes a
  pinned `known_hosts` entry for the agent's ssh. It needs a terminal.
  `--host-key <fp>` alone records the grant but writes no `known_hosts`
  entry, so ssh fails host key checking for that host; add `--host` to write
  one (the scanned key must match `<fp>`).
- `--yes` is for scripts and requires `--key` and `--host-key` as
  fingerprints. It never scans and never adds the spawn grant, and
  `--host` together with `--yes` is rejected. From murmur, `allow --yes`
  runs piped instead of through the terminal handover (`PIPED_OPT_OUTS`).
- `revoke` with both `--key` and `--host-key` removes one pair; either one
  alone removes every pair it names, after a confirmation (`--yes` skips it).
- `--label` / `--host-label` are display only. The proxy matches fingerprints
  and nothing else.
- When the `ssh` spawn grant is missing, `allow` offers to add it (the
  equivalent of `mur agent perm allow-spawn <agent> ssh`). Declining, or a run
  without a terminal, prints that command instead.
- Restart a running agent for the change to take effect.

At start the supervisor connects to the upstream ssh-agent before the seal,
then serves `<agent home>/ssh-agent.sock` to the agent. An agent's dedicated
key (`<mur_home>/secrets/ssh/<agent>/`) is never added to your ssh-agent:
before the seal the runtime starts a runtime-private ssh-agent holding only
that key, keeps one connection to it, and removes its socket, so nothing else
can reach it. The proxy lists both agents' keys and routes each sign request
by key to the agent that holds it. The private agent exits with the runtime.
Start also removes a dedicated key an older MUR left in your ssh-agent.
Each sign request is checked against the key, the host key the client
verified with
`session-bind`, and that bind's session ID, and then goes through HITL.
Every error refuses the signature; there is no passthrough. The ssh client
only sees `SSH_AGENT_FAILURE`, so the reason goes to the agent's channel and
under `ssh_proxy refusals` in `mur agent status`. Bash children and stdio MCP
children both receive the proxy socket as `SSH_AUTH_SOCK` (plus
`GIT_SSH_COMMAND` and the bash `ssh` function); neither ever sees the runtime's inherited agent. The
boundary is the proxy's per-request key→host policy and HITL, not the
environment variable.

`mur agent status` also shows whether the proxy is a boundary for this agent:
`ssh_proxy: boundary`, `ssh_proxy: audit-only (<reason>)`, or
`ssh_proxy: off (<reason>)`. Audit-only means MUR has not established that
the upstream ssh-agent socket is unreachable from the agent: either it is
reachable, or the check could not tell (for example `upstream_unresolved`
or `probe_inconclusive`). The key and host filter and HITL still apply to
requests sent through `SSH_AUTH_SOCK` as given, but direct access to the
upstream may bypass them. There is no setting to silence it.

**Dedicated keys.** SSH setup can generate an ed25519 key for one agent
(`mur_ssh_request::keystore`). It lives at
`<mur_home>/secrets/ssh/<agent>/id_ed25519` (0600, never overwritten); a
sealed agent cannot read `secrets/`, which is why the key is offered only to
agents sandboxed on every run (`setup::plan::sealed_every_run`). Generation
writes to a partial name and renames, and the next plan sweeps an interrupted
one; nothing reaches the profile until Approve. At start, before the seal,
the supervisor loads it into the runtime-private ssh-agent described above
(`supervisor::ssh_proxy_boot::start_private_before_seal`,
`supervisor::private_agent`), and only when the profile grants the key's
fingerprint: a key file never starts on its own authority. Failure warns and
never blocks start; the key's sign requests are then refused
`upstream_unavailable`. It signs through the same proxy, policy and HITL as
any other key. Unix only: off unix no key is offered. A requested public-key
install runs after the profile write,
outside the sandbox, with the line on stdin (`setup::install`); if it fails
the restart is held (`Restart::HeldForInstall`) until the client retries or
finishes. `ssh_setup.generate_key: false` stops new keys and installs; an
existing key is still loaded and still removed with its agent by
`mur agent remove --purge` (plain `remove` keeps it, like the agent's data).

Known limitations (v1):

- Your own keys stay in your existing ssh-agent. Key filtering for them is
  only as strong as that socket's unreachability from the sandbox. The
  dedicated key is not affected: its private agent has no socket after start.
- Unrestricted-network agents: audit-only (`unrestricted_network`).
- Linux: audit-only (`platform_no_unix_socket_control`).
- Windows: the proxy does not start, and is never a boundary.
- Detection covers only the upstream socket the proxy uses. Pointing
  `SSH_AUTH_SOCK` elsewhere after start is not re-checked.
- Destination-constrained keys (`ssh-add -h`) cannot sign through the proxy.
  They still appear in `ssh-add -l`, so the failure shows at sign time.
- SSHSIG (`ssh-keygen -Y sign`, git commit signing with an agent-held key) is
  refused with `sign_data_not_userauth`.
- Agent forwarding (`ssh -A`) is refused with `forwarding_not_supported`.
- ProxyJump works, but every hop's host key must be allowed for that key.
- Only `ssh` run from bash (the bash tool or an MCP server's bash) and git
  (via `GIT_SSH_COMMAND`) get the pinned `known_hosts`. An `ssh` run from zsh,
  an absolute-path `ssh`, or a tool with its own SSH client fails host key
  checking unless it disables it; the proxy's bind check still decides.
- The prompt's `## SSH` section explains the pinned `known_hosts` only to an
  agent that can exec `ssh`. Denying `ssh_request` removes the route to new
  hosts from it; the granted hosts stay while `ssh` is usable. With no usable
  `ssh` or no granted host, the section is then left out.
- A rotated server host key breaks connections until you run
  `mur agent ssh allow --host` again.

**Brokered push (`mur-git-broker`).** `mur-git-broker` is a Unix-only crate
(empty library on Windows) holding the broker logic;
`mur-daemon/src/git_push_broker/` (`intake.rs`, `approvals.rs`) is the part
wired into `murmurd`. With `git_push.enabled` on, intake verifies each request in
`<agent_home>/inbox/git-push/` against that agent's on-disk pubkey (agent id
from the inbox path, never the payload) and consumes it and its pack. A request
whose (agent, repo, remote) is enrolled in `~/.mur/git-push/enrollments.yaml`
goes to `Broker::submit_request`, stamped with the epoch and repo identity the
*current* records carry (re-read per request, never cached). Anything else is
refused with `agent_not_allowlisted | not_enrolled | enrollment_unavailable`.
A retry (same task, id and content) of a request the broker already holds is answered
first, with that row's current state: it starts nothing, and an ended id stays
ended, so pushing again needs a new `request_id`.
A request whose handling panics is removed, not retried, and the broker is
reopened. If the panic came while deciding a verified request, the status is
`internal_error`; a panic before that leaves no status. Removing the file and
writing the status are best effort: a failure is logged, and a request file that
could not be removed is served again on the next pass.
The approval pass asks the router-signed `HitlRequest` once per row and folds
the human's answer with `HumanApprovalVerifier`; the epoch is re-checked at
execution, so an allow granted before a revoke or re-enroll ends
`policy_changed` and pushes nothing. Each row is asked about and acted on by
itself: one that panics before its approval is accepted stays pending and is tried again
on the next pass, without holding up the others. Opening the broker, at start or
after a panic, ends what was left half-done: a row whose push had begun becomes
`outcome_unknown`, an accepted one whose push had not becomes `approval_expired`.
It then corrects status files that still say `pending_approval` for an ended row
and removes directories in `work/` that no live row uses. Status goes to
`~/.mur/git-push/status/<agent>/`. Remotes are `file://` only until the
credential adapter lands (#1831).

---

# Moved from CLAUDE.md (2026-09-21)

Kept verbatim so the operational file could stay cheap to load. Nothing here is
optional reading for a task that touches the subsystem it describes.

## Memory Pipeline (Four-Stage)

The learning subsystem that powers agent memory:

```
capture/ → store/ → retrieve/ → inject/
                ↕
            evolve/
```

- **`capture/`** — Noise filter, significance scoring, feedback extraction. Ambient session capture lives in `session/ambient.rs` (hooks record every event); the harvest gate (`harvest/`) turns idle sessions into workflow proposals.
- **`store/`** — `YamlStore` (transitional Pattern store), `LanceDbStore` (vector index, always rebuildable), `WorkflowYamlStore`. Vector store abstracted via `store::vector::VectorStore` (`LanceDbStore` now; `QdrantStore` P1.3).
- **`retrieve/`** — `score_and_rank_generic()` over the `Retrievable` trait (skills + workflows); applies recency / effectiveness / importance / decay / length normalization
- **`inject/`** — `hook.rs` formats skills + workflows for injection; `sync.rs` writes tool-specific configs (Claude Code hooks, Gemini CLI, etc.)
- **`evolve/`** — Skill lifecycle (Draft→Emerging→Stable→Canonical), feedback, co-occurrence

**Pattern removal (workflow-engine v2 P1a/P1b, 2026-06-11):** the legacy Pattern pipeline (emergence/fingerprint mining, pattern decay sweeps, pattern injection) is removed. `mur migrate --patterns` exports `~/.mur/patterns/` to markdown then deletes it. Skills (`category: Workflow` et al.) are the knowledge objects. **Tier C3 (#2264)** deleted the `Pattern` type itself: `/api/v1/ingest` + `/api/v1/feedback`, `mur dashboard`, `mur team share|sync`, `mur skill exchange` (MKEF), and `mur skill drafts` went with it; the Signal wire stays frozen at v1 — `SignalTarget::Pattern` / `NewDraftPattern` still parse (the draft payload is now opaque JSON) and the inbox acknowledges and skips them.

Sources pipeline: `mur-core/src/sources/` adapters (Obsidian / Notion / Joplin) feed the same retrieve pipeline.

### Key Data Model

Skills are the primary knowledge object (`mur-common/src/skill/`): `SkillManifest` (name, description, category, content with abstract/context/procedure, triggers, tags) + `SkillStats` (lifecycle state, usage counts). `Workflow` wraps `KnowledgeBase` via `#[serde(flatten)]` and adds `steps`, `variables`, `trigger`, `schedule`.

Tier half-lives: session=14d, project=90d, core=365d. Scoring floor 0.42 (config `retrieval.min_score`). Max items/query 5. Max tokens ~2000.

### Data Storage (Runtime)

All data at `~/.mur/`:

- `skills/<name>/skill.yaml` — skills (source of truth). A running agent re-reads the tree when its fingerprint changes, so an edit, install, or removal lands on that agent's next turn with no restart and nothing to notify it — see `skills_fingerprint` in `mur-agent-runtime/src/skills/mod.rs` for why this is derived from disk rather than bumped by writers.
- `workflows/*.yaml` — multi-step workflow definitions
- `inbox/workflow-proposals/*.yaml` — harvest proposals pending review (`mur out`)
- `session/recordings/<id>.jsonl` — append-only event log (ambient capture)
- `exported-patterns/*.md` — legacy patterns exported by `mur migrate --patterns`
- `queue/events.jsonl` — CLI hook capture log. Redacted on write (shared
  `mur_common::redact`, the same chokepoint B0 rule 9 uses) and rotated
  newsyslog-style: `.0` uncompressed, `.1.gz` onward, oldest dropped. Tuned by
  `capture: {rotate_at_mb: 64, keep_generations: 5}` in `config.yaml`. Records
  written before 2026-08-19 carry no `recorded_at`, so `mur hook stats` reports
  their window as unknown rather than guessing.
- `config.yaml` — user config
- `limits/global.yaml` — the global execution-limits scope (a bare `deadline`/`stuck`/`cost_usd` mapping), written only by `mur limits --global` / the Hub. It moved out of `config.yaml` in #1794: sealed agents get `limits/` as a read-only DIRECTORY grant, because Landlock pins a FILE grant to the seal-time inode and an atomic-replace edit of `config.yaml` was unreadable on Linux. A legacy `config.yaml limits:` block is still read while `limits/global.yaml` is absent; the first `--global` write copies it over and never edits `config.yaml` (the old block is then ignored; `mur agent doctor` says so).

LanceDB vector index is always rebuildable via `mur internals reindex`.

## `mur agent` — full surface notes

`mur agent <subcommand>` — manage murmur agents (create / list / status / send / card / dial / cli / export / doctor / prompt / mcp / skill / perm / secret / hitl / companion / rekey / schedule).

- `cli <name>...` opens an interactive streaming TUI chat with a running agent (`--resume` to continue the last conversation). In-session slash commands:
  - `/channels [N]` (list/switch channels), `/sessions`
  - `/login [anthropic|chatgpt]` — OAuth health; repair escalates re-read → owner-CLI refresh → browser login with a terminal handover. Unrelated to `mur auth login`, which signs in to mur.run.
  - `/effort [level] [--save] | --clear` — list the levels the model in force for THIS window accepts (its own `/model`, else the profile's) and set one for this window via the `effort/set` A2A method — no restart, because effort is a per-call parameter. Window-scoped the same way as `/model` below; `--save` also writes the profile through `mur agent effort` and pushes the level to the running agent as its default. The offered levels come from `mur_common::llm::effort_shape`, keyed on the raw model id resolved through the registry — never on `provider:`, which is the wire protocol. The handler and the completion menu share one derivation (`model_cmd::window_model_id`).
  - `/model [N|name] [--save] | --clear` — list registry models, or switch THIS window to one. Every murmur window of an agent dials the same runtime, so each window names itself with a random `session_id` (`mur_common::session_choice`) on `model/set`, `effort/set` and every `message/send`; the runtime keeps the choice per session (`SessionOverrides`, in memory, LRU-bounded) and binds it to that session's turns with a task-local (`TurnOverride`), so other windows keep their model. Nothing is written to the profile unless `--save`: that writes `model_ref` (the sealed runtime cannot write its own profile, so `model/set` always answers `persisted: false`) and then dials `model/set` again without a session id, making it the running agent's default for windows with no choice of their own. A call without `session_id` (`mur agent dial`, older clients) keeps the agent-wide meaning. Two guards keep the window honest: each turn states what the window believes the runtime holds (`session_expect`) and is refused and replayed after a resend when that is not held (restart, eviction, an older resend landing last); and murmur reads the reply's `scope`, so a runtime that predates sessions — upgraded on disk, not restarted — is reported as having switched every window instead of "this window". Single-model agents build a client for the session, chain/routing agents rebuild the routed chain with the new primary; echo/misconfigured agents have no `model/set`. Note the global `models.fallback_chain` / `models.smart` settings make every agent a chain agent. `--clear` (either command) drops this window's own choice so its turns use the agent's default again; it takes no name and no `--save`. It is reset locally when no runtime is running or the running start was never sent the choice; otherwise it dials `model/set {model_ref: null}` / `effort/set {level: "default"}` with the session id. Effort deliberately sends `"default"` (`mur_common::session_choice::CLEAR_LEVEL`), never null: a runtime that predates sessions reads a null level as an agent-wide clear but rejects the word. A runtime that rejects the clear request keeps the window's choice and asks for `mur agent restart`.
  - `/secret <KEY> [--delete]` — hand the running agent a credential through a hidden prompt, never typed into the chat. Dual-write: the keychain plus `profile.secrets` for restarts, and the `secret/set` A2A method for the live process, because the runtime resolves secrets BEFORE the sandbox seals and a keychain write alone would not reach it until a restart. The model only ever sees `$KEY` — the value is injected into the bash tool's child environment and masked out of every tool result. See `docs/superpowers/specs/2026-09-07-murmur-secret-handoff-design.md`.
  - Multiple names open one multiplexer pane per agent (tmux primary; zellij/WezTerm/kitty auto-detected).
- `dial <name> <method> [json]` calls any A2A method on a running agent and prints the raw result — the escape hatch for the methods `send`/`card` do not cover (`memory/reload`, `tasks/list`, `turn/steer`, `turn/background`, …). Passthrough by design: the unix socket is the trust boundary, so the agent's own handler decides what it answers, and there is no allowlist here to go stale.
- The `murmur` symlink is the quick form: `murmur a1 a2 a3` ≡ `mur agent cli a1 a2 a3`; bare `murmur` opens the concierge. With no agent at all it prints the commands that create one.
- `mcp` also includes `add-remote`, `login`, and `registry-add` for remote (Streamable HTTP) servers with static bearer or OAuth 2.1 auth — see the Remote MCP section above.

## `mur fleet` — full surface notes

`mur fleet {create|list|show|status|run|stop|start|export|import|partition-plan|merge}` — squads of agents working a shared goal over one signed channel (id `fleet-<name>`), defined in `~/.mur/fleets/<name>/fleet.yaml`.

**Definition vs. run state.** `~/.mur/fleets/<name>/` holds only what configures the fleet — `fleet.yaml`, the `.stopped` kill-switch, the daemon's `.last_run` stamp. Everything a run writes (the job queue, `events.jsonl`, `.run_progress.json`, `tracks.json`, the parallel-track LMDB, the cherry-pick result, judge/concurrent stats) lives in `~/.mur/fleet-state/<name>/`. The split is what lets an agent-triggered run (`fleet_run`) write its state while the definitions stay read-only to it: a run must not be able to rewrite its own members, limits or HITL pre-approvals, or clear its own kill-switch. The sandbox carves in `fleet-state/<name>/` only for fleets in `fleet_run.fleets`, so an agent cannot queue work for a fleet it was not allowed to run. `mur deep-research "<q>"` and `mur fleet run <name> --loop --goal "<text>"` hand the goal to the run (`goal_override`) instead of saving it into `fleet.yaml`; the agent `fleet_run` tool passes its `goal` the same way (its `job` field is the one-shot path). Existing installs are moved by `state_migrate` at daemon start and on every `mur fleet` / `mur deep-research` — best-effort, idempotent, merge-not-overwrite; parallel worktrees under `~/.mur/fleets/<name>/tracks/` stay put because `tracks.json` records them by absolute path.

**Fleet run directories (#2316).** A fleet run's `run.json`, `sidecar.json`, `checkpoint.json`, `pause_refused`, `resume.log`, `fleet_run.log` and the daemon's `dispatch.json` live in `~/.mur/fleet-state/<name>/runs/<run_id>/`, inside the same per-fleet carve-in. `~/.mur/runs/` keeps only runs of no fleet (`parallel_jobs`, workflows): it stays writable to every sandboxed agent because the MCP server records `parallel_jobs` runs from inside the sandbox, so nothing a fleet resume trusts may live there. Resume, pause, `mur fleet status` and checkpoints read the fleet's own tree only — never a fallback to `runs/`. Lookups by run id alone (`mur job status`, `mur_job_status`) search the fleet trees first, then `runs/`; they report, they never decide. Fleet runs recorded before this were moved once by `run_migrate`, gated on a `fleet-state/.runs-migrated` marker created with `create_new` before anything moves — a sandbox cannot write the `fleet-state/` root, so it can neither migrate nor re-arm the move, and a run planted in `runs/` later is never adopted into a fleet's tree.

`run` fans the goal to members via the DAG executor; `status` reports the fleet's most recent run through the same record and renderer as `mur job status` (one derivation, many surfaces — see `docs/superpowers/specs/2026-08-17-job-fleet-run-status-design.md`); `run --loop` is bounded by `deadline` / `stuck` / `cost_usd`, resolved across flags → fleet.yaml `limits:` → `limits/global.yaml` (legacy: config.yaml `limits:`) → built-in (1h; `mur limits <fleet>` shows what is in force and from where — iteration caps and token budgets are gone, see the 2026-09-12 execution-limits spec), and converges on `done_when: marker:<TEXT>` (own-line sentinel, not substring), `done_when: queue-empty` (stop once an iteration finds nothing queued; a run's own `--goal` is done once, after the queued jobs), or router DONE/CONTINUE. A one-shot `run` (no `--loop`, and the `fleet_run` tool's `job` mode) is bounded by the same `deadline` and `cost_usd`: the cap is checked against **actual** billable spend — the router's planning turn plus each member turn. A turn is many LLM calls that routing or fallback can answer with different models, so the runtime reports it split by answering model (`Task.usage.by_model`, each share carrying the `models.yaml` key the runtime routed to — not the provider's model name, which an alias need not match), and every share is priced at its own model's input and output rates and billed by its own model's billing mode. A share the guard cannot pin to one registry entry, or a metered model with no rate, is counted as metered at the guard's conservative flat rate with a warning that the figure is an upper estimate — never given another model's classification — and reaching the cap trips the run's stop signal — no further step starts, in-flight member turns are cancelled, and the run ends `stopped` with the job error `stopped: cost_usd reached` (#2083). A member turn whose `channel/delegate` dial fails is still billed: the run asks the member (`tasks/get`) for the turn's usage, and a turn still running is sent `tasks/cancel` and polled until it ends, for at most `LATE_USAGE_WAIT` (120 s) or the run's remaining deadline, whichever is nearer (`executor/dag/late_usage.rs`). A spend that still cannot be learned is posted to the run's channel as a `spend unknown` note and that step counts as zero toward the cap (#2090). Only metered work counts — a share answered by a local or subscription model adds nothing — but the guard is armed whenever a positive cap is set, even on a fleet whose primaries are all free, because a fallback chain or routing can still hand a turn to a metered model. `run --loop` holds the same cap on actual spend *during* each iteration, on every fleet — one whose primaries are all free included, for the same fallback reason: the loop meter is armed with the run's `cost_usd` (plus any spend it did not count itself, such as a resumed run's) before every iteration and polled beside the kill-switch, so a cap reached mid-iteration halts it the same way. The iteration-1 projection (`EST_TOKENS_PER_MEMBER_ITERATION` per metered member) only warns, because it is a guess and once stopped whole fleets before they spent anything (#2082). Between iterations the observed per-iteration average still stops a run that could not afford another. Granularity is one member turn: usage is known when a turn ends, so a single turn can carry the total past the cap — and with parallel steps every turn in flight when the cap trips can land, so the overshoot is bounded by the turns running concurrently, not by one.
**Static procedure.** A fleet may declare `procedure:` in `fleet.yaml` — a list of `{id, member, task, depends_on, on_failure}` steps (max `FLEET_PROCEDURE_MAX_STEPS` = 32). When present, `run` and `run --loop` execute it as-is and never call the router; when absent, the router plans as before (broadcast fallback unchanged). Each step's intent is the full goal plus `[Step <id>]: <task>`, and a step sees upstream output labelled only by step id — keep ids neutral when anonymity between members matters. Validation is two-stage: `Fleet::validate_procedure()` at load (`store.rs`, beside `hitl.validate()`) rejects an unknown member, empty/duplicate id, missing dependency, too many steps, or `procedure` + `parallel` together; `plan::static_procedure()` rejects cycles via `validate_steps`. `on_failure` (`abort` default · `skip` · `retry`) is passed through unchanged to the DAG executor's `ProcedureStep.on_failure`; under `skip` the step stays `Failed` in the run record and dependents receive `[FAILED: exit N; skipped by on_failure: skip]` plus its output in place of a result (`skipped_failure_note`), so a downstream report cannot mistake a partial night for a full one. An invalid procedure is an **error, never a silent broadcast** — a hand-written graph that quietly became "everyone does everything" would be worse than a failed run.

- **Safety triad — do not weaken:** unattended auto-run is OFF unless `MUR_FLEET_AUTORUN=1`; auto-run requires the fleet's `limits:` to resolve (every fleet is bounded by its deadline — built-in 1h — or a `cost_usd` on a billable model; spec §5) and its `done_when` to be one the loop can check itself (`marker:<TEXT>` or `queue-empty`, #3312; `done_policy::autorun_refusal` is the one rule behind the daemon, `mur fleet status` and the schedule views, and `set-loop` refuses to write a schedule that breaks it); `mur fleet stop <name>` is the kill-switch (`.stopped` sentinel, honored by loop + daemon + manual run; cleared by `start`). Inside a run it is polled at every step boundary and, while a delegated member turn is in flight, every second — a trip sends `tasks/cancel` for the member's task, starts no further step, and ends the run `stopped`, even when that iteration would have converged (#2036). Every path passes `yes:false` — never blanket-approve risk-tiered steps. Commander governance (kill + budget ceiling) is fail-closed on Err.
- `mur limits <name>` / `mur fleet limits` / `mur agent limits` — show or edit the three knobs per scope. Attended (murmur) turns have no hard stop; unattended ones stop on deadline or no progress, and the settlement names the remedy.
- Long work returns a handle: `fleet_run` / `parallel_jobs` answer `{run_id, status: dispatched}` within a second and the caller polls `mur_job_status`; the MCP per-call timeout stays 120 s on purpose. The runtime beats `turn/heartbeat` every 30 s during a turn and the dial gives a beating peer (proto ≥ 2) 90 s idle, a legacy one 600 s.
- `needs:` in fleet.yaml names the tools the work requires; a member missing one fails at dispatch (`cannot start: <agent> has no <tool> — mur agent perm tool-allow <agent> <tool>`), and any authorization refusal (`not authorized:`) withdraws that tool for the rest of the turn instead of being retried.
- **Unattended approvals defer, they do not time out.** With no TTY the gate parks its `HitlRequest` and returns at once; the step is `blocked` (not failed), independent branches still run, the channel stays `input-required`, and the loop stops with `LoopStop::AwaitingApproval`. Approvals match on `action_hash` — never `hitl_id`, which is minted per call — so an approval given hours later releases the gate on the next run (7-day TTL), a denial is not re-asked, and changing the action invalidates the approval. `docs/superpowers/specs/2026-08-19-unattended-hitl-defer-design.md` has the P1–P3 plan and the list of rejected alternatives; read it before adding any auto-approval path.
- **A turn that waits for its conversation says so.** One channel conversation runs one turn at a time; a later turn queues for its lock. The runtime then sends `turn/queued` `{task_id, queued: true}` to the connection watching that turn, and `queued: false` when it gets the lock. A turn that never waits sends neither. murmur shows `queued — waiting for an earlier turn here` in the status row instead of `generating…`. The notice is best-effort (dropped when the client's frame queue is full), an older client ignores it, and an A2A v1 stream does not carry it.
- **A backgrounded turn's approvals park, they do not time out (#2712).** `turn/background` `{task_id, background?: bool}` (owner method; `background` defaults to `true`) marks a running turn as backgrounded; `background:false` brings it back. While a turn is backgrounded, an undecided approval goes through the same `hitl::parked::Parking` path as `--wait-approval`: it is listed by `hitl/pending` and answered with `tool/hitl_respond` as usual, instead of expiring after `timeout_ms`. A call already waiting when the turn is backgrounded is upgraded in place, and the runtime sends the notification `tool/approval_extended` `{batch_id, task_id, hitl_ids, timeout_ms}` so a client that was counting down to the original `timeout_ms` counts to the new one. The park is capped at `BACKGROUND_PARK_MAX` (7 days, so it stays a valid timer deadline); running out is never recorded as a human decision. Bringing a turn back does not shorten a wait that is already parked. A client that predates the notification keeps showing the old countdown while the call is still waiting; a client that answers only `calls[0]` of a batch leaves the other calls parked (still listed in `hitl/pending`, still fail-closed) rather than denied after the ordinary window. `turn/background` has no effect on an unattended turn, which defers through its own path (above). The 🔔 marker, `/bg`, `Ctrl+B` and the `running/blocked/done` states are the murmur half and are not part of this runtime change.
- **Scope of that contract (#2150).** The defer applies to the *router's own* risk-tiered steps (`risk:` / `needs_approval`). A tool call *inside a delegated member turn* (`channel/delegate`) is gated by the member runtime, where no human is attached: the call is refused to the model as a withdrawn tool (`tools/guarded.rs::withheld_from_delegate`) and the turn continues, so the step keeps the member's reply and downstream steps still run. Nothing unapproved runs either way. The operator-facing remedy (`mur agent cli <agent> --ask`, `tool-allow`) goes to the runtime log, not to the model — a read-only reviewer must never be handed the words to widen its own permissions. A one-shot `mur agent send` is unchanged: it still fails with `hitl_approval_required` so its caller can approve and resend.
- Experimental, default OFF: `MUR_PARALLEL_EXEC=1` (per-track git worktrees), `MUR_PARALLEL_CONCURRENT=1` (`merge-concurrent` N-way line merge — converges bytes, NOT correctness).
- Design, phase history, and the Spike-1 overlap decision: `docs/superpowers/specs/2026-06-19-mur-fleet-design.md`, `docs/superpowers/specs/2026-06-29-parallel-tracks-p3-concurrent-merge-design.md`, `docs/superpowers/validation/spike1-overlap-rate.md`.

## `mur model` — full surface notes

`mur model {connect|import|add|list|show|remove|migrate|prices|role|doctor}` — `~/.mur/models.yaml` provider/model registry.

- `connect [vendor]` is the key-driven bulk path (CLI counterpart of the Hub Model Library): key → Keychain, then models come from the models.dev catalog for known cloud vendors and from a live `/v1/models` probe for custom or local endpoints — the split #950 established, because a vendor's registry base URL is often a chat-only proxy that 401s on `/v1/models`. Non-native vendors are written as `provider: openai` (the wire protocol) with the vendor slug retained for catalog pricing; bare `connect` probes local runtimes.
- `import <file>` merges another machine's registry (never deletes, `--force` to overwrite) and reports which secret refs do not resolve locally.
- `add` accepts `--input-cost`/`--output-cost` (USD per 1k tokens) and auto-fills pricing + context window from the models.dev catalog unless `--no-fetch`; `prices {refresh|show}` manages the cached catalog (`~/.mur/cache/model-prices.json`).
- `doctor` is an offline read-only audit (dangling `model_ref`s, ids the catalog never carried, legacy `model:` blocks disagreeing with their ref, and `secret: file:` refs that are plaintext on disk — warn-only, exit code unchanged, because `file:` is the only backend on a headless Linux box and a gate for something the user cannot fix gets switched off) that never rewrites a model id — read its module doc before extending it, it records why it is NOT a deprecation check.
- The Hub GUI **Model Library** (mur-hub-gui) connects cloud providers (key → Keychain) and auto-detects local runtimes, discovers models via `/v1/models`, and adds them as registry aliases.
- See `docs/superpowers/specs/2026-04-29-model-registry-and-secret-refs-design.md` and `2026-06-17-mur-model-library-design.md`.

## `mur monitor` — full surface notes

`mur monitor {add|list|show|cancel|retry}` — durable monitors for asynchronous work (MUR runs, GitHub Actions runs, Codex/Claude Code subprocesses via a process record). SQLite at `~/.mur/monitor/monitors.db`; the daemon polls due monitors every 15 s with fenced leases and catches up missed checks after a restart.

- `unknown` (query failed, not found, credential rejected, process gone with no exit record) is never reported as `failed`; stalled/soft/hard deadlines default to 20m/3h/8h and count from the work's real start.
- AgentResolver ships but is OFF by default (`monitor_resolver.enabled`; `model` picks which, else the backend `mur chat` resolves). Consulted only where the structured rules could not settle a terminal failure — every listed remedy failed, or the outcome had no list — once per observation cycle, bounded by a `resolver_consulted` event written BEFORE the call so a crash cannot buy a second one. It may propose only `notify` / `collect_logs` / `rerun`; an unlisted `action_type` voids the whole reply rather than being downgraded, and it never states a tier — a proposed `rerun` parks the same pinned approval a spec-declared one would. Proposals are stored on the action row (`monitor_actions.proposed_action`) because Phase 2 resolves spec-list rows by index and would otherwise retire them as drifted. Off costs nothing: the enabled-at-claim-time marker (`resolver_pending`) is what the settle guard reads, so with the resolver off nothing is stamped and nothing is held. `apply_known_remedy` and `start_downstream` remain out of scope.
- `rerun` (github_actions sources only) does execute: it forwards to `rerun-failed-jobs`, not the whole run, and needs a spec `source.write_credential_ref` — a second `SecretRef`, separate from the read-only `credential_ref`, because approving one action isn't consenting to a standing capability — so `mur monitor add` refuses a spec that asks for `rerun` without one, at creation rather than after approval, and warns (never refuses — an unresolvable ref and a locked keychain look identical) when a grant that is present does not resolve. Validation runs at `add`, so a monitor already in the database is never retroactively refused or upgraded. The run it starts is not itself monitored; register a second monitor if you want that watched too.
- Terminal actions run under the repo's risk gate: `read`-tier verbs (`notify`, `collect_logs`) run unattended; anything above parks a pinned approval and the monitor sits in `awaiting-approval` until `mur channel approve monitor-<id> <hitl-id>` (`mur monitor show` prints the exact command) — the tier comes from a fixed table keyed on the action type, never from the action's own params or a model, and an unrecognised verb classifies `privileged` (most restrictive) with no executor. Approvals defer, they do not time out — a parked action does not count against the remediation cap.
- Remediation stops at `policy.max_remediation_attempts` (default 3; only actions above `read` tier count) and the monitor goes `exhausted` — but only on the arms that did NOT remediate: a remedy that succeeded falls through to `Completed`, because `Exhausted` is terminal and telling a user MUR gave up right after a rerun worked is the dishonest settlement this feature exists to remove.
- `on_unknown` action lists do not run in this build — an unknown outcome reschedules via the existing backoff but never reaches the action drain; `reschedule_monitor` is therefore named and classified but has no executor, because the only list it could reach is a terminal one, where returning a settled monitor to `sleeping` un-freezes its fence and re-runs the whole action list on every poll.
- A `mur fleet run` registers its own monitor; registration never fails the run, and when it can't complete immediately the run says so, naming the run id (queued for retry, or unmonitored with the reason) rather than claiming it is watched. A queued registration retries with backoff and gives up after `OUTBOX_MAX_ATTEMPTS`; a give-up has no monitor row to attach an event to, so it is visible ONLY in the daemon log, not in `mur monitor list`/`show`.
- Notable events (stalled, soft deadline, terminal, monitor unhealthy, exhausted) are delivered once each to the daemon log, and to an OS notification when `notifications.desktop: true` in `config.yaml`; routine polling stays silent, and `mur monitor show` reports each notification's delivery state.

## `mur official` / `mur deep-research` — full surface notes

- `mur official {list|install <id>}` — browse and install official MUR agents/fleets from the app.mur.run catalog. Install requires `mur auth login`; pro-tier items require an active subscription. Downloads carry an account-bound `OfficialLicense` (stored in `~/.mur/licenses/`); the fleet/agent import paths refuse official-marked bundles without a matching license (anti-sharing gate; expiry gates downloads only, never installed content). See `docs/superpowers/specs/2026-07-20-official-catalog-design.md`.
- `mur deep-research {setup|""} [question]` — simplified web research UX: `setup` (one-time wizard for model, workers, budget, egress), `""` (status panel), or ask a question (preflight start + guarded run). `provision`/`run` remain as the advanced flag-based path. Egress consent is explicit: `setup`/`provision --grant-egress` only.

## Unified Channel v3a–v4a

- **v3a–v3d** implemented on branch `feat/unified-channel-v3b` (v3d on `feat/unified-channel-v3d`):
  - v3a: DAG executor emits attributed `StateChange`/`ToolCall`/`ToolResult` events as `ChannelActor::System`.
  - v3b: Deterministic `idem_key`, `run_id` per workflow run.
  - v3c: Risk-tiered, SHA-256-pinned HITL gate (`mur-common/src/hitl/`; `mur-core/src/hitl/`). Steps with `risk: write` or higher pause before execution, write a `HitlRequest` channel event, and wait for `mur channel approve <channel_id> <hitl_id>` (or `--deny`). The executor re-verifies the hash at the execute boundary (fail-closed on drift). `append_event` is dedup-aware (idempotency key under exclusive lock). Crashed runs resume via a `ToolResult` cursor check.
  - Tool-rule `allow` vs the built-in tier (#1600, #1786): in the runtime gate (`effective_tool_policy`), `allow` becomes `ask` when a matching rule declares `risk:` above `write`, OR when the tool's built-in tier (`mur_common::hitl::builtin_tier`) is above the session-grant ceiling — e.g. acting browser tools under `mcp__browser__*: allow`. The only escape hatch is `bypass_builtin_tier_floor: true` on an exact-name deciding rule (a glob carrying it is ignored); each call it releases logs a warning, and `mur agent perm list-tools` / `mur agent doctor` flag lifted allows, waivers, and ignored glob waivers. Approval prompts carry `max(declared risk:, built-in tier)`.
  - Bash tier ceiling (#1814, **enforced**): a riskless exact-name `bash: allow` asks for any command the `mur_common::hitl::tool_tier` classifier puts above the agent's bash ceiling (default `write`, so `git push`, `curl`, `rm -rf`, a plain `sudo ls` ask; `ls`, `cargo build` do not). On `bash`, `bypass_builtin_tier_floor` takes a tier name (`write`, `network-egress`, `spend`, `destructive`) meaning "waive up to this tier"; `privileged` clamps to `destructive`, so a command the classifier tiers privileged (`sudo ls`, `ls && sudo ls`, `env sudo ls`) always asks. **Known gap (#1841):** wrapped or quoted forms — `bash -c "sudo ls"`, `/usr/bin/sudo ls`, `$(sudo ls)` — tier as `write` today and run unasked under the default ceiling. **`true` on a `bash` rule is ignored** (it would waive every command) — a breaking change from #1833, warned at startup and flagged by `doctor` / `perm list-tools`. On browser tools `true` still waives the whole fixed tier. The prompt carries the command's tier (`approval_risk`), and each call the ceiling stops writes a `mur.hitl.bash_ceiling_exceeded` telemetry record (`enforced: true`) — a call a remembered decision answers is not a stop and is not recorded; `mur agent doctor` summarises the last 7 days per tier, since with nobody at the screen a stopped call does not run and nothing on screen says so.
  - Machine surfaces are advisory, for denies too (#2655): gate A (`scan_prior`) and the wait loop count a `HitlResponse` only if its `surface` passes `mur_common::hitl::surface::is_human_surface`. A machine-surface answer (any surface not in `HUMAN_SURFACES`, e.g. `auto`, `policy`, `reviewer`, `shadow`, or an unknown/empty one) — allow **or deny** — never settles the gate and never overrides an earlier human allow, whatever its timestamp. Within the gate's own `scan_prior` it still marks its own request answered, so a re-run parks a fresh request and the wait loop times out closed; the display readers below use their own rule. Only a person decides. Pinned by `mur-core/src/hitl/gate/surface_tests.rs`.
  - Display readers follow the gate (#2666): the index fold, `pending_hitl_gates` (the Hub's approval list), follow and the fleet rail decide "answered" with `mur_common::hitl::surface::closes_request(actor, surface)`, which branches on the writer's actor. An `Agent` never closes a request, whatever surface it claims; a `Human` closes only on a human surface; `System` closes only on `auto` / `policy` (the gate's own record of an automatic grant) — the wait loop's authority check rejects a human surface from anyone but a `Human`. A live follow prints "still waiting" for an ignored response only when the log holds the request it names; the runtime's chat-gate channel records a person's decision under the agent's actor with no `HitlRequest`, and follow shows that as `recorded`. It is a display-side inference from the writer's claimed actor, not an authorization check — the gate verifies signatures itself. Index DBs folded under the old rule owe one rebuild (`hitl_closing_actor_fix_applied` marker). Pinned by `mur-core/src/cmd/agent/cli/closes_request_agreement_tests.rs` and `mur-channel/src/index/hitl_fold_tests.rs`.
  - `CHANNEL_SCHEMA_VERSION = 2` (v2: `HitlResponse` events carry approval authority).
  - Use `mur workflow run --channel-new <skill>` or `--channel <id>` to attach execution; `mur channel approve <channel_id> <hitl_id> [--deny] [--reason <msg>] [--change]` to act on HITL gates. Every surface records its answer through `mur-core/src/hitl/answer.rs`: the same answer again writes nothing, an opposite one is refused unless the CLI passes `--change`.
  - `mur channel verify <channel_id>`: read-only check of one channel's log against its signed head (`channel-heads/`). A thin report over `ChannelStore::load_events_with_damage` (unparseable lines, hash-chain breaks, head `BadSignature`/`WrongChannel`/`Truncated`/`Rewritten`, the dirty marker), plus a per-actor signature pass (`channel_verify::verify_event`) because the reader is handed only one key. Two kinds of `System` line are read under a key that is not the router's. A commander directive is read under a pinned commander key. Murmur's `!cmd` card, a `System` note signed by the agent running the session, is accepted on a conversation channel when an agent participant of that channel signed it; any participant can attach a session, so the check does not pick one, and the report lists these lines in a `note:` line per signer, naming the agent, without counting them as damage. Takes no lock, writes nothing. A channel with no head is reported as unanchored, not damaged; lines written past the head are not damage (a sandboxed agent cannot anchor). Exit `0` intact, `2` damaged, `1` the check could not run. Code: `mur-core/src/cmd/channel_integrity.rs`.
  - v3d: Channel events are Ed25519-signed by the channel's writer (`mur_channel::sign`; `ChannelEvent.sig`/`key_version`), verified on fold. The canonical sign-input EXCLUDES `seq`/`ts`. `MUR_CHANNEL_REQUIRE_SIG` enforces verification (default off = migration-safe: legacy unsigned events tolerated). HITL approvals are the exception and ignore it: the gate, `mur channel approve` and the phone accept only a `HitlRequest`/`HitlResponse` the router signed as `Human`/`System` (`mur-core/src/hitl/authority.rs`), because a verified signature proves who wrote an event, not that the writer may approve. A home with no router identity cannot approve. A2 peer-writes-own (specialist runtimes signing their own events) is the v3d-2 follow-on. See `mem:project_unified_channel_pr433`.
  - v3d-2: Adds the `channel/delegate` A2A method — a delegated specialist runs its turn and **signs+writes its own** reply (`Agent{self}`) into the shared channel; the concierge dials `channel/delegate` instead of `message/send` and no longer mediates/signs the specialist's reply. Verify-on-fold is now **per-actor** (each event verified against its actor's `<mur_home>/agents/<id>` key) via `mur-core::channel_verify`.
- **v4a** (mobile sync foundation) on branch `feat/unified-channel-v4a`:
  - Every mobile turn (LAN + relay) is persisted into the agent's channel via `mur-core::mobile::persist_mobile_exchange`; the old `mobile-events.jsonl` mirror is retained for Hub live-tail.
  - `ClientFrame::ChannelQuery { op, channel_id, since_seq }` / `ServerFrame::ChannelData { op, payload }` in `mur-common::mobile`: `op` = "list" returns channel summaries; `op` = "events" returns all events for a channel (from `since_seq` if given).
  - Both daemon paths (`mobile_server.rs`, `relay_client.rs`) handle `ChannelQuery` by calling `mur-core::mobile::channel_query`.
  - Sign-in is one piece of code for both paths (`mur-daemon/src/phone.rs`). A session starts only with the pairing proof or a signed challenge, never with a public key alone; it belongs to one phone connection, and it ends as soon as the phone is unpaired (the pairing is read again for every frame, in and out). The relay names the phone connection in `conn`, and links no phone to a Mac that did not announce the `mobile_conn` capability.
  - A phone's signed call is read into `mur_core::mobile::PhoneRequest`: a message, or an answer to an approval. The daemon writes the call to the agent itself and forwards no method or parameter the phone chose, because `a2a_dial` signs owner methods as the owner's.
  - `mur-mobile-sdk`: `ChannelListItem`, `ChannelEventItem` UniFFI records; `MobileEvent::ChannelList/ChannelEvents/ChannelUpdate`; `MobileClient::list_channels()` and `fetch_channel_events(id, since_seq)`.
  - Live-push: daemon spawns a `watch_channels` watcher; broadcasts `channel.updated` events to all connected phones via `tokio::sync::broadcast`; SDK translates to `MobileEvent::ChannelUpdate`.
