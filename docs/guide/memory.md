# Memory: learn and forget

> The four-stage pipeline, maturity lifecycle, decay half-lives, proactive notes and permanent instructions.
>
> Part of the [MUR guide](../../README.md) · back to the [README](../../../../README.md)

## 🧠 Learn — and forget — like a teammate

```mermaid
flowchart LR
    C["capture<br/>significance · feedback"] --> S["store<br/>YAML truth + vector index"]
    S --> R["retrieve<br/>vector 0.7 + BM25 0.3"]
    R --> I["inject<br/>hooks · MCP · prompts"]
    I -.->|next session| C
    E["evolve<br/>decay · maturity · recombination"] <-.-> S
```

Knowledge moves through a maturity lifecycle driven by real usage, with decay
half-lives by tier (session 14d / project 90d / core 365d):

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Draft
    Draft --> Emerging: validated by usage
    Emerging --> Stable: repeated wins
    Stable --> Canonical: proven over months
    Canonical --> Stable: unused — decay
    Stable --> Emerging: unused — decay
```

Recurring tool sequences across sessions are mined into **suggested workflows**
(`mur workflow suggest`) — no drag-and-drop DAG editor, no marketplace; your own
recorded behavior is the authoring tool.

Capture is **ambient**: once hooks are installed, every session is recorded
locally (scrubbed at write, retention-GC'd, one line of config to turn off).
`mur in` just marks the current session as important; `mur out` reviews what
MUR queued for you — workflow proposals harvested from recent sessions, and
memory notes your agents want to share. Accept a workflow proposal and it
becomes a draft you can run with `mur run`.

Agents **remember proactively**: state a durable preference mid-chat ("from
now on, reply in zh-TW") and the agent saves it as a memory note — and tells
you so, in one line, with `/forget` as the undo (`/memories` lists everything
it knows). Notes come in two kinds with matched decay: `rule` (behavioral
guidance, fast half-life) and `fact` (environment truth, slow half-life). A
reserved injection slot keeps fresh notes from being permanently outbid by
mature skills. A memory that only makes sense in one codebase is saved
project-scoped, stamped with that repo's root, and injects only when the agent
is working there — the agent chooses user or project, but the repo itself is
resolved locally, never from the model. Say it again and the note is updated in
place rather than colliding — and one you had forgotten comes back. Ask an agent what it knows and
it answers from its own `recall`, reading the very set its prompt was built from;
`mur notes list --agent <name>` shows you the same thing. Off switch / confirm-first:
`memory.capture` in `~/.mur/config.yaml`.

Some things should not have to win a ranking. `/instruct <text>` saves a
**permanent instruction**: it is added to the context every turn, never ranked
or truncated, and takes no room from ordinary memories. `/pin <name>`
promotes a memory you already have, `/unpin <name>` turns one back into
remembered-when-relevant (always confirmed), and `/instruct-edit <name> <text>`
rewrites one. Permanent instructions share a fixed budget (3,500 tokens); a
write that would overflow it is refused with the size it needs and what to
free, and every send path — the chat, `--plain`, and `mur agent send` — checks
the same budget before it starts a turn. Only you can make one: the agent's own
`remember` tool always saves ordinary memories.

Ordinary memories share 3,000 characters of the prompt. While they fit, the
agent sees all of them in full. When they do not, each one is listed by its
one-line summary first, rules before facts and newest first, and full texts take
the room that is left. The agent reads or searches the rest with `recall`. To
change the room, set `memory.max_chars` and `memory.summary_chars` (it is their
sum) in `~/.mur/config.yaml` and restart the agent; `memory.max_in_prompt` is how
many may be there in full.

**None of it waits for a restart.** A note saved mid-chat is in the very next
turn's prompt, and so is anything you change from another terminal — a skill
installed, a note removed, a `skill.yaml` edited in vim. The running agent
compares the tree against what it loaded and re-reads only when they differ, so
nothing has to notify it and an agent started later needs no catching up.

What an agent remembers **stays its own until you say otherwise**: each
remember also files a proposal into your `mur out` review lane — accept and
the note goes global (every agent's loader sees it), dismiss and the agent
keeps its private copy. Nothing an agent inferred reaches other agents
without usage-earned maturity or that explicit human gate.

Knowledge **federates on maturity, signed both ways**: each agent's sleep
cycle drops an Ed25519-signed snapshot request; the daemon verifies it
outside the sandbox and assembles the curated skills (lifecycle ≥ `stable`
by default) into that agent's local cache. Outbound is signed too — evidence
signals and memory proposals are signed with the agent's identity key as they
leave its home, and ingest verifies who said it (and that it may) before
anything is applied; the review lane labels each proposal `✓ signed`.
`MUR_SIGNAL_REQUIRE_SIG=1` turns tolerance for legacy unsigned drops off.
