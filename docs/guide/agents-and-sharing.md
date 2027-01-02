# Agents: run, reach, share

> What a single agent is, how you reach it, how it is exported, and the tools it plugs into.
>
> Part of the [MUR guide](../../README.md) · back to the [README](../../../../README.md)

## 🤖 Run as a real local process

One BusyBox-style runtime binary, one symlink per agent (`mur_agent_coach`).
Each agent owns its model binding (Ollama, MLX, Anthropic, OpenAI, … via the
`~/.mur/models.yaml` registry), system prompt, MCP servers, skills,
keychain-backed secrets, cron schedules, webhook receiver, and a rotating Ed25519
identity. `mur agent` exposes 40+ subcommands for the full lifecycle — create,
chat, export, schedule, permissions, telemetry, trash, rollback. When you need
to reach past them, `mur agent dial <name> <method> [json]` calls an A2A method
on a running agent and prints the raw result — `memory/reload`, `tasks/list`,
`turn/steer`, `turn/background`, `model/set`. Those five are owner controls: the CLI attaches a
proof that the call comes from you, so run it as the same user and `MUR_HOME`
as the agent. `tools/list` and `tools/call` are refused for every caller but
the agent itself.

Its tools can hand back images, not just text. Point `read_file` at a
screenshot, a photo, a rendered chart, and a vision-capable agent *looks* at it;
an MCP server that returns image content reaches the model the same way. Before
this the bytes were decoded as text and the model — with no way to say it never
saw a picture — described one anyway.

A slow `bash` command is never killed by its own timeout. `timeout_secs`
(default 30s, cap 600s) now bounds only how long one call waits — past
that, the command keeps running and the reply carries a `job_id`;
`bash_wait` keeps waiting on it, `bash_kill` stops it (its whole process
group, so `cargo`/test binaries/pipeline stages die with the shell).
Before this, a build or test suite that ran past its timeout was killed
mid-way and reported as a failure with no way to recover the work.

An agent reads the project's own instruction files. In every directory from
the repo root down to the working directory, the first of `AGENTS.md`,
`AGENT.md` or `CLAUDE.md` is loaded, root first, so a deeper file reads as the
more specific rule. They reach the model as project context in the first user
message, not as operator rules. They cannot widen permissions: a file the
agent could not `read_file` itself is left out. The total is capped at 32 KiB
or half the conversation-history budget, whichever is smaller, and anything
cut is named rather than silently dropped.

---

## 💬 Be everywhere you are

- **Live fleet progress in the terminal** — when an agent kicks off a fleet
  from chat, `murmur` automatically arms a per-member status rail and streams
  milestone lines (delegations with their sub-goal, member-written completion
  summaries with elapsed time, run outcomes, approval gates) into the
  transcript as they land in the fleet's signed channel.
