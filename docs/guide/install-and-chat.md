# Install and chat

> Every install route, the terminal chat (`murmur`), skins, `@` conversations, and the models registry.
>
> Part of the [MUR guide](../../README.md) · back to the [README](../../../../README.md)

## The 5-minute path — MUR Hub (macOS, Apple Silicon)

1. Download **[MUR-Hub-aarch64-apple-darwin.dmg](https://github.com/mur-run/mur/releases/latest)** from the latest release.
2. Drag **MUR Hub** into Applications and open it.
3. Say hi — the built-in concierge agent **MUR** is alive immediately: **offline,
   no API key, no signup**, running on a bundled local multimodal model.
4. **+ New Agent** asks where the next one comes from — a **role template** MUR
   fills in for you (skills, system prompt, least-privilege permissions), the
   **official catalog**, or a `.muragent` a friend shared. Giving it a pet look
   is the last step of every route, so any agent can live on your desktop.

Received a `.muragent` file from a friend? **Double-click it.** Hub verifies the
signature, walks you through model setup, and the agent comes alive.

> Power users: Hub menu → *Install Command-Line Tools…* puts `mur` on your `PATH`.

## The CLI path

```bash
# macOS / Linux
curl -fsSL https://mur.run/install.sh | sh

# Windows (PowerShell)
irm https://mur.run/install.ps1 | iex

# Homebrew (macOS arm64)
brew install mur-run/tap/mur

# Later: upgrade in place — agents AND the daemon restart onto the new
# binary, each verified and reported in a per-agent summary table
mur update --restart-agents

# Already current but agents won't launch? `mur update` also verifies the
# installed runtimes and restores any broken one from the CLI's own release
# (`--check` reports without touching anything; Homebrew installs report only)
mur update --check
```

### From source

`mur` is not a single crate on crates.io: the `mur-core` name there belongs to an
unrelated, yanked package. Build the five binaries a release ships from a clone:

```bash
git clone https://github.com/mur-run/mur.git && cd mur
cargo install --locked --path mur-core                                    # mur
cargo install --locked --path mur-mcp-server                              # mur-mcp-server
cargo install --locked --path mur-daemon                                  # murmurd
cargo install --locked --path mur-agent-runtime --bin mur-agent-runtime
cargo install --locked --path mur-research-gateway --bin mur-research-gateway
ln -sf mur "$HOME/.cargo/bin/murmur"                                      # quick form of `mur agent cli`
```

The list matches [`release/binaries.toml`](../../release/binaries.toml). Toolchain
notes: [docs/BUILD.md](../BUILD.md).

## First steps

```bash
mur init                                      # interactive setup wizard
mur agent create coach --model llama3.2:3b    # create an agent (default provider: ollama)
mur agent install-service coach               # run it as a launchd/systemd user service
mur agent cli coach                           # streaming TUI chat with tool approvals
mur agent cli dev qa ops                      # three agents, tiled panes (tmux/zellij/WezTerm/kitty)
                                              #   --resume continues the last conversation
murmur coach                                  # quick form (murmur symlink), identical to mur agent cli coach
murmur coach --skin mur                       # skins: ansi (default — follows your terminal's own
                                              #   colours) | light | mur (brand) | clay (warm terracotta
                                              #   on dark); /skin switches and remembers; your own
                                              #   skins go in ~/.mur/skins/<name>.yaml (see below)
#   in the chat: !cargo test                  # runs locally; the output goes to the agent as your message

mur agent stop coach                          # stops it for real: unloads the service first, so
                                              #   the supervisor cannot respawn it a second later
mur agent remove coach                        # unregisters it — add --purge to delete its data too
```

<p align="center"><img src="../../assets/demo.gif" alt="mur agent cli — streaming TUI chat with a local agent" width="92%" /></p>

In the chat, `/model` lists your registered models and switches *this window* to another one mid-conversation — no restart, and any other murmur window open on the same agent keeps the model it had. `/effort` shows the reasoning levels the model this window is on actually accepts and sets one, again for this window only; a level the model has no step for is reported, not silently swallowed. Add `--save` to either (`/model fast --save`, `/effort high --save`) to make it the agent's default as well: it is written to the profile and used by new windows and by any window that has not picked its own. A window's own choice lasts until you close it. If the agent was upgraded but not restarted since, it cannot switch per window yet — murmur says so in the reply, and `mur agent restart <agent>` fixes it. `/login` shows OAuth health for every provider and re-authenticates one without leaving the TUI: it re-reads the credential, asks the owner CLI to refresh, and only falls back to a real browser login if neither worked. `/secret <KEY>` hands the agent a credential — a gitea token, an API key — through a hidden prompt instead of the chat box, so the value never enters the conversation the model reads or the signed channel it is stored in; the agent gets it as `$KEY` in its shell, and every tool result comes back with the value masked. Type `/` to open a completion menu of every slash command and the agent's skills — `↑↓` to move, `Tab`/`Enter` to accept, `Esc` to dismiss. It completes arguments too, read from the agent rather than a fixed list: `/effort` offers the levels this model actually has, `/model` your registry aliases, `/secret` the keys it already holds, `/forget` its own notes. A model with no reasoning parameter offers nothing and says so, instead of a level it would have to silently drop. A settings menu marks the value in force, so `/model`, `/effort`, `/skin`, `/auto` and `/verbose` show where you are before you move. `/channels` lists the agent's conversations with a stable number each — `/channels 2` (or `#2`, as the status bar shows it) switches by number, `/channels 01a0d420` (or `#01a0d420`, or the whole id) by id, and `--follow` tails one. Fleet and workflow runs are never switched to (nor picked by `--resume`), and neither are the agent's own approval and start-notice logs, which are not listed at all. The ones this agent takes part in (as the fleet's router or a member) are listed under their own `runs` heading, follow-only: `--follow` tails one by the number shown there or by id, e.g. `/channels #fleet-dev --follow`, and the same number without `--follow` is refused with that command; the number is assigned once at creation and never reused, so deleting a channel never renumbers the rest. `/review` runs a two-agent review loop right in the chat (see *One agent works, another reviews it* in [Fleets and automation](fleets-and-automation.md#fleets)). `/search <query>` queries the project index from the chat and shows a three-line preview per hit, with `--lines N` when three is not enough and `--expand <id>` to pull one hit's full chunk into the transcript — a hit whose interesting part sits below the cut no longer sends you out to a shell grep; `--all` widens the search past the current project and `--send` hands the results to the agent as your message. `!` runs a command on your machine — `!cargo test`, `!git log --oneline -5` — and its output goes to the agent as your message the moment it finishes, so you can ask about it without pasting anything; `Tab` completes commands on your `$PATH` and then paths under the chat's working directory. A long command doesn't have to hold the input hostage: its live output shows in a small region above the input, `Ctrl+B` (or `/bg`, alias `/background` — inside tmux the first `Ctrl+B` goes to tmux) moves it to the background, and `!cmd &` starts it there directly. Up to 8 jobs run at once, each tagged with the channel it started in; `/jobs` lists them, `/jobs N` pages one's output, `/jobs fg N` brings one back and `/jobs kill N` stops it (a bare `/fg` or `/kill` only points you there). `Ctrl+C` only ever stops the foreground command, never a job. A finished job never starts a turn on its own: if the agent is mid-turn the output is steered in, otherwise it rides your next message on that channel (`📎 N finished job outputs queued`). Quitting stops running jobs — murmur asks once first. The same `Ctrl+B` / `/bg` moves a running *agent turn* to the background once no `!command` is in front (a command always goes first, so a second press takes the turn), and `/new` or `/channels N` now leave the current turn running there instead of cancelling it. A backgrounded turn keeps going on the agent: AUTO still answers its read and write calls while this murmur stays open, any other approval it asks for waits for you instead of timing out, its channel shows 🔔 in `/channels` while it waits (`⋯` while it runs), switching to that channel names each waiting call with the `mur agent hitl <agent> approve` line that answers it — or answer it in place with `/approve` or `/deny` (add an id prefix when more than one call is waiting; murmur lists them rather than guess), and the agent itself writes the reply into the channel — so it is there even if you quit murmur before the turn finished. And when the agent offers you choices, they appear as `Tab`-to-fill suggestions right in the input: a single one as greyed ghost text, several as a picker. When the agent wants you to *run* something — a shell command, a slash command, or a restart of itself after an MCP edit only a restart applies — it offers it as a one-row **proposal chip** above the input instead of asking you to retype it: `Tab` puts a `!command` or `/command` into an empty input for you to review and send — a restart chip inserts `!mur agent restart <agent>` the same way — and nothing runs on its own. A chip disappears 120 s after the turn ends unless you pin it with `Ctrl+K`; the agent's proposals are vetted first, so placeholders like `<name>`, control characters and secret-shaped strings never reach the chip.

**Messages from elsewhere show up on their own.** A reminder delivered to the conversation you have open, or a message sent in it from the Hub or another murmur window, appears within about a second — no need to reopen the conversation. While the agent is answering you, while you are scrolled up reading, or while the full-screen transcript (Ctrl+O) is open, such a message waits: it shows once the answer is done, you are back at the bottom, or the transcript is closed.

**Your own skin.** Drop a file in `~/.mur/skins/<name>.yaml` (the name is lowercase letters, digits and `-`) and select it like a built-in: `--skin dusk`, `cli.skin: dusk`, or `/skin dusk`. It names a base with `inherits:` — a built-in, or `none` — and overrides only what it lists:

```yaml
# ~/.mur/skins/dusk.yaml
inherits: mur              # required: ansi | light | mur | clay | none
assumed_bg: "#101020"      # needed when the skin uses #rrggbb and its base has no background
tokens:
  accent: "#ff9e64"        # [bold|dim|italic|underlined|reversed …] [colour] [on colour], or `none`
  surface_alt: "on #16162e"
layout:
  border_type: rounded     # plain | rounded | double | thick; also inner_padding (0–4), compact_input
```

Colours are `#rrggbb`, the sixteen terminal slots (`red`, `light-blue`, `dark-gray`, …) or `default`. Under `inherits: none` the ten core tokens (`text muted emphasis accent accent_alt ok warn error border badge`) are required and the rest are derived from them. Every colour is contrast-checked against the background it is painted on when the file loads (7:1 for body text, 4.5:1 for other text), and a skin that fails any rule — an unknown key, a typo, an unreadable colour — is rejected whole: at startup murmur falls back to `ansi`, and a mid-chat `/skin` keeps the skin you had, both with a one-line reason. `/skin` on its own lists the built-ins and every file in `skins/`, a broken one with its errors. A file can't take a built-in's name, and nothing but you writes to `skins/` — no agent, fleet or install brings one along.

### `@` mentions: one conversation that survives restarts

Every chat is a numbered channel, and the agent rebuilds the conversation
from that channel's signed log on every turn. So `#3` is the same thread after
the runtime restarts, after its cache evicts it, and after
`mur channel repair`. `@agent#N` addresses it from anywhere:

```bash
mur agent send '@coach#3' 'and the second option?'  # continue conversation #3 (writes as coach, then dials)
mur agent send '@coach' 'hi'                        # coach's latest conversation, or a new one
mur agent send '@agent:coach#3' '…'                 # explicit namespace; @fleet:name is refused until fleet delivery ships
```

In murmur, `@coach#3 text` switches the pane to `#3` and sends; `/channels 3`
only switches. The status bar shows the address as `coach#3`. A pane is bound
to its agent, so `@other …` sends nothing and points you at
`mur agent send '@other' …`. Addressing refusals print their code, exit
non-zero, and never create a channel or add a participant: `RESERVED_NAME`
(`agent`, `fleet`, `all`), `UNKNOWN_TARGET`, `AMBIGUOUS_TARGET` (use `@agent:`
or `@fleet:`), `UNKNOWN_CONVERSATION`, `CHANNEL_NOT_CONVERSATION`,
`NOT_A_PARTICIPANT`, `TARGET_OFFLINE`. If the agent's runtime dies mid-turn,
the send reports `TARGET_EXITED`; the message is already in the channel, so
restart the agent and resend to the same `#N`.

The agent refuses a channel turn it cannot trust, and murmur shows the
refusal instead of retrying it. Checks run in this order; the first failure wins:

| JSON-RPC code | Message prefix | When |
|---|---|---|
| -32020 | `unknown conversation:` | no channel with that id on this host |
| -32021 | `channel too new:` | written by a newer MUR |
| -32022 | `channel is not a conversation:` | a fleet or workflow run |
| -32023 | `not a participant:` | the agent is not a member |
| -32024 | `conversation repairing:` | `mur channel repair` is in progress |
| -32025 | `conversation damaged:` | `data.reason` is one of `manifest`, `unparseable`, `signature`, `chain`, `anchor`, `log-regressed`, `watermark` |
| -32026 | `conversation busy:` | more than `mention.conversation_max_waiting` turns (default 4, `~/.mur/config.yaml`) already wait |

When a conversation is busy because one of its turns is parked waiting for your
approval, murmur also lists each waiting call with the `/approve <id>` and
`/deny <id>` that answer it. The first `/approve <id>` prints the whole call; run
it again to approve what you just read. Then send your message again.

A damaged conversation is fixed with `mur channel repair <channel>`. The full
reference is in [docs/cookbook/at-mention-conversations.md](../../docs/cookbook/at-mention-conversations.md).

`mur channel delete <handle>` removes a conversation for good: its log, its
index and search rows, its signed head, and every agent's copy of its history
(`~/.mur/agents/<agent>/conversations/channels/<id>.json` and the older
`conversations/<id>.json`). The handle is the one `/channels` shows (at least
4 characters), or the whole id; a prefix that matches more than one channel
deletes nothing and lists the matches. It shows the conversation and asks
first (`--yes` without a terminal). It refuses while a turn is running in the
conversation, however long that turn takes — the turn would write its history
back — and `--force` does not override that; a turn that starts during the
delete waits and then finds the conversation gone. It also refuses while an
approval request is pending (`--force` overrides this one), and refuses fleet
and workflow run channels outright — those are audit records.

In `--plain` mode a line starting with `/` is never sent to the agent:
`/quit` and `/exit` end the session, and any other slash command prints a
one-line hint on stderr (slash commands need the TUI). Start a line with `//`
to send text that begins with `/`; a path such as `/etc/hosts` is sent as is.

If a message gets no reply, the reason goes to stderr. Stdout carries the replies
along with progress lines, such as `→` when a tool starts and `✔` or `✗` when it
ends; a `✗` means that tool call failed, not that the message did. With piped
input, the command exits with code 1 if any message got no reply; the remaining
lines are still sent first.

## Models & providers

Agents draw from a local provider/model registry at `~/.mur/models.yaml`:

```bash
mur model connect anthropic                   # one key, many models: prompts for the API key (stored
                                              #   in the Keychain), lists the vendor's models, adds
                                              #   the ones you pick — with pricing already filled in
mur model connect deepseek --base-url https://api.deepseek.com
mur model connect                             # no vendor: probe local runtimes (Ollama / MLX / LM Studio)

mur model add gpt5 --provider openai --model gpt-5.2 --secret env:OPENAI_API_KEY
                                              # add one model by hand; pricing + context window are
                                              #   auto-filled from the models.dev catalog (--no-fetch
                                              #   to skip, --input-cost/--output-cost to set by hand)
mur model list                                # list registered models
mur model show gpt5                           # provider, model, effective in/out cost, context window
mur model prices refresh                      # refresh the cached models.dev price catalog
mur model doctor                              # offline check: dangling model_refs, ids the catalog
                                              #   never carried, profiles disagreeing with their ref,
                                              #   secrets sitting in plaintext on disk, non-zero
                                              #   per-token rates on subscription or local entries,
                                              #   and `cache_ttl` on a provider that never sends it
mur model import ~/from-laptop/models.yaml    # merge another machine's registry (never deletes;
                                              #   reports which secret refs need a key here)
```

**Models for single features.** Two features take their model from a role in the registry, not from the agent that uses them:

```bash
mur model role set media <model>      # watching together, explaining the screen, analyzing videos
mur model role set triage <model>     # the check before a fleet dispatches a task (off by default)
mur model role list
```

- `media` accepts only a model that runs on this machine, because it is sent what is on your screen. An address on this machine is not enough: a model gateway listens there too and forwards to the cloud. The entry must be a local provider or vendor (Ollama, MLX, LM Studio), or carry `billing: local`. With `billing: local` you vouch for the server: MUR cannot see whether a program on this machine passes requests on, so do not set it on a gateway. An Ollama model that runs in Ollama's cloud is refused. So is one for which Ollama does not say where it runs, for example because a proxy blocks `/api/show`. A server that answers with an error when asked whether it is Ollama is sent nothing, for example because it is overloaded or needs a key the entry does not have. The exceptions are 404, 405 and 501, which mean that it has no such page: it is then taken for another local server, like one that answers without identifying itself as Ollama, and the entry is trusted. So MUR cannot recognise an Ollama behind a proxy that hides `/api/version`. While watching together, MUR asks again before each picture it sends.
- Before saving, MUR shows the `media` model, and the fallback if you set one, a red picture and asks for its colour, because a model that cannot see would only fail later. This also loads the model, so it can take a minute. `--no-check` skips this test, but not the check that both run on this machine. If the fallback's server is not running at that moment, the role is saved with a warning; with `--no-check`, the same goes for the model itself. MUR checks again that the model runs on this machine before it sends anything, but does not repeat the picture test.
- If your local server needs an API key, do not keep the key in a file under `~/.mur/secrets/`: screen explanation and video analysis run inside the agent's sandbox, which cannot read that folder.
- `triage` accepts models of the providers `ollama`, `openai`, `anthropic`, `openrouter`, `gemini` and `claude`. Others, such as `codex`, are refused. The model is sent the description of the task. To check tasks only with a model on this machine, add `--privacy-local-only`: `triage` then follows the same rule as `media` instead of the list above, when you set the role and again before each task. This covers the check only: the agents that then do the task use their own models, which may be cloud ones. If the model cannot be used, the task is dispatched without the check. Add the option each time you set the role; without it, the role is no longer local-only. It has no effect on other roles, and `media` is always local-only.
- While `media` is not set, the video and screen features use MUR Hub's built-in model if the Hub is running it.
- If an agent cannot reach a model you added after it started, restart the agent: its sandbox opens the ports of the models it knew at start.

**Prompt-cache rates.** Beside `input_cost_per_1k` / `output_cost_per_1k`, an entry can carry `cache_read_cost_per_1k` and `cache_write_cost_per_1k` — what the provider charges for prompt tokens served from, and written to, its prompt cache. `mur model add` and `mur model connect` fill them from the models.dev catalog when it lists them. Cost accounting (a fleet's `cost_usd` cap, the conversation cost report) then prices each part of the prompt at its own rate. An entry without them prices cached tokens at the full input rate — an upper bound, never an undercount — so an entry registered before these fields existed keeps that behaviour until you re-add it.

```yaml
claude_sonnet:
  provider: anthropic
  model: claude-sonnet-4-5
  input_cost_per_1k: 0.003
  output_cost_per_1k: 0.015
  cache_read_cost_per_1k: 0.0003     # cache hits
  cache_write_cost_per_1k: 0.00375   # cache writes
```

**Prompt-cache lifetime.** Anthropic keeps a cached prompt for 5 minutes. An entry can ask for one hour instead:

```yaml
claude_opus:
  provider: anthropic
  model: claude-opus-5-6
  cache_ttl: 1h     # 5m (default) or 1h
```

A 1h write costs 2× the input rate instead of 1.25×, so this is not a free win. It pays when more than about 40% of the tokens written to the cache would otherwise be written again after a pause of 5 to 60 minutes (38.5% on Opus 5.6, where a cache read costs 5% of the input rate). Long conversations that wait for builds or approvals usually pass that line; short one-off tasks do not. A fleet's `cost_usd` cap counts 1h writes at the 1h rate.

- Only `provider: claude` and `provider: anthropic` send it. `mur model doctor` warns when it is set anywhere else.
- With a fallback chain, routing or smart, an agent uses the new value from its next request. Without them, restart the agent.
- Any other value makes the whole `models.yaml` fail to load.
- Upgrade the CLI, the Hub and running agents first. An older version ignores the field, and drops it when it rewrites the file. So does anything that replaces the entry: `mur model add` on the same key, `mur model import --force`, or disconnecting and reconnecting a Claude subscription in the Hub. Set it again afterwards.

Setting up a second machine is copying `models.yaml` and running `mur model import`: the file holds
secret *references*, never key material, so it is safe to move around — and the import tells you
exactly which refs still need a key on the new machine.

Providers rename and retire model ids constantly. The registry key is the stable name your agents point at, so a rename is **one edit to `models.yaml`** and every agent using that key follows — no per-agent migration. `mur model doctor` reports where that indirection has come apart; it is read-only and never rewrites a model id for you, because which model an agent runs is a cost and behaviour decision that shouldn't change silently.

**Output ceiling per model.** Thinking, tool calls and the visible reply share one token budget per response. MUR sets it from what each model can do, so normally there is nothing to configure. The first of these that applies is used:

1. `max_tokens:` on the model's entry, if you set one.
2. The model's maximum in the cached models.dev catalog, up to 128,000.
3. 32,768 for a model the catalog does not list, raised to 128,000 once a reply hits it.

Step 2 applies to Claude and DeepSeek, step 3 only to the Anthropic API, which requires a value. Everything else, such as a DeepSeek model the catalog does not list, is sent no ceiling unless you set `max_tokens:`, so the provider's own default applies. If a provider refuses a value, MUR uses the maximum it names. `mur model show <key>` prints the ceiling and where it comes from.

Set it yourself to limit what one response can cost, or to go past 128,000 on a model that allows it:

```yaml
models:
  claude_opus:
    provider: claude
    model: claude-opus-5-5
    max_tokens: 64000
```

The agent is told its ceiling. When a response is cut off before it is usable, MUR asks the model to redo it in smaller pieces, and ends the turn after three in a row. A final answer that was cut off is kept and marked `[output truncated: max_tokens reached]`. When the context window filled up first, the marker is `[output truncated: context window full]`: a larger `max_tokens` does not help there, so start a new conversation or use a model with a larger window.

API keys are stored as `SecretRef`s (`env:`, `keychain:`, `file:`, `cmd:`) — never written to config in plaintext. The **MUR Hub** desktop app has a **Model Library** that connects cloud providers (key saved to the macOS Keychain), auto-detects local runtimes (Ollama / MLX / LM Studio), discovers their models via `/v1/models`, and adds them to the registry — no YAML editing required.

**Dial reasoning up or down, per agent.** Every provider spells this differently — OpenAI takes a level name, Anthropic its own scale, DeepSeek V4 low/high/max with no middle step, Qwen and GLM only an on/off switch, and Mistral's Magistral models reject the parameter outright. MUR keeps one scale and one table that knows which levels each model really takes, so `mur agent effort <name> high` means the same thing everywhere and a level a model cannot use is degraded instead of erroring. Set it per agent from the CLI, for one conversation with `/effort`, or in the MUR Hub's **Behavior** tab.

**Reuse the subscriptions you already pay for.** The companion [mur-model-gateway](https://github.com/mur-run/mur-model-gateway) runs a local endpoint (`127.0.0.1:8088`) that routes Anthropic / OpenAI / Gemini calls through one outlet and attaches credentials from your OS keychain — point a registry entry's `base_url` at it and your agents ride your existing Claude Code login instead of a separate metered API key.

**ChatGPT Subscription, no API key.** MUR Hub's Model Library has a dedicated **ChatGPT Subscription** provider, separate from the usage-billed OpenAI entry: sign in through Codex CLI (the browser flow Codex already owns), let the Hub install the gateway with a Codex credential source, and pick the models your plan offers. Registry entries are `provider: codex` with no `secret` — the runtime sends authless requests only to the loopback `http://127.0.0.1:8088/codex/v1` and refuses anything else, so a typo cannot land on OpenAI Platform billing. Model pickers and fallback chains carry a billing label, and MUR never adds a usage-billed fallback behind a subscription model on its own. Disconnecting MUR leaves the shared Codex login untouched; signing out is a separate, confirmed step because it affects Codex CLI and IDE too. Details: [`docs/model-gateway.md`](../../docs/model-gateway.md).

**A slow model is not a hung one.** Nothing in MUR cuts a model off by a clock. There is no total request timeout: a reply that is still arriving keeps arriving, however long it takes, which matters most for a local model that spends a minute loading weights and evaluating a long prompt before its first token. What *is* bounded is silence — a stream that stops sending for `MUR_LLM_IDLE_TIMEOUT_SECS` (default 120) ends with the partial reply kept and visibly marked `[output truncated: the model stopped sending]`, never as a failure, and the settlement card names the bound that bit. The wait for the *first* chunk has its own, longer bound, `MUR_LLM_FIRST_DELTA_TIMEOUT_SECS` (default 300), because cold start and a dead connection look identical from outside and one number cannot serve both. Raise either for a slow local box; a value of `0` is refused rather than read as "no bound".

**Every writing turn can be undone.** An agent with `bash`, `write_file`, or `edit_file` bound works each turn in a throwaway git worktree of the project (cwd must be a repository root; `MUR_TURN_TRACK=0` opts out). At turn end the changes are promoted back, and the settlement card's `~ changed` comes from that diff, so a `bash` redirect is counted too. Before the promote, the original bytes are saved under `~/.mur/agents/<name>/edits/`. `mur agent turn list <agent>` shows the turns you can undo, and `mur agent turn undo <agent> <turn>` restores them. Undo is last-write-wins: it lists every file you changed after the turn and asks before overwriting it (`--dry-run` only lists, `--yes` skips the prompt), and you can undo a turn only once. If the turn replaced a file with a directory and that directory now holds files the turn did not add, undo changes nothing and names one of them, so you can move them away first. It also changes nothing if a folder it has to restore into has since been replaced by a link or a file.

**A report with nothing behind it is marked.** If a turn ran no tools but its reply names external state — a commit hash, a `#1234` PR or issue, `MERGED`, a test tally, a diff — the settlement card adds one row: `⚠ unverified  no tool ran this turn — external state claims above were not checked`. The check is structural (shapes like hashes and numbers, not wording, in any language), so a rephrased claim is still caught. Nothing is refused or rewritten; the row only tells you the claim was not checked this turn.

**Rust turns start warm.** In a Cargo project each turn builds into `target/turns/<track>/`, and its first `cargo` command clones the main target's compiled deps there, so only what the turn changed recompiles. The clone is skipped when free disk is under 20 GiB; tune or turn it off under `turn_track.warm_build_cache` in `~/.mur/config.yaml` (see `docs/BUILD.md`).

**Leftover turn tracks clean themselves up.** A track that could not be promoted, could not be removed, or belonged to a runtime that died is reclaimed when a later turn opens on the same project, once its owner is gone or has let it go and it has sat quiet for `turn_track.stale_grace_mins` (default 30). Its diff is saved first to `~/.mur/artifacts/<agent>/turn-tracks/<track>.patch` (deleted paths in `<track>.deleted.txt`), and a track that held edits leaves an open item with the `git apply` command. A track another live session still owns is never touched.

To sweep a project no agent has opened since, run it by hand — same rules, so a live session's track is still safe:

```bash
mur track prune --dry-run            # list what would go, from anywhere inside the repo
mur track prune                      # reclaim; patches go to ~/.mur/artifacts/track-prune/<project>-<id>/
mur track prune --grace 0 --json     # ignore the grace period, machine-readable
```

If a process that may be yours refuses to say where it is working (a setuid helper, a non-dumpable build), prune cannot prove a track is empty and keeps them all. One such process is not counted: on macOS, the setuid `login` behind each Terminal tab, once some process it started (normally its shell) was seen and inspected on its own. Its own directory is not checked, so a track a Terminal tab was opened in can be reclaimed while that tab's `login` still waits there; the shell, which does the work, still keeps its track. It says so instead of reporting nothing to do: `Kept N stale turn track(s)…` with the blocking pids (and a note when the process list itself could not be read), and `"status": "blocked"` plus `blocked_by` and `scan_failed` in `--json`. If you know those processes are not working in any track, rerun with the command it prints, `mur track prune --project <repo> --ignore-opaque <pid>:<token>,…` (it repeats the project, `--dry-run` and `--grace` of the run that printed it). The report prints a token next to each pid; it names that very process (its boot-unique id on macOS, its pidfs inode on Linux 6.9+), so a pid reused between the report and your rerun, or before the delete, is refused and the track kept. A process with no token (an older Linux kernel, or one whose id changed mid-scan) cannot be ignored, and no command is printed for it. Every other process is still checked, and a failed read of the process list still keeps everything.

**A 429 waits exactly as long as the server asks.** When a provider rate-limits a call and sends `retry-after`, MUR sleeps that long (seconds or an HTTP date, clamped to 120s) and retries — the agentic loop up to three times, the companion outbox on its usual four-attempt schedule. Without the header nothing changes: the same exponential backoff as before. The log line and the network-audit entry say which one was used (`source=retry-after` vs `source=backoff`), so a stall is never a mystery.

**Claude Subscription, the same way.** The Model Library's **Claude Subscription** provider signs in through Claude Code (`claude auth login --claudeai`), lists models from the catalog, and writes `provider: claude` entries that can only reach the loopback gateway's `/v1` route — no `secret`, and a `base_url` edit to `api.anthropic.com` is refused at startup instead of quietly switching the bill. Entries you already point at the gateway as `provider: anthropic` keep working; `mur model doctor` shows which ones could carry the explicit label.

**Or skip the gateway: run the turn inside the CLI itself.** A registry entry
with `provider: cli:claude` puts an agent's turns inside a spawned `claude`,
which owns the loop while MUR owns the tools — they are mounted into it over
MCP, so every call still lands in MUR's handler with its entitlements, secret
masking and approval gate. This needs no gateway build and no second login: the
spawn uses your existing Claude Code credential. What it costs is a session
transcript in your own `~/.claude/projects/<cwd>/`, because a spawned CLI
records its turns the way any other does; your credentials and settings are not
touched. Tool isolation comes from the flags, not from where the login lives —
`--tools "" --strict-mcp-config` leaves the model with MUR's tools and nothing
else, verified from the CLI's own startup report rather than from what it says
about itself.

`codex` is registered and **disabled**. Its shell is built in and no flag
removes it — `-s read-only` restricts the filesystem, which is not the same as
establishing what an action may do — so a spawned `codex` could run commands
that never pass MUR's gate. It stays off until a verified process sandbox
exists, and it is listed rather than hidden so the reason is visible to anyone
who has it installed. `agy` has no row at all: it offers no way to relocate its
configuration and no way to disable its 57 built-in tools.

### Cloud LLM backend (opt-in)

Conversation stages inherit the top-level `llm:` block by default. Each stage
accepts an optional `BackendConfig` override in `~/.mur/config.yaml`, so you
can pin individual stages to a different provider while everything else inherits
the top-level setting:

```yaml
conversations:
  compact:
    # extractive stage → cloud (fast + cheap). abstractive_backend is left
    # unset here, so it inherits the top-level `llm:` block (local or
    # cloud, whatever that's set to) — give it its own override to pin it
    # independently.
    extractive_backend:
      provider: anthropic          # ollama | anthropic | openai | openrouter | gemini
      model: claude-haiku-4-5
      api_key_env: ANTHROPIC_API_KEY
      # endpoint: https://api.anthropic.com   # optional override
      # timeout_secs: 120                     # optional, default 120
  ask:
    # answer stage → cloud. rewriter_backend is left unset here, so the
    # rewriter follows this same answer-stage backend (cloud too) — set
    # rewriter_backend explicitly if you want the rewriter pinned somewhere
    # else (e.g. kept local while the answer stage runs in the cloud).
    backend:
      provider: anthropic
      model: claude-sonnet-5
      api_key_env: ANTHROPIC_API_KEY
    # rewriter_backend:                       # same shape, per-stage
  rollup:
    # weekly/monthly rollups take the same two overrides as compact
    # extractive_backend: …
    # abstractive_backend: …
```

Fields: `provider`, `model`, optional `endpoint`, `api_key_env` (name of the
env var holding the key — the key itself never lives in config), `api_key_ref`
(a secret-ref string such as `env:VARNAME`, checked before `api_key_env`), and
`timeout_secs`. Leaving an override unset makes that stage inherit the
top-level `llm:` block — there is no separate local-only fallback anymore.

`mur chat doctor` prints every stage with the provider, model and endpoint it
will actually dial, marked `[pinned]` or `[follows smart]`, then probes each
distinct endpoint once — so you can verify routing before any conversation
data exists.

**Upgrading:** configs written before per-stage backends stored a bare model
name plus an `ollama_endpoint`. MUR converts them the first time it loads your
config and writes the result back once. A stage still on its shipped defaults
becomes an inherit; a stage you had customized is pinned to an explicit Ollama
backend, preserving exactly what it did before.

Typical cost with Haiku-extractive + Sonnet-ask is on the order of a few
dollars per month of daily use. Verify your setup with the ignored live
test: `cargo test -p mur-core live_anthropic_haiku_responds -- --ignored`
(requires `ANTHROPIC_API_KEY`; costs ~$0.0001 per run).
