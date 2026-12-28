# Reference

> Architecture, the full command tree, building from source, and the roadmap.
>
> Part of the [MUR guide](../../README.md) · back to the [README](../../../../README.md)

## 🦀 Architecture

<p align="center">
  <img src="../../docs/diagrams/mur-architecture.svg" alt="MUR system architecture" width="100%" />
</p>

| Crate | Role |
|---|---|
| [`mur-core`](../../mur-core) | The `mur` CLI — memory pipeline, sync, sources, dashboard server, agent management |
| [`mur-common`](../../mur-common) | Shared types — `KnowledgeBase`, `Skill`, `Workflow`, A2A envelopes, `.muragent` format |
| [`mur-agent-runtime`](../../mur-agent-runtime) | Per-agent A2A v0.3 supervisor — sandbox, voice, export, telemetry |
| [`mur-daemon`](../../mur-daemon) | Always-on background daemon — queues, schedules, dashboard API |
| [`mur-mcp-server`](../../mur-mcp-server) | stdio MCP server exposing MUR to AI clients mid-conversation |
| [`mur-compress`](../../mur-compress) | Offline, reversible token compression |
| [`mur-gui-core`](../../mur-gui-core) | Shared GUI library — sidecar supervisor, companion bridge, A2A client |
| [`mur-agent-launcher`](../../mur-agent-launcher) | <100 KB per-agent stub (Dock identity, file association) |
| [`mur-mobile-sdk`](../../mur-mobile-sdk) | Rust mobile core (UniFFI → Swift/Kotlin) — transport, signed envelopes, audio framing |
| [`mur-hub-gui`](../../mur-hub-gui) | **MUR Hub** desktop app (Tauri 2 + React) |
| [`mur-mobile-app`](../../mur-mobile-app) | iOS voice companion (Swift) |

**MUR Commander** — the cross-network orchestration, governance, and
evaluation plane — ships as a separate crate.

On disk, everything lives under `~/.mur/`: agents, skills, notes, and workflows
as **human-readable, git-friendly YAML** (the source of truth), plus a
LanceDB vector index that is always rebuildable (`mur internals reindex`). No
opaque database lock-in.

---

## 🧰 CLI at a glance

```bash
mur daemon serve     # web dashboard at http://localhost:3847
```

<details>
<summary><b>Full command tree</b> (39 top-level commands)</summary>