- **MUR Hub** — one master–detail shell for every page (agents, fleets,
  chats, skills / workflows / MCP / plugins, settings): source list with filter
  and facets, full-width detail, ⌘K palette, **⌘↩ to open any agent or fleet in
  its own window**, a side-peek from Home, ⌘-click multi-select with bulk
  Start / Stop, streaming replies, human-in-the-loop tool approvals (with a
  per-conversation **Don't ask again this session** that shares the CLI's
  scope rules — force pushes, protected branches and merges still ask), a
  **Permissions** section that shows every entitlement the sandbox will enforce
  and edits it in place (folders through the native picker, hosts, spawn, tool
  rules — each change is one CLI call and a re-read, so the Hub and
  `mur agent perm show` never disagree), and drag-out **desktop pets** with
  expressions and speech bubbles.
  [Docs](https://app.mur.run/docs/core/mur-hub).
- **Voice** — fully on-device TTS (Kokoro 82M) + STT (whisper.cpp); respects
  Do Not Disturb, Focus, and a busy microphone.
- **iPhone** — the in-repo iOS companion (`mur-mobile-app`) pairs over LAN with
  `mur agent pair` (QR); off-LAN traffic can go through a relay on mur-server.
  All AI stays on your Mac. The link is not end-to-end encrypted yet: on the LAN
  it is plain `ws://`, so use it on a network you trust, and through the relay it
  is TLS that ends at mur-server, which can read it. `mur agent devices` lists
  paired phones; `mur agent unpair` removes one and ends the session it has open.
- **Two computers** — `mur sync fleet` (Pro) downloads and then uploads your
  agents, models and skills. A download never replaces a change you have not
  uploaded. If the server has a different version too, both stay where they are,
  the command says so and fails, so a script notices. `mur sync fleet
  --force-local` then keeps yours, and `mur sync fleet --force-remote` takes the
  server's and saves a copy of yours in `~/.mur/sync-conflicts/`. Both apply to
  every conflict at once. If you rename an agent on one computer, the other asks
  you to rename it there too, and neither flag replaces it until then. The skills
  MUR installs itself are the exception: a sync replaces them, so keep your own
  changes in a skill with another name.
- **Watch together** — agents open videos in VLC, explain the current scene,
  analyze whole videos with timestamps, and (opt-in) comment on scene changes —
  on a local model that accepts pictures. Choose it with
  `mur model role set media <model>`; until then MUR Hub's built-in model is
  used. The pictures stay on your machine; the comments and explanations are
  part of the conversation, so an agent that uses a cloud model sends that text
  to it. An agent needs `mur agent perm allow-vlc <agent>`
  before it can control VLC (macOS only for now). Comments appear in the
  conversation where you asked, at least 150 seconds apart by default. The first
  one can take a minute or more, while the model loads. They are in the language you
  chat in. Say "shh" (or 「噓」) to mute. The session ends when the
  agent restarts, after an hour with nothing playing, or when the model does not
  load or fails three times without an answer in between; it then says so in the
  conversation.
- **Bridges** — Slack, Telegram, Jira (`@mur implement PROJ-123`), and webhooks.

## 🎁 Be given away

```mermaid
flowchart LR
    A["Your agent<br/>in Hub or CLI"] -- "Share /<br/>mur agent export" --> B["coach.muragent<br/>signed · sanitized · data-only"]
    B -- "any channel" --> C["Friend<br/>double-clicks"]
    C --> D["Hub verifies signature,<br/>guides model setup"]
    D --> E["Agent alive<br/>on their machine"]
```

The `.muragent` package is DSSE-signed and **contains no executable code and no
secrets** — private keys and API keys are stripped at export. The recipient
installs MUR Hub once (signed + notarized); after that, agents travel as plain
files.

MUR publishes agents the same way. `mur official list` browses the curated
catalog and `mur official install agents/<name>` installs one — the bundle is
signed by MUR and carries a license bound to your account, so an installed
official agent verifies on your machine and nowhere else. The Hub's **+ New
Agent** wizard offers the same catalog as a source.

---

## Teach the AI tools you already use

MUR's memory layer works even if you never create an agent — it rides along with
Claude Code, Codex, Cursor, Gemini-family CLIs, and a dozen more:

```bash
mur init --hooks                              # install hooks for detected AI tools
mur sync                                      # write learned patterns into each tool's native config
mur notes search "how we handle auth errors"  # query your accumulated memory
```

`mur sync` only writes instruction files that already exist in the repo
(`AGENTS.md`, `.cursorrules`, `.windsurfrules`), and only skills that belong
there: skills scoped to another project or a fleet are left out, and so is any
skill with zero relevance to the project, however often it's used elsewhere. If
nothing qualifies, the file is left untouched. `--project` widens the match from
the directory name to also include the detected language and the git remote's
repo name.

These files stay yours. MUR writes only between its `MUR:START` and `MUR:END`
markers, so keep your own rules outside them. Before it first adds them to a
file, and before it replaces anything you wrote between them, it saves that file
in `~/.mur/rules-backups/`. The unmarked list that older versions wrote is
removed at the same time, but a section you changed or added to stays. MUR does
not write to a file that is a link to somewhere outside the project.

With cloud sync on (`sync.method: cloud`), `mur sync` also syncs your workflows
between devices. An edit you have not uploaded yet is kept and then uploaded. If
the same workflow was also changed elsewhere, the server's version is used and
yours is saved in `~/.mur/workflow-conflicts/`. To get it back, copy it over the
file in `~/.mur/workflows/` and run `mur sync` again.

If another device uploaded a newer version in the meantime, the server refuses
your upload instead of replacing that version. MUR names the workflow and leaves
your file as it is; run `mur sync` to settle it as described above. A sync cannot
update a workflow whose name contains `..`, `~` or `\`, or starts with `-`; to
upload yours, rename its file and change `name:` in it to match. A device with an
older MUR can still replace a newer version, so update all of them.

## Dev-discipline skills (built-in)

MUR ships a curated engineering-discipline pack — internalized from the
MIT-licensed [obra/superpowers](https://github.com/obra/superpowers) and
[mattpocock/skills](https://github.com/mattpocock/skills) (see
`docs/ATTRIBUTIONS.md`), merged and adapted to MUR's runtime (no sub-agents
required; delegation-aware). One hub routes; sixteen on-demand leaves carry
the method:

`mur-dev` (hub) · `mur-grilling` · `mur-brainstorm` · `mur-domain-modeling` ·
`mur-writing-plans` · `mur-tickets` · `mur-executing-plans` ·
`mur-delegate-dev` · `mur-worktree` · `mur-tdd` · `mur-debugging` ·
`mur-code-review` · `mur-receiving-review` · `mur-verification` ·
`mur-finishing-branch` · `mur-merge-conflicts` · `mur-skill-authoring`

- Zero token cost until used: only the hub appears in the session-start
  learning index; leaves load on demand (`mur skill show mur-tdd`).
- Never-shadow: with the superpowers plugin installed, the hub hides itself
  on the CLI surface (`skills.dev_discipline_index: auto|always|never` in
  `~/.mur/config.yaml`); a user-authored skill with the same name is never
  overwritten.

---

## 🔌 Power the tools you already pay for

Three integration layers, by interaction shape:

| Layer | Shape | What it does |
|---|---|---|
| **Hooks** | fire-and-forget | `mur sync` writes memory into each tool's native config; session hooks inject context automatically |
| **MCP server** | interactive | `mur-mcp-server` (stdio) exposes 18 tools — search, recall, project code search, agent status, token compression, media control |
| **Skills** | teaching | curated manifests that tell agents *when and why* to reach for MUR |

Synced tools include Claude Code, Gemini CLI, Auggie, Cursor, Copilot CLI,
OpenClaw, OpenCode, Amp, Codex, Aider, Windsurf, Zed, Junie, Trae, Cline, and
Amazon Q. The compression tools (`mur_compress` / `mur_retrieve`) shrink large
payloads 40–80%, reversibly — originals stay retrievable by hash.

**Keeping a tool's output uncompressed.** Large tool output is offloaded and
replaced by a note with a hash; an agent opens it with `mur_retrieve`. To keep
a tool's output from being compressed, exempt it in one of two places. The
tool's own limits still apply: `fetch` still returns long pages in parts.

```yaml
# ~/.mur/compress.yaml: not tied to one agent; exact tool name as that surface sees it
auto:
  exempt_tools: ["mcp__research-gateway__fetch"]

# the agent's profile.yaml: add to the server's existing entry; bare tool name, hot-reloaded
mcp_servers:
  - name: research-gateway
    compress_exempt_tools: ["fetch"]
```

**Code navigation for agents.** `mur code-nav setup --agent <name>` gives an
agent structural search with ast-grep; add `--with-serena --project <repo>` for
LSP-backed symbol lookup (definitions, references, hover). Every binary and
Python interpreter it installs lives under `~/.mur/tools/`, the agent's sandbox
is granted exec only there, and serena's config is checked before every launch
so a repo can't swap in its own language server. High-risk language servers
(Rust, TypeScript, Go, …) stay off unless you name them with `--lsp`.
`--lsp` only ever adds to an entry's languages; `--lsp-only <lang>` (repeatable)
sets them to exactly that list, which is how you drop a language whose server
won't start. If a listed language's prerequisite is missing, `--lsp-only`
refuses and changes nothing rather than dropping it.
`--lsp vue` adds Vue single-file components and implies `--lsp typescript`
(its companion server); setup hints at it when the project has `.vue` files.
Re-runs ask only about what changed since the last successful setup. If setup
fails partway, nothing is recorded, so the next run asks again about
everything, including steps that already succeeded. With `--with-serena`, setup
finishes by starting each enabled language server under the agent's sandbox and
reporting whether it answered `initialize`; without it, no server is started and
nothing is smoke-tested. A server that fails, or a launch that cannot be
verified (setup run from an already-sandboxed shell, or a host where the
sandbox does not enforce), fails setup; the installs and grants are kept.

You don't have to remember any of this. When murmur starts in a code
workspace (a directory with `.git`, `Cargo.toml`, `package.json`, `go.mod`,
`pyproject.toml`, or another project marker, found by walking up from the
working directory) and the agent has no code-nav setup, it shows a one-time
tip with the setup command as a Tab chip, pre-filled with
`--with-serena --project <repo root>`. Nothing runs until you review and send
it. The same workspace check decides when the bundled `mur-search` skill
loads, so search guidance follows where you work, not the language you type
in. A skill can use the same gate: a `session_start` trigger with
`workspace_markers: [...]` fires only when one of those files is found.

`mur code-nav doctor [--agent <name>]` checks later that what setup recorded
still holds: each install is on disk at the pinned version, each grant is still
in the agent's profile, and each entry's `project.yml` lists the languages
setup wrote. It also flags code-nav grants that setup never recorded, such as a
hand-added write grant on `~/.npm`. It is offline and read-only. Each warning
comes with the exact `mur agent perm …` or `mur code-nav setup …` command that
fixes it. A corrupt manifest is reported as an error, never as "not set up".

To navigate a second repo, append another entry with its own `SERENA_HOME`:
`mur code-nav setup --agent <name> --with-serena --project <repo2> --entry serena-b`.
Two serena processes sharing one home race on its project registry and drop a
registration; one home per entry avoids that. `--entry` defaults to `serena`,
which keeps `<agent home>/serena`; any other name gets its own
`<agent home>/serena-homes/<name>`.

**Several agents and repos at once.** `mur code-nav setup --wizard pm qa`
lists your indexed projects (`mur project list`) for every named agent at once,
detects each project's languages from its marker files (`Cargo.toml`,
`package.json`, `pyproject.toml`, `.vue`, …), and prints one combined plan:
each target with the equivalent single-agent command, the shared installs (each
once), new grants per agent, and a project × agent matrix. One confirmation
applies it; a second question comes only if installing turned up new exec
lanes. Languages are picked once per project; Lua, C/C++ and the high-risk
servers are shown but stay off until you tick them. For a narrower set on one
agent, run the printed single-agent command with `--lsp-only`.

- Projects every agent already serves start ticked; one only some agents serve
  is labelled and left unticked. `Customize per agent?` gives each agent its
  own list. Unticking never removes an entry — remove it with
  `mur agent mcp remove <agent> <entry>`.
- `Add a path…` (or `--path <dir>`, repeatable) takes a directory that is not
  indexed. The filesystem root, your home directory itself and anything under
  `~/.mur` are refused.
- A repo an agent already serves under another entry name reuses that entry,
  so its tool names don't change. A name already serving another repo gets a
  suffixed name (`<name>-2`), never a repoint.
- After granting, it offers to restart the running agents that changed, once
  each. A target whose install, lane question or commit failed keeps its
  agent from restarting, and you get the exact `mur agent restart` command.
  With `--yes` it grants and prints that command; add `--restart` to restart
  too. In murmur, `!mur code-nav setup --wizard …` opens in the terminal.

An entry name is 1–64 characters of lower-case `a-z`, `0-9`, `_` and `-`, and
must survive tool-name sanitizing unchanged: no trailing `_` and no `__`. It
also must not share a tool prefix with another MCP server on the same agent
(`code_nav` and `code/nav` both become `mcp__code_nav__*`, so one would silently
replace the other's tools). `setup` refuses these before it installs or writes
anything. If you set up a custom-named entry before per-entry homes existed,
the agent now points at a home that was never created. Starting it fails with
the exact `mur code-nav setup … --entry <name>` line to re-run.
