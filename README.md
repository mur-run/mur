<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/hero-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="assets/readme/hero-light.svg">
  <img src="assets/readme/hero-light.svg" width="100%" alt="MUR. 18:47, dusk. Your AI agents live on your Mac, and they don't clock out at dusk. Local-first, native Rust, works with the network unplugged. Install: curl -fsSL https://mur.run/install.sh | sh">
</picture>

**A local-first home for AI agents, in native Rust.**<br>
Agents that run as real processes on your machine, learn and forget like a teammate,<br>
ask before they act, and travel to a friend as one signed file.

[![CI](https://github.com/mur-run/mur/actions/workflows/ci.yml/badge.svg)](https://github.com/mur-run/mur/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/mur-run/mur)](https://github.com/mur-run/mur/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
![Platform](https://img.shields.io/badge/CLI-macOS_·_Linux_·_Windows-555)

[Install](#install) · [A day with MUR](#a-day-on-your-mac) · [Compare](#how-mur-compares) · [Guide](docs/guide/README.md) · [Docs](https://app.mur.run/docs/core) · [mur.run](https://mur.run)

</div>

## Install

Pick the door that suits you. Both lead to the same agents.

<table>
<tr>
<th width="50%">MUR Hub, the desktop app<br><sub>macOS · Apple Silicon</sub></th>
<th width="50%">The <code>mur</code> command line<br><sub>macOS · Linux · Windows</sub></th>
</tr>
<tr valign="top">
<td>

1. Download **[MUR-Hub-aarch64-apple-darwin.dmg](https://github.com/mur-run/mur/releases/latest/download/MUR-Hub-aarch64-apple-darwin.dmg)**.
2. Drag it into Applications and open it.
3. Say hi. The built-in agent **MUR** answers right away: offline, no API key, no signup.

Got a `.muragent` from a friend? Double-click it.

</td>
<td>

```bash
curl -fsSL https://mur.run/install.sh | sh
```

```powershell
irm https://mur.run/install.ps1 | iex   # Windows
```

Also `brew install mur-run/tap/mur`, or [build from source](docs/guide/install-and-chat.md#from-source). Later, `mur update --restart-agents` upgrades in place.

</td>
</tr>
</table>

Your first agent, in three commands:

```bash
mur agent create coach --model llama3.2:3b   # default provider: Ollama, so it stays on your machine
mur agent install-service coach              # hand it to launchd / systemd; it keeps running
murmur coach                                 # chat in the terminal (short for `mur agent cli coach`)
```

<p align="center">
  <img src="assets/demo.gif" width="92%" alt="Real recording: murmur streaming a chat with a local agent in the terminal">
  <br><sub>A real recording, not a mock-up: <code>murmur</code> chatting with a local agent.</sub>
</p>

More install paths, the terminal chat, skins and models: **[Install and chat](docs/guide/install-and-chat.md)**.

## A day on your Mac

Most AI tools start every session from zero, in someone else's datacenter. MUR
turns that around, and the easiest way to show how is to follow one ordinary day.

<p align="center">
  <img src="assets/readme/day-strip.svg" width="100%" alt="The day at a glance: 18:47 dusk, 19:30 lid closed, 23:00 offline, 02:00 night shift, 03:14 forgetting, 07:00 approvals, 09:30 your tools, 12:30 lunch, 15:00 sandbox, 17:00 away, 18:47 dusk again.">
</p>

<p align="center"><sub>
<a href="#1930--you-close-the-lid-they-dont-clock-out">19:30 lid closed</a> ·
<a href="#2300--nothing-left-the-house">23:00 offline</a> ·
<a href="#0200--the-night-shift">02:00 night shift</a> ·
<a href="#0314--forgetting-on-purpose">03:14 forgetting</a> ·
<a href="#0700--waiting-for-you-not-acting-for-you">07:00 approvals</a> ·
<a href="#0930--teach-the-tools-you-already-use">09:30 your tools</a> ·
<a href="#1230--lunch-hand-a-friend-an-agent">12:30 lunch</a> ·
<a href="#1500--walls-it-cant-climb">15:00 sandbox</a> ·
<a href="#1700--wherever-you-are">17:00 away</a> ·
<a href="#1847--the-flock-comes-home">18:47 dusk again</a>
</sub></p>

### 19:30 · You close the lid. They don't clock out.

Every agent is a long-lived process on your machine, with its own model, system
prompt, MCP servers, skills, schedule and permissions. One small Rust runtime
supervises them all and speaks [A2A v0.3](https://github.com/a2aproject/A2A), so
agents can talk to each other as well as to you.

```bash
mur agent install-service coach   # a launchd / systemd user service
mur agent cli dev qa ops          # three agents, tiled panes; --resume picks up where you left off
mur agent stop coach              # stops for real: the service is unloaded first
```

→ [Agents: run, reach, share](docs/guide/agents-and-sharing.md)

### 23:00 · Nothing left the house.

Pull the network cable and the concierge still answers. It runs on a local
multimodal model bundled with the Hub. Point your own agents at Ollama, MLX or
LM Studio, and add a cloud model only when you decide to. MUR is native Rust
with no Electron and no Python sidecar, so a fleet plus a local model fits in
ordinary RAM.

```bash
mur model connect             # no vendor named: probes for Ollama / MLX / LM Studio
mur model connect anthropic   # or bring a key; it goes to the Keychain, not a dotfile
```

Memory, recordings, telemetry and voice all stay under `~/.mur/`.
→ [Models and providers](docs/guide/install-and-chat.md#models--providers)

### 02:00 · The night shift.

Schedules fire in your local time zone. A guarded research run works within a
budget you set. A durable monitor keeps watching your CI, and it survives
daemon restarts.

```bash
mur workflow schedule set digest "0 2 * * *"   # cron in your local zone, name checked up front
mur deep-research "what changed in tokio 2?"   # multi-worker web research, cited sources, egress by explicit consent
mur monitor add --file wait-for-ci.yaml        # validates, probes once, keeps watching
```

Every run has three limits (deadline, stuck time, cost in USD), and
`mur fleet stop` is the kill switch. `mur fleet cancel` is the scalpel: it
drops one job, queued or already running, and the loop moves on to the next.
A member that wants to change its own fleet calls `fleet_propose`; nothing
changes until you review the diff with `mur fleet proposal show` and run
`mur fleet proposal accept` (or `decline`; `decline <agent> --all` clears
everything one agent proposed).
→ [Fleets and automation](docs/guide/fleets-and-automation.md)

### 03:14 · Forgetting, on purpose.

<img src="assets/readme/stop-0314-forgetting.svg" width="100%" alt="Chart: how much an unused memory keeps over 365 days. Session notes halve every 14 days, project notes every 90, core knowledge every 365. Lifecycle: Draft, Emerging, Stable, Canonical.">

What an agent learns is captured, scored and stored as plain YAML you can read.
It climbs through four stages, **Draft → Emerging → Stable → Canonical**, and is
retrieved by hybrid semantic and keyword search for the next session. Knowledge
nobody uses fades on its own clock: session notes halve every **14** days,
project notes every **90**, core knowledge every **365**. So junk does not pile
up. `/pin` keeps what matters, and `/forget` undoes a memory.

→ [Memory: learn and forget](docs/guide/memory.md)

### 07:00 · Waiting for you, not acting for you.

<img src="assets/readme/stop-0700-approvals.svg" width="100%" alt="Example approval card, not live data: coach wants to run git push --force origin main, with Allow once and Deny buttons. Approvals wait for you and never time out into acting alone.">

Approvals wait for you and never time out into acting alone. Force pushes,
protected branches and merges still ask, even after you tell a session
"Don't ask again". An agent can't even schedule itself: it proposes, and you
decide.

```bash
mur agent schedule proposals coach      # what it asked for, in its own words, and when it would fire
mur agent schedule accept coach <id>    # only now does it become a real entry
```

→ [Approvals](docs/guide/security.md#approvals)

### 09:30 · Teach the tools you already use.

You don't have to create a single agent to benefit. MUR installs hooks into the
AI tools it finds on your machine (Claude Code, Cursor, Codex, Gemini CLI, Zed,
Windsurf and 10+ more) and writes what it learned into each tool's own config.

```bash
mur init --hooks   # detect your AI tools and install hooks
mur sync           # write learned patterns into each tool's native config
mur fleet review --main coder --reviewer critic "add retry to the fetcher"
                   # one agent works, another reviews, round after round
```

→ [Teach the AI tools you already use](docs/guide/agents-and-sharing.md#teach-the-ai-tools-you-already-use)

### 12:30 · Lunch: hand a friend an agent.

<img src="assets/readme/stop-1230-handoff.svg" width="100%" alt="A coach.muragent file: signed, no executable code, no secrets. mur agent export coach, and your friend double-clicks it.">

When an agent turns out to be genuinely useful, export it as one signed
`.muragent` file. It carries no executable code and no secrets: private keys
and API keys are stripped at export. Your friend installs MUR Hub once; after
that, agents travel as plain files.

```bash
mur agent export coach                       # writes coach.muragent
mur-agent-runtime --load coach.muragent      # or run it headless, no Hub needed
```

→ [Be given away](docs/guide/agents-and-sharing.md#-be-given-away)

### 15:00 · Walls it can't climb.

<img src="assets/readme/stop-1500-sandbox.svg" width="100%" alt="Kernel sandbox per OS: Linux uses Landlock plus seccomp, macOS uses SBPL, Windows uses a Job Object. The credential store, ~/.ssh, ~/.aws and ~/.gnupg: no access.">

Each agent runs inside the kernel sandbox of the OS it lives on. Your credential
store, `~/.ssh`, `~/.aws` and `~/.gnupg` are refused when a grant is made and
denied again in the kernel, not merely left out. One redaction chokepoint sits
in front of disk, shared by the runtime's telemetry and the CLI's hook capture
log, so a token typed on a command line lands as `[REDACTED:…]` in both.

```bash
mur agent perm list-paths coach   # every path the sandbox will allow or deny, and the seal state
```

An agent that has to test an interactive tool can be given terminals of its own,
off by default. It still can't open yours, and a MUR consent prompt run inside
one refuses it.

```bash
mur agent perm allow-pty coach                  # asks you for a literal yes; restart to apply
mur pty run --timeout 30s -- ./my-tui --demo    # what the agent then runs: one program, one terminal
mur pty start demo -- ./my-tui                  # or one that stays open; prints its name, e.g. demo-l9f31c2ab
mur pty send demo-l9f31c2ab 'save' Enter        # type into it
mur pty wait demo-l9f31c2ab --for 'Saved'       # until the screen shows this
mur pty capture demo-l9f31c2ab                  # what the screen shows now
mur pty stop demo-l9f31c2ab
```

Typing into an open terminal asks you first. One answer can cover further plain
input to that terminal, but risky commands MUR recognises still ask every time.

Controlling VLC (opening videos, playback, explaining the frame on screen) is
also off by default, and macOS only for now. The agent gets a VLC of its own that
can read only the files the agent may read:

```bash
mur agent perm allow-vlc coach                  # asks you for a literal yes; restart to apply
```

These features use a local model that accepts pictures, so the pictures stay on
this machine. What the model says about them becomes part of the conversation: if
the agent itself uses a cloud model, that text is sent to it. Choose the local
model with `mur model role set media <model>`; until then, MUR Hub's built-in
model is used.

Then ask it to watch along ("watch this with me"). When the scene changes, a
short comment from the local model appears in the chat, at most one every two
and a half minutes unless you ask for another pace. Comments are in the
language you chat in. Say "shh" (or 「噓」) to mute it.

→ [Security and permissions](docs/guide/security.md)

### 17:00 · Wherever you are.

Talk to it by voice, with speech (Kokoro 82M) and listening (whisper.cpp) both
on your device, respecting Do Not Disturb and Focus. Pair an iPhone over your
local network with `mur agent pair`. Reach it from Slack, Telegram, Jira or a
signed [webhook](docs/cookbook/c5-webhook.md) (its HMAC secret in the keychain,
an env var or a file), or let the starling sit on your screen as a desktop pet.
The Hub UI speaks English, 繁體中文 and 简体中文.

Leave a chat open in the terminal and it keeps up: a reminder delivered to that
conversation, or a message you send in it from the Hub or another window, shows
up by itself.

Working on two computers? `mur sync fleet` (Pro) shares an agent's settings
between them, while its key, permissions and MCP servers stay each computer's
own. If you changed the same agent on both, each keeps its version until you
choose one. If an older version mixed up keys or permissions, put them back:

```bash
mur agent doctor coach --fix   # keeps a backup; connect external drives first,
                               # it removes grants for paths it cannot find
```

→ [Be everywhere you are](docs/guide/agents-and-sharing.md#-be-everywhere-you-are)

### 18:47 · The flock comes home.

<img src="assets/readme/stop-1847-home.svg" width="100%" alt="18:47, dusk again. The flock comes home. Install once and the day repeats without you.">

Install once and the day repeats without you. Start with the
[Hub](#install) if you want a window, or the [command line](#install) if you
want a prompt.

## How MUR compares

| | MUR | Agent harnesses<br><sub>Archon, …</sub> | Coding agents<br><sub>Claude Code, Cursor</sub> | Memory layers<br><sub>Mem0, Zep, …</sub> |
|---|:-:|:-:|:-:|:-:|
| Local-first multi-agent runtime, native Rust | ✅ | — | — | — |
| Memory that matures and decays | ✅ | — | — | partial |
| Kernel sandbox per OS | ✅ | — | — | — |
| An agent you can hand to someone as a file | ✅ | — | — | — |
| On-device voice | ✅ | — | — | — |
| Feeds what it learns into 16+ AI tools | ✅ | — | partial | — |

MUR doesn't replace your coding agent. It gives it memory, a sandbox and
colleagues.

## Go deeper

| Guide page | Read it when you want to… |
|---|---|
| [Install and chat](docs/guide/install-and-chat.md) | install any way, chat in the terminal, write a skin, continue an `@agent#N` conversation, register models |
| [Agents: run, reach, share](docs/guide/agents-and-sharing.md) | reach an agent by voice, iPhone, Slack or the Hub, export a `.muragent`, plug MUR into your AI tools |
| [Memory: learn and forget](docs/guide/memory.md) | see how knowledge is captured, matures, decays, and is pinned or forgotten |
| [Security and permissions](docs/guide/security.md) | grant or revoke folders, hosts, SSH keys and browser logins; see how approvals stay tamper-evident |
| [Fleets and automation](docs/guide/fleets-and-automation.md) | run a squad, a review loop, schedules, limits, durable monitors or deep research |
| [Reference](docs/guide/reference.md) | the architecture, the full command tree, building from source, the roadmap |

Also: [cookbook recipes](docs/cookbook/) · [runtime overview](docs/architecture/runtime-overview.md) · [hosted docs](https://app.mur.run/docs/core)

## Contributing

Issues and pull requests are welcome; start with [CONTRIBUTING.md](CONTRIBUTING.md).
Building from source needs a recent stable Rust (edition 2024):

```bash
git clone https://github.com/mur-run/mur.git && cd mur
sh scripts/hooks/install.sh     # once per clone: the tracked pre-commit hook
cargo build --workspace         # the GUI apps are workspace-excluded
cargo nextest run --workspace && cargo clippy --workspace -- -D warnings
```

Toolchain notes, release builds and the GUI apps: [docs/BUILD.md](docs/BUILD.md).

## License

[MIT](LICENSE)

<div align="center">
<br>
<sub><b>Local first. Native Rust. Yours.</b></sub><br>
<sub><a href="https://mur.run">mur.run</a> · <a href="https://app.mur.run/docs/core">Docs</a> · <a href="https://github.com/mur-run/mur/releases">Releases</a></sub>
</div>