```
mur
├── init / doctor / update / stats / verify
├── agent        create · start · stop · restart (--no-hitl · --net · --full-perms) · remove · cli · send ('@agent#N' continues conversation N) · card · dial · who · limits ·
│                export · install · install-service · addon · companion · voice · pair ·
│                schedule (add · list · prune · proposals · accept) · perm (incl. list-paths · no-delete-path · remove-path · set-mode proxy_only · allow-pty · deny-pty · allow-vlc · deny-vlc · reseal · intent-check) · ssh (allow · revoke · list) · secret · hitl (list · forget · pending · approve · deny) ·
│                fallback · smart · routing · effort · trash · rollback · turn (list · undo) … (40+)
├── capability   install · list · show · remove   (MCP + skills + programs bundled → an agent)
├── fleet        create · list · show · status · run [--run-id] · review · review-setup · review-resume · prune-reviews · set-loop · limits · send · jobs [--since] · stop · start · pause · resume [--detach]   (squads of agents over a shared channel)
├── limits       <fleet|agent> [--json] · --global · --deadline · --stuck · --cost-usd · --unset   (every execution bound in force, with its source; global scope: ~/.mur/limits/global.yaml)
├── pty          run · start · send · capture · wait · list · stop   (terminals for an agent with `perm allow-pty`; `start` keeps one open between commands and prints the full name the others take)
├── job          list · status · stop   (inspect and stop job / fleet / workflow runs)
├── track        prune   (reclaim stale `.worktrees/turn-*` tracks)
├── shared       prune [--older-than] [--dry-run] [--agent] [--json]   (sweep old runs out of the Agent Shared Area, ~/.mur/shared/)
├── git-push     enroll · revoke · repo · list · doctor   (brokered git pushes for agents; unix only)
├── pty          run [--rows] [--cols] [--input FILE|-] [--timeout] -- <program>   (one program on a fresh pseudo-terminal, from inside an agent; unix only)
├── monitor      add · list · show · cancel · retry   (durable monitors for work that outlives the turn: CI runs, MUR runs, subprocesses)
├── official     list · install   (official agents/fleets from the app.mur.run catalog)
├── deep-research  setup · secret · status · ask   (web research with wizard UX)
├── skill        install · search · show · doctor · generate · suggest · evolve · recombine ·
│                publish · audit · trust · eval …
├── notes        create · search · list · show
├── workflow     run · suggest · list · schedule · show · search · new · publish · install
├── session      start · stop · record · status · list · review · show · export · push
├── open         add · done · --check   (what is still outstanding, by whether MUR saw it)
├── sync         (16+ AI tools) · status · fleet pull/push/both
├── hook         unified hook entry for AI tools (prompt / tool / stop / session-start)
├── chat         conversations archive + ask
├── model        connect · import · add · list · show · remove · doctor · prices · role · route ·
│                default · fallback · smart · migrate   (connect = one key, many models)
├── source       external knowledge — Obsidian · Notion · Joplin
├── project      index · search   (semantic code search)
├── code-nav     setup · doctor   (ast-grep + opt-in serena LSP navigation for an agent, sandboxed under ~/.mur/tools)
├── daemon       start · stop · restart · status · serve · sleep
├── browser      record · replay · auth · requests · answer · broker · list · show · export · status · doctor · setup · prune   (browser work through Playwright MCP;
│                `list` tables recorded runs with a summary, domain, steps and run count — `--json` for all fields)
├── channel      approve · verify · repair · backfill-purpose   (HITL approval; verify checks a log against its signed head, repair restarts a damaged one)
├── commander    pin · status · directive   (governance: pin the operator key, issue and inspect directives)
├── identity     init · show · rekey   (the human owner's signing identity)
├── auth         login · logout
├── team         list · use   (shared skills from private registries)
├── push / fetch signal outbox / inbox ↔ server
├── deploy       Docker Compose deployment
└── internals    low-level store access · reindex
```

</details>

---

## 🔨 Build from source

```bash
git clone https://github.com/mur-run/mur.git && cd mur
sh scripts/hooks/install.sh      # once per clone: link the tracked pre-commit hook

cargo build --workspace          # debug build (GUI apps are workspace-excluded)
cargo nextest run --workspace    # tests (CI uses nextest)
cargo clippy --workspace -- -D warnings

./build.sh                       # release build with the embedded web dashboard
./install.sh                     # build + install to ~/.local/bin (no sudo; MUR_INSTALL_DIR overrides)
```

The two Tauri apps (`mur-hub-gui`, legacy `mur-agent-gui`) build from their own
manifests so the workspace build never pulls WebKitGTK / Cocoa / WebView2. The
iOS app builds with `mur-mobile-app/build-ios.sh`.

---

## 🧭 Roadmap

- **Cost-Router orchestrator** — route the easy ~80% of sub-tasks to local
  models and spawn a frontier coding agent (`claude` / `codex` / `agy`) only for
  the hard parts, as governed, sandboxed subprocesses. Spec merged; router in
  progress.
- **Fleet Sync (Pro)** — replicate your *evolved* fleet (profiles, skills,
  workflows, and their maturity/lifecycle state) across devices. Everything
  local stays free.
- **Hub on Windows / Linux**, and an **Android companion** from the same Rust
  mobile core.

Want to teach an agent something new? See
[Authoring Skills](../../docs/authoring-skills.md).

Architecture lives in
[`docs/architecture/runtime-overview.md`](../../docs/architecture/runtime-overview.md).
